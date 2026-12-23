//! Workflow context directories (`context/workflows/<run>`), completed or
//! orphaned.
//!
//! A run's directory is eligible when the place the run recorded for its
//! state says it is finished, or holds no state for it any more, and nothing
//! else refers to the run. A run without such a record is kept, because awman
//! cannot name every repository it could be resumed from, unless its finished
//! state is in one that it can.

use std::collections::BTreeSet;

use uuid::Uuid;

use crate::data::checkout_paths::teardown::TreeSnapshot;
use crate::data::cleanup::{
    confined, ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition,
    OwnershipKind, Reference, RemovalOutcome, ResourceIdentity, RetainKind, Retention, RootKind,
    SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::context::{CommandInvocationPins, RunState};
use crate::data::error::DataError;
use crate::data::fs::context_dirs::ContextDirResolver;
use crate::data::fs::ApiPaths;
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::control::DEFAULT_LOCK_WAIT;
use crate::engine::cleanup::roots::workflows::{owned_state_roots, state_checkouts};
use crate::engine::cleanup::roots::RootInputs;
use crate::engine::cleanup::{
    producer_lock, unsupported_inventory, unsupported_removal, CleanupRequest, CleanupSource,
    Inventory,
};
use crate::engine::git::teardown::remove_directory;

const CATEGORY: CleanupCategory = CleanupCategory::WorkflowContext;

pub struct WorkflowContextCleanup {
    store: CleanupStore,
    inputs: Option<RootInputs>,
}

impl WorkflowContextCleanup {
    /// Categories this source is responsible for.
    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    /// A source with no environment: it lists nothing and removes nothing.
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::DataHome, location),
            inputs: None,
        }
    }

    /// The workflow context root of `inputs.env`.
    pub fn with_inputs(inputs: RootInputs) -> Result<Self, DataError> {
        let root = ContextDirResolver::from_env(&inputs.env)?.workflow_runs_root();
        Ok(Self {
            store: CleanupStore::new(StoreKind::DataHome, root.display().to_string()),
            inputs: Some(inputs),
        })
    }
}

/// Runs whose finished state is in a checkout awman can name, for runs of an
/// awman that did not record where they keep it. A run with any unfinished
/// state is left out.
fn finished_runs(inputs: &RootInputs) -> Result<BTreeSet<Uuid>, DataError> {
    let (mut finished, mut unfinished) = (BTreeSet::new(), BTreeSet::new());
    for root in state_checkouts(inputs)? {
        for (_, state) in WorkflowStateStore::list_states(&root)? {
            match state.is_finished() {
                true => finished.insert(state.invocation_id),
                false => unfinished.insert(state.invocation_id),
            };
        }
    }
    Ok(&finished - &unfinished)
}

/// What the run's own state says: `Ok` is why it is over.
fn run_state(
    inputs: &RootInputs,
    contexts: &ContextDirResolver,
    finished: &Result<BTreeSet<Uuid>, DataError>,
    run: Uuid,
) -> Result<&'static str, Retention> {
    let unknown = |e: DataError| Retention::new(RetainKind::UnreadableMetadata, e.to_string());
    let Some(record) = contexts.workflow_run_record(run).map_err(unknown)? else {
        if finished.as_ref().is_ok_and(|runs| runs.contains(&run)) {
            return Ok("completed");
        }
        return Err(Retention::new(
            RetainKind::UnknownReference,
            "the run did not record where it keeps its state, so it may still be resumable",
        ));
    };
    match record.state(&owned_state_roots(inputs).map_err(unknown)?) {
        RunState::Finished => Ok("completed"),
        RunState::Absent => Ok("no workflow state"),
        RunState::Unfinished { workflow } => Err(Retention::new(
            RetainKind::Active,
            format!("workflow {workflow} is running or can be resumed"),
        )),
        RunState::Unknown { reason } => Err(Retention::new(RetainKind::UnknownReference, reason)),
    }
}

/// The run's own state, then every other reference to it.
fn assess(
    inputs: &RootInputs,
    contexts: &ContextDirResolver,
    finished: &Result<BTreeSet<Uuid>, DataError>,
    run: Uuid,
    request: &CleanupRequest,
) -> Result<&'static str, Retention> {
    let state = run_state(inputs, contexts, finished, run)?;
    match request
        .roots
        .reference(RootKind::WorkflowRun, [run.to_string().as_str()])
        .disposition()
    {
        Disposition::Eligible => Ok(state),
        Disposition::Retained { reason } => Err(reason),
        Disposition::Unavailable { reason } => {
            Err(Retention::new(RetainKind::UnknownReference, reason))
        }
    }
}

impl CleanupSource for WorkflowContextCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        let Some(inputs) = &self.inputs else {
            return unsupported_inventory(&self.store, Self::CATEGORIES);
        };
        let listed = ContextDirResolver::from_env(&inputs.env)
            .and_then(|contexts| contexts.workflow_run_ids().map(|ids| (contexts, ids)));
        let (contexts, runs) = match listed {
            Ok(listed) => listed,
            Err(e) => return Inventory::unavailable(self.store.clone(), e.to_string()),
        };
        let root = contexts.workflow_runs_root();
        let finished = finished_runs(inputs);
        let mut candidates = Vec::new();
        for run in runs {
            if let Err(interrupted) = request.control.check() {
                return Inventory::unavailable(self.store.clone(), interrupted.to_string());
            }
            let name = run.to_string();
            let mut safety = SafetyFacts::new(producer_lock(CATEGORY));
            let mut nodes = (None, None);
            let mut bytes = ByteEstimate::unknown();
            let disposition =
                match confined::inspect(&root, name.as_ref(), &mut request.control.data_check()) {
                    Ok(None) => continue,
                    // A link is never followed or removed.
                    Err(e) => Disposition::retained(RetainKind::NotOwned, e.to_string()),
                    Ok(Some(node)) => {
                        nodes = (node.root_node, node.node);
                        bytes = node.estimate();
                        safety = safety.owned_by(
                            OwnershipKind::OwnedRoot,
                            "a run directory in awman's workflow context root",
                        );
                        let review = || {
                            let unknown = |e: DataError| {
                                Retention::new(RetainKind::UnreadableMetadata, e.to_string())
                            };
                            let state = assess(inputs, &contexts, &finished, run, request)?;
                            if contexts.workflow_leased(run).map_err(unknown)? {
                                return Err(Retention::new(
                                    RetainKind::LockBusy,
                                    "a running workflow holds its lease",
                                ));
                            }
                            let tree = TreeSnapshot::read(
                                &root.join(&name),
                                &mut request.control.data_check(),
                            )
                            .map_err(unknown)?;
                            Ok((state, tree.fingerprint()))
                        };
                        match review() {
                            Ok((state, fingerprint)) => {
                                safety = safety.observed(state).fingerprint(fingerprint);
                                Disposition::Eligible
                            }
                            Err(reason) => Disposition::Retained { reason },
                        }
                    }
                };
            if let Reference::Unreferenced { checked } = request
                .roots
                .reference(RootKind::WorkflowRun, [name.as_str()])
            {
                safety = safety.checked(checked);
            }
            if let Ok(identity) = ResourceIdentity::confined_path(&root, &name, nodes.0, nodes.1) {
                candidates.push(CleanupCandidate::new(
                    CATEGORY,
                    self.store.clone(),
                    identity,
                    name,
                    bytes,
                    safety,
                    disposition,
                ));
            }
        }
        Inventory {
            candidates,
            stores: vec![StoreStatus::available(self.store.clone())],
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        let Some(inputs) = &self.inputs else {
            return unsupported_removal();
        };
        remove(inputs, candidate, request).unwrap_or_else(|outcome| outcome)
    }
}

/// `Err` is an early outcome; nothing was removed.
fn remove(
    inputs: &RootInputs,
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> Result<RemovalOutcome, RemovalOutcome> {
    let retain = |kind, detail: String| RemovalOutcome::Retained(Retention::new(kind, detail));
    let unknown = |e: DataError| retain(RetainKind::UnreadableMetadata, e.to_string());
    let contexts = ContextDirResolver::from_env(&inputs.env).map_err(unknown)?;
    let ResourceIdentity::ConfinedPath {
        root,
        relative,
        root_node,
        node,
    } = &candidate.identity
    else {
        return Err(retain(
            RetainKind::NotOwned,
            "is not a run directory".into(),
        ));
    };
    let run = relative
        .to_str()
        .and_then(|n| Uuid::parse_str(n).ok())
        .filter(|_| root == &contexts.workflow_runs_root())
        .ok_or_else(|| retain(RetainKind::NotOwned, "is not a run directory".into()))?;

    // A run holds the shared side of this lock for as long as it executes.
    let Some(_exclusive) = contexts
        .try_workflow_removal(run, DEFAULT_LOCK_WAIT, request.control.data_check())
        .map_err(unknown)?
    else {
        return Err(retain(
            RetainKind::LockBusy,
            "a running workflow holds its lease".into(),
        ));
    };
    if matches!(
        std::fs::symlink_metadata(root.join(relative)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return Err(RemovalOutcome::AlreadyAbsent);
    }
    // Both authoritative stores are read again under it.
    let pinned = ApiPaths::from_env(&inputs.env)
        .and_then(|paths| CommandInvocationPins::new(paths).pinned_invocations())
        .map_err(unknown)?;
    if pinned.contains(&run) {
        return Err(retain(
            RetainKind::Referenced,
            "a command invocation pinned it".into(),
        ));
    }
    let finished = finished_runs(inputs);
    assess(inputs, &contexts, &finished, run, request).map_err(RemovalOutcome::Retained)?;

    let tree = TreeSnapshot::read(&root.join(relative), &mut request.control.data_check())
        .map_err(unknown)?;
    if candidate.safety.fingerprint.as_deref() != Some(tree.fingerprint().as_str()) {
        return Err(retain(
            RetainKind::Changed,
            "workflow context changed since review".into(),
        ));
    }
    let outcome = match remove_directory(
        root,
        relative,
        *root_node,
        *node,
        &mut request.control.data_check(),
    ) {
        Ok(confined::ConfinedRemoval::Removed { .. }) => {
            RemovalOutcome::Deleted { reclaimed: None }
        }
        Ok(confined::ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
        Ok(confined::ConfinedRemoval::Unsupported) => retain(
            RetainKind::Unsupported,
            confined::UNSUPPORTED_REMOVAL.into(),
        ),
        Ok(confined::ConfinedRemoval::Changed { reason }) => retain(RetainKind::Changed, reason),
        Err(e) => RemovalOutcome::Failed {
            error: e.to_string(),
        },
    };
    if matches!(
        outcome,
        RemovalOutcome::Deleted { .. } | RemovalOutcome::AlreadyAbsent
    ) {
        if let Err(error) = contexts.forget_workflow_run(run) {
            tracing::warn!(%error, "could not forget the record of a removed workflow run");
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
