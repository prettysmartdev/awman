//! Payload directories of ended API sessions (`api/sessions/<id>`).
//!
//! The shared database decides whether a session is over: it is closed and
//! none of its commands, agent executions or profile cleanups is unfinished,
//! or its row was already purged (which happens only to such sessions).
//! Files in the payload are never proof that it ended, but they can keep it:
//! an unfinished teardown, a resumable workflow, or a clone holding work that
//! exists nowhere else. While a daemon runs, its terminals are unknown and
//! every payload is kept.
//!
//! Only `api/sessions/<session id>` is ever removed; the database,
//! credentials, configuration and everything else under the API root are not
//! candidates.

use std::path::Path;

use crate::data::checkout_paths::teardown::{TreeEntryKind, TreeSnapshot};
use crate::data::cleanup::{
    confined, ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition,
    OwnershipKind, Reference, RemovalOutcome, ResourceIdentity, RetainKind, Retention, RootKind,
    SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::error::DataError;
use crate::data::fs::api_db::{SessionEnd, SqliteSessionStore};
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::ApiPaths;
use crate::data::ids::WorkerSessionId;
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::roots::api_sessions::{running_daemon, terminal_reason};
use crate::engine::cleanup::roots::sessions::database;
use crate::engine::cleanup::roots::RootInputs;
use crate::engine::cleanup::{
    producer_lock, unsupported_inventory, unsupported_removal, CleanupRequest, CleanupSource,
    Inventory,
};
use crate::engine::git::teardown::remove_directory;
use crate::engine::git::GitEngine;

const CATEGORY: CleanupCategory = CleanupCategory::ApiSessionData;

pub struct ApiSessionCleanup {
    store: CleanupStore,
    inputs: Option<RootInputs>,
}

impl ApiSessionCleanup {
    /// Categories this source is responsible for.
    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    /// A source with no environment: it lists nothing and removes nothing.
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::DataHome, location),
            inputs: None,
        }
    }

    /// The API sessions directory of `inputs.env`.
    pub fn with_inputs(inputs: RootInputs) -> Result<Self, DataError> {
        Ok(Self {
            store: CleanupStore::new(
                StoreKind::DataHome,
                sessions_root(&inputs)?.display().to_string(),
            ),
            inputs: Some(inputs),
        })
    }
}

fn sessions_root(inputs: &RootInputs) -> Result<TrustedBase, DataError> {
    Ok(TrustedBase::resolve(
        &ApiPaths::from_env(&inputs.env)?.sessions_dir(),
    ))
}

/// The session a directory name stands for. Names from before the id
/// migration are plain UUIDs of the same session.
fn session_id(name: &str) -> Option<String> {
    WorkerSessionId::parse(name)
        .ok()
        .or_else(|| WorkerSessionId::from_legacy_uuid(name))
        .map(|id| id.to_string())
}

fn unknown(error: impl std::fmt::Display) -> Retention {
    Retention::new(RetainKind::UnreadableMetadata, error.to_string())
}

/// `Ok` is why the session is over.
fn lifecycle(end: SessionEnd) -> Result<&'static str, Retention> {
    match end {
        SessionEnd::Ended => Ok("ended"),
        SessionEnd::NoRecord => Err(Retention::new(
            RetainKind::UnknownReference,
            "no session row or confirmed purge record",
        )),
        SessionEnd::Held { reason } => Err(Retention::new(RetainKind::Active, reason)),
    }
}

/// Everything but the database row that can keep the payload at `path`.
fn owners(
    inputs: &RootInputs,
    name: &str,
    id: &str,
    path: &Path,
    request: &CleanupRequest,
) -> Result<String, Retention> {
    if let Disposition::Retained { reason } = request
        .roots
        .reference(RootKind::ApiSession, [id, name])
        .disposition()
    {
        return Err(reason);
    }
    if let Some(pid) = running_daemon(inputs).map_err(unknown)? {
        return Err(Retention::new(
            RetainKind::UnknownReference,
            terminal_reason(pid),
        ));
    }
    let tree = TreeSnapshot::read(path, &mut request.control.data_check()).map_err(unknown)?;
    for (entry, meta) in &tree.entries {
        let named = |name: &str| entry.file_name().is_some_and(|n| n == name);
        if meta.kind == TreeEntryKind::Directory
            && entry.iter().count() == 1
            && !["commands", "jobs", "agent-settings"]
                .iter()
                .any(|name| named(name))
            && !tree.entries.contains_key(&entry.join(".git"))
        {
            return Err(Retention::new(
                RetainKind::UnpublishedWork,
                format!("cannot establish Git history for {}", entry.display()),
            ));
        }
        // commands/<id>/<file>: removed once the command is settled.
        let command_file = entry.starts_with("commands") && entry.iter().count() == 3;
        if command_file && named("workflow.state.json") {
            if meta.kind != TreeEntryKind::File {
                return Err(unknown("unexpected workflow snapshot type"));
            }
            let state = WorkflowStateStore::read_state_path(&path.join(entry))
                .map_err(unknown)?
                .ok_or_else(|| unknown("workflow snapshot disappeared"))?;
            if !state.is_finished() {
                return Err(Retention::new(
                    RetainKind::Active,
                    "a command workflow can still be resumed",
                ));
            }
        }
        if command_file
            && [
                "cleanup.json",
                "completion.json",
                "workflow.state.json.tmp",
                "cleanup.json.tmp",
                "completion.json.tmp",
            ]
            .iter()
            .any(|name| named(name))
        {
            return Err(Retention::new(
                RetainKind::Active,
                format!("{} awaits recovery", entry.display()),
            ));
        }
        if named("workflows") && entry.parent().is_some_and(|p| p.ends_with(".awman")) {
            let root = path.join(entry.parent().and_then(Path::parent).unwrap_or(entry));
            for (_, state) in WorkflowStateStore::list_states(&root).map_err(unknown)? {
                if !state.is_finished() {
                    return Err(Retention::new(
                        RetainKind::Active,
                        format!("it holds the unfinished workflow {}", state.workflow_name),
                    ));
                }
            }
        }
        if named(".git") {
            let clone = path.join(entry.parent().unwrap_or(Path::new("")));
            if let Some(reason) = GitEngine::with_env(inputs.env.clone())
                .unpublished_work(&clone)
                .map_err(unknown)?
            {
                return Err(Retention::new(
                    RetainKind::UnpublishedWork,
                    format!(
                        "its clone at {} is not safe to delete: {reason}",
                        clone.display()
                    ),
                ));
            }
        }
    }
    Ok(tree.fingerprint())
}

impl CleanupSource for ApiSessionCleanup {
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
        let unavailable = |e: DataError| Inventory::unavailable(self.store.clone(), e.to_string());
        let root = match sessions_root(inputs) {
            Ok(root) => root.to_path_buf(),
            Err(e) => return unavailable(e),
        };
        let mut names: Vec<_> = match std::fs::read_dir(&root) {
            Ok(entries) => match entries.collect::<Result<Vec<_>, _>>() {
                Ok(entries) => entries.into_iter().map(|e| e.file_name()).collect(),
                Err(e) => return unavailable(DataError::io(&root, e)),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return unavailable(DataError::io(&root, e)),
        };
        names.sort();
        let db = match database(inputs) {
            Ok(db) => db,
            Err(e) => return unavailable(e),
        };

        let mut candidates = Vec::new();
        for name in names {
            if let Err(interrupted) = request.control.check() {
                return Inventory::unavailable(self.store.clone(), interrupted.to_string());
            }
            // Other names (project admission scratch) are not session payloads.
            let Some((name, id)) = name.to_str().and_then(|n| Some((n, session_id(n)?))) else {
                continue;
            };
            let mut safety = SafetyFacts::new(producer_lock(CATEGORY));
            let mut nodes = (None, None);
            let mut bytes = ByteEstimate::unknown();
            let inspected =
                confined::inspect(&root, name.as_ref(), &mut request.control.data_check());
            let disposition = match inspected {
                Ok(None) => continue,
                // A link is never followed or removed.
                Err(e) => Disposition::retained(RetainKind::NotOwned, e.to_string()),
                Ok(Some(node)) => {
                    nodes = (node.root_node, node.node);
                    bytes = node.estimate();
                    safety = safety.owned_by(
                        OwnershipKind::OwnedRoot,
                        "a session directory in awman's API session root",
                    );
                    let over = match &db {
                        Some(db) => session_end(db, &id).and_then(lifecycle),
                        None => Err(Retention::new(
                            RetainKind::UnreadableMetadata,
                            "there is no session database to confirm that it ended",
                        )),
                    };
                    match over.and_then(|state| {
                        owners(inputs, name, &id, &root.join(name), request)
                            .map(|fingerprint| (state, fingerprint))
                    }) {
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
                .reference(RootKind::ApiSession, [id.as_str(), name])
            {
                safety = safety.checked(checked);
            }
            if let Ok(identity) = ResourceIdentity::confined_path(&root, name, nodes.0, nodes.1) {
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
        remove(inputs, candidate, request).unwrap_or_else(RemovalOutcome::Retained)
    }
}

fn session_end(db: &SqliteSessionStore, id: &str) -> Result<SessionEnd, Retention> {
    db.session_end(id).map_err(unknown)
}

/// `Err` keeps the payload; nothing was removed.
fn remove(
    inputs: &RootInputs,
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> Result<RemovalOutcome, Retention> {
    let root = sessions_root(inputs).map_err(unknown)?;
    let not_owned = || Retention::new(RetainKind::NotOwned, "is not a session directory");
    let ResourceIdentity::ConfinedPath {
        root: reviewed_root,
        relative,
        root_node,
        node,
    } = &candidate.identity
    else {
        return Err(not_owned());
    };
    let name = relative
        .to_str()
        .filter(|_| reviewed_root == root.as_path())
        .ok_or_else(not_owned)?;
    let id = session_id(name).ok_or_else(not_owned)?;
    let path = root.join(relative);
    if matches!(
        std::fs::symlink_metadata(&path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return Ok(RemovalOutcome::AlreadyAbsent);
    }
    use crate::data::cleanup::SharedDatabase;
    let db = match SharedDatabase::for_removal(&inputs.env) {
        SharedDatabase::Open(db) => db,
        SharedDatabase::Unreadable(e) => return Err(unknown(e)),
        SharedDatabase::Absent => return Err(unknown("no session database")),
    };
    // Reads many files, so it runs before the database is fenced. An ended
    // session admits nothing new, and the fence below proves it still ended.
    let fingerprint = owners(inputs, name, &id, &path, request)?;
    let fenced = db.while_session_fenced(&id, |end| {
        lifecycle(end)?;
        if candidate.safety.fingerprint.as_deref() != Some(&fingerprint) {
            return Err(Retention::new(
                RetainKind::Changed,
                "session files changed since review",
            ));
        }
        if let Some(pid) = running_daemon(inputs).map_err(unknown)? {
            return Err(Retention::new(
                RetainKind::UnknownReference,
                terminal_reason(pid),
            ));
        }
        let removed = remove_directory(
            &root,
            relative,
            *root_node,
            *node,
            &mut request.control.data_check(),
        );
        Ok(match removed {
            Ok(confined::ConfinedRemoval::Removed { .. }) => {
                RemovalOutcome::Deleted { reclaimed: None }
            }
            Ok(confined::ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
            Ok(confined::ConfinedRemoval::Unsupported) => {
                return Err(Retention::new(
                    RetainKind::Unsupported,
                    confined::UNSUPPORTED_REMOVAL,
                ))
            }
            Ok(confined::ConfinedRemoval::Changed { reason }) => {
                return Err(Retention::new(RetainKind::Changed, reason))
            }
            Err(e) => RemovalOutcome::Failed {
                error: e.to_string(),
            },
        })
    });
    match fenced.map_err(unknown)? {
        Some(outcome) => outcome,
        None => Err(Retention::new(
            RetainKind::LockBusy,
            "the session database is busy",
        )),
    }
}

#[cfg(test)]
mod tests;
