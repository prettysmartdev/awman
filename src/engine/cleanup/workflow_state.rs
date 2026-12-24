//! Completed workflow state in the invoking repository
//! (`<git root>/.awman/workflows`): one JSON file per run, or a directory
//! holding `state.json`.
//!
//! Only a finished run is eligible. A failed or cancelled run can still be
//! resumed from its state, so it is kept.

use std::path::{Path, PathBuf};

use crate::data::cleanup::{
    confined, ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, ConfinedRemoval,
    Disposition, NodeKind, OwnershipKind, Reference, RemovalOutcome, ResourceIdentity, RetainKind,
    Retention, RootKind, SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::error::DataError;
use crate::data::fs::context_dirs::ContextDirResolver;
use crate::data::fs::hash::sha256_hex;
use crate::data::workflow_state::WorkflowState;
use crate::engine::cleanup::control::DEFAULT_LOCK_WAIT;
use crate::engine::cleanup::roots::RootInputs;
use crate::engine::cleanup::{producer_lock, CleanupRequest, CleanupSource, Inventory};

const CATEGORY: CleanupCategory = CleanupCategory::WorkflowState;
const DIR: &str = ".awman/workflows";

/// What awman writes into a run's directory.
const DIRECTORY_FILES: [&str; 2] = ["state.json", "workflow.toml"];

pub struct WorkflowStateCleanup {
    store: CleanupStore,
    inputs: RootInputs,
    repo: PathBuf,
}

/// One state as read now.
struct Run {
    state: WorkflowState,
    fingerprint: String,
}

fn retention(kind: RetainKind) -> impl Fn(DataError) -> Retention {
    move |e| Retention::new(kind, e.to_string())
}

impl WorkflowStateCleanup {
    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    /// The state of `inputs.invoking_repo`; `None` outside a repository.
    pub fn with_inputs(inputs: RootInputs) -> Option<Self> {
        let repo = inputs.invoking_repo.clone()?;
        Some(Self {
            store: CleanupStore::new(StoreKind::Repository, repo.display().to_string()),
            inputs,
            repo,
        })
    }

    /// Read the state at `relative`, already known to hold no link.
    fn read(&self, relative: &Path, kind: NodeKind) -> Result<Run, Retention> {
        let path = self.repo.join(relative);
        let unreadable = retention(RetainKind::UnreadableMetadata);
        let mut definition = None;
        let file = match kind {
            NodeKind::File => path,
            NodeKind::Directory => {
                let entries =
                    std::fs::read_dir(&path).map_err(|e| unreadable(DataError::io(&path, e)))?;
                for entry in entries {
                    let entry = entry.map_err(|e| unreadable(DataError::io(&path, e)))?;
                    let known = entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| DIRECTORY_FILES.contains(&name));
                    if !known || !entry.file_type().is_ok_and(|t| t.is_file()) {
                        return Err(Retention::new(
                            RetainKind::NotOwned,
                            "it holds files awman does not recognize",
                        ));
                    }
                }
                let copy = path.join("workflow.toml");
                definition = match std::fs::read(&copy) {
                    Ok(raw) => Some(sha256_hex(&raw)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(unreadable(DataError::io(copy, e))),
                };
                path.join("state.json")
            }
        };
        let raw = std::fs::read(&file).map_err(|e| unreadable(DataError::io(&file, e)))?;
        let state = serde_json::from_slice(&raw).map_err(|_| {
            Retention::new(
                RetainKind::UnreadableMetadata,
                "it is not a readable workflow state",
            )
        })?;
        Ok(Run {
            state,
            fingerprint: format!("{}:{definition:?}", sha256_hex(&raw)),
        })
    }

    fn disposition(&self, run: &Run, request: &CleanupRequest) -> Disposition {
        if !run.state.is_finished() {
            return Disposition::retained(
                RetainKind::Active,
                format!(
                    "workflow {} is running or can be resumed",
                    run.state.workflow_name
                ),
            );
        }
        request
            .roots
            .reference(
                RootKind::WorkflowRun,
                [run.state.invocation_id.to_string().as_str()],
            )
            .disposition()
    }

    fn candidate(
        &self,
        name: &str,
        node: &confined::ConfinedNode,
        kind: NodeKind,
        request: &CleanupRequest,
    ) -> Option<CleanupCandidate> {
        let relative = Path::new(DIR).join(name);
        let mut safety = SafetyFacts::new(producer_lock(CATEGORY)).owned_by(
            OwnershipKind::OwnedRoot,
            "a state in the repository's awman workflow directory",
        );
        let mut label = name.to_string();
        let disposition = match self.read(&relative, kind) {
            Ok(run) => {
                label = format!("{} ({name})", run.state.workflow_name);
                safety = safety.fingerprint(&run.fingerprint);
                if run.state.is_finished() {
                    safety = safety.observed("completed");
                }
                let id = run.state.invocation_id.to_string();
                if let Reference::Unreferenced { checked } = request
                    .roots
                    .reference(RootKind::WorkflowRun, [id.as_str()])
                {
                    safety = safety.checked(checked);
                }
                match ContextDirResolver::from_env(&self.inputs.env)
                    .and_then(|c| c.workflow_leased(run.state.invocation_id))
                {
                    Ok(false) => self.disposition(&run, request),
                    Ok(true) => Disposition::retained(
                        RetainKind::LockBusy,
                        "a running workflow holds its lease",
                    ),
                    Err(e) => Disposition::retained(RetainKind::UnreadableMetadata, e.to_string()),
                }
            }
            Err(reason) => Disposition::Retained { reason },
        };
        let identity =
            ResourceIdentity::confined_path(&self.repo, &relative, node.root_node, node.node)
                .ok()?;
        Some(CleanupCandidate::new(
            CATEGORY,
            self.store.clone(),
            identity,
            label,
            node.estimate(),
            safety,
            disposition,
        ))
    }

    fn list(&self, request: &CleanupRequest) -> Result<Vec<CleanupCandidate>, DataError> {
        // A repository can contain anything, so the directory itself is
        // checked for links before it is read.
        let dir = Path::new(DIR);
        let mut check = request.control.data_check();
        if !self.repo.join(".awman").exists()
            || confined::inspect(&self.repo, dir, &mut check)?.is_none()
        {
            return Ok(Vec::new());
        }
        let path = self.repo.join(dir);
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(|e| DataError::io(&path, e))? {
            let entry = entry.map_err(|e| DataError::io(&path, e))?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        let mut found = Vec::new();
        for name in names {
            check()?;
            let relative = dir.join(&name);
            // A link is not a state, whatever it is called.
            let Ok(meta) = std::fs::symlink_metadata(self.repo.join(&relative)) else {
                continue;
            };
            let kind = if meta.is_dir() && self.repo.join(&relative).join("state.json").exists() {
                NodeKind::Directory
            } else if meta.is_file() && name.ends_with(".json") {
                NodeKind::File
            } else {
                continue;
            };
            let candidate = match confined::inspect(&self.repo, &relative, &mut check) {
                Ok(None) => None,
                Ok(Some(node)) => self.candidate(&name, &node, kind, request),
                Err(e) => ResourceIdentity::confined_path(&self.repo, &relative, None, None)
                    .ok()
                    .map(|identity| {
                        CleanupCandidate::new(
                            CATEGORY,
                            self.store.clone(),
                            identity,
                            &name,
                            ByteEstimate::unknown(),
                            SafetyFacts::new(producer_lock(CATEGORY)),
                            Disposition::retained(RetainKind::UnreadableMetadata, e.to_string()),
                        )
                    }),
            };
            found.extend(candidate);
        }
        Ok(found)
    }

    /// `Err` keeps the state; nothing was removed.
    fn remove(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> Result<RemovalOutcome, Retention> {
        let not_owned = || Retention::new(RetainKind::NotOwned, "is not a workflow state");
        let changed = || Retention::new(RetainKind::Changed, "it changed since it was reviewed");
        let ResourceIdentity::ConfinedPath { root, relative, .. } = &candidate.identity else {
            return Err(not_owned());
        };
        if root != &self.repo || !relative.starts_with(DIR) {
            return Err(not_owned());
        }
        let mut check = request.control.data_check();
        let unreadable = retention(RetainKind::UnreadableMetadata);
        let inspected =
            |check: &mut dyn FnMut() -> Result<(), DataError>| -> Result<Option<NodeKind>, Retention> {
                let Some(node) = confined::inspect(root, relative, check).map_err(&unreadable)?
                else {
                    return Ok(None);
                };
                let meta = std::fs::symlink_metadata(root.join(relative))
                    .map_err(|e| unreadable(DataError::io(relative, e)))?;
                Ok(Some(match node.node {
                    Some(node) => node.kind,
                    None if meta.is_dir() => NodeKind::Directory,
                    None => NodeKind::File,
                }))
            };
        let Some(kind) = inspected(&mut check)? else {
            return Ok(RemovalOutcome::AlreadyAbsent);
        };
        // The state names the run whose lease has to be taken; read it again
        // once the lease is held.
        let run = self.read(relative, kind)?.state.invocation_id;
        let contexts = ContextDirResolver::from_env(&self.inputs.env).map_err(&unreadable)?;
        let Some(_exclusive) = contexts
            .try_workflow_removal(run, DEFAULT_LOCK_WAIT, request.control.data_check())
            .map_err(&unreadable)?
        else {
            return Err(Retention::new(
                RetainKind::LockBusy,
                "a running workflow holds its lease",
            ));
        };
        let Some(kind) = inspected(&mut check)? else {
            return Ok(RemovalOutcome::AlreadyAbsent);
        };
        let pins = crate::data::fs::ApiPaths::from_env(&self.inputs.env)
            .and_then(|paths| {
                crate::data::context::CommandInvocationPins::new(paths).pinned_invocations()
            })
            .map_err(&unreadable)?;
        if pins.contains(&run) {
            return Err(Retention::new(
                RetainKind::Referenced,
                "a command invocation pinned it",
            ));
        }
        let current = self.read(relative, kind)?;
        if current.state.invocation_id != run
            || candidate.safety.fingerprint.as_deref() != Some(current.fingerprint.as_str())
        {
            return Err(changed());
        }
        if let Disposition::Retained { reason } = self.disposition(&current, request) {
            return Err(reason);
        }
        Ok(match confined::remove(&candidate.identity, &mut check) {
            Ok(ConfinedRemoval::Removed { .. }) => RemovalOutcome::Deleted { reclaimed: None },
            Ok(ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
            Ok(ConfinedRemoval::Unsupported) => {
                return Err(Retention::new(
                    RetainKind::Unsupported,
                    confined::UNSUPPORTED_REMOVAL,
                ))
            }
            Ok(ConfinedRemoval::Changed { reason }) => {
                return Err(Retention::new(RetainKind::Changed, reason))
            }
            Err(e) => RemovalOutcome::Failed {
                error: e.to_string(),
            },
        })
    }
}

impl CleanupSource for WorkflowStateCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        match self.list(request) {
            Ok(candidates) => Inventory {
                candidates,
                stores: vec![StoreStatus::available(self.store.clone())],
            },
            Err(e) => Inventory::unavailable(self.store.clone(), e.to_string()),
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        self.remove(candidate, request)
            .unwrap_or_else(RemovalOutcome::Retained)
    }
}

#[cfg(test)]
mod tests;
