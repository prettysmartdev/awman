//! Engine-level workflow state persistence — Layer 0.
//!
//! Persists `WorkflowState` snapshots under `<git-root>/.awman/workflows/`.
//! The filename pattern is `<repohash8>-[<wi>-]<name>.json`,
//! where `repohash8` is the first 8 hex characters of SHA-256(git_root path).

use std::path::{Path, PathBuf};

use crate::data::error::DataError;
use crate::data::fs::config_file::write_config_file_atomically;
use crate::data::fs::hash::{sanitize_name_for_filename, sha256_hex};
use crate::data::session::Session;
use crate::data::workflow_state::WorkflowState;

/// Persists engine-level `WorkflowState` to `<git_root>/.awman/workflows/`.
#[derive(Debug, Clone)]
pub struct WorkflowStateStore {
    git_root: PathBuf,
    #[cfg(test)]
    pub(crate) disk: test_disk::Disk,
}

impl WorkflowStateStore {
    /// Construct a store rooted at `<git_root>/.awman/workflows/`.
    pub fn new(session: &Session) -> Self {
        Self {
            git_root: session.git_root().to_path_buf(),
            #[cfg(test)]
            disk: Default::default(),
        }
    }

    /// Construct without a session (used by tests and command setup that
    /// already resolved the git root).
    pub fn at_git_root(git_root: impl Into<PathBuf>) -> Self {
        Self {
            git_root: git_root.into(),
            #[cfg(test)]
            disk: Default::default(),
        }
    }

    /// Directory in which state files live.
    pub fn dir(&self) -> PathBuf {
        self.git_root.join(".awman").join("workflows")
    }

    pub fn state_path(&self, work_item: Option<u32>, workflow_name: &str) -> PathBuf {
        let repo_hash = &sha256_hex(self.git_root.to_string_lossy().as_bytes())[..8];
        let name = sanitize_name_for_filename(workflow_name);
        let filename = match work_item {
            Some(wi) => format!("{repo_hash}-{wi:04}-{name}.json"),
            None => format!("{repo_hash}-{name}.json"),
        };
        self.dir().join(filename)
    }

    pub fn state_path_for_key(
        &self,
        key: Option<&str>,
        workflow_name: &str,
    ) -> Result<PathBuf, DataError> {
        if let Some(key) = key {
            crate::data::fs::workflow_dirs::validate_work_item_key(key)?;
        }
        let repo_hash = &sha256_hex(self.git_root.to_string_lossy().as_bytes())[..8];
        let name = sanitize_name_for_filename(workflow_name);
        let filename = match key {
            Some(key) => format!("{repo_hash}-{key}-{name}.json"),
            None => format!("{repo_hash}-{name}.json"),
        };
        Ok(self.dir().join(filename))
    }

    pub fn load_for_key(
        &self,
        key: Option<&str>,
        workflow_name: &str,
    ) -> Result<Option<WorkflowState>, DataError> {
        Self::read_state_path(&self.state_path_for_key(key, workflow_name)?)
    }

    pub fn delete_for_key(&self, key: Option<&str>, workflow_name: &str) -> Result<(), DataError> {
        let path = self.state_path_for_key(key, workflow_name)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(DataError::io(&path, e)),
        }
    }

    /// Load a workflow's state by name. Returns `Ok(None)` when no state file
    /// exists.
    pub fn load(
        &self,
        work_item: Option<u32>,
        workflow_name: &str,
    ) -> Result<Option<WorkflowState>, DataError> {
        let path = self.state_path(work_item, workflow_name);
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| DataError::io(&path, e))?;
        let state: WorkflowState =
            serde_json::from_str(&raw).map_err(|e| DataError::config_parse(&path, e))?;
        Ok(Some(state))
    }

    /// Read a workflow state from an already-recorded engine state path.
    /// Callers that persist this path (such as squad runs) must use this rather
    /// than reconstructing the filename from repository data.
    pub fn read_state_path(path: &Path) -> Result<Option<WorkflowState>, DataError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DataError::io(path, e)),
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| DataError::config_parse(path, e))
    }

    /// The root this store keeps its state under.
    pub fn git_root(&self) -> &Path {
        &self.git_root
    }

    /// Where [`Self::save`] writes `state`.
    pub fn path_for(&self, state: &WorkflowState) -> Result<PathBuf, DataError> {
        let legacy_key = state.work_item.map(|n| format!("{n:04}"));
        self.state_path_for_key(
            state.work_item_key.as_deref().or(legacy_key.as_deref()),
            &state.workflow_name,
        )
    }

    /// Every saved state directly in `<root>/.awman/workflows`, with its
    /// path. A state that cannot be read is an error, never "no state".
    /// `workflow.toml` copies and other non-JSON files are not states.
    pub fn list_states(root: &Path) -> Result<Vec<(PathBuf, WorkflowState)>, DataError> {
        let dir = Self::at_git_root(root).dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DataError::io(&dir, e)),
        };
        let mut states = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| DataError::io(&dir, e))?;
            let direct = entry.path();
            let path = if entry
                .file_type()
                .map_err(|e| DataError::io(&direct, e))?
                .is_dir()
            {
                direct.join("state.json")
            } else {
                direct
            };
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            if let Some(state) = Self::read_state_path(&path)? {
                states.push((path, state));
            }
        }
        Ok(states)
    }

    /// Persist a workflow's state through a sibling temp file and rename, so a
    /// failed or interrupted save leaves the previous checkpoint readable.
    pub fn save(&self, state: &WorkflowState) -> Result<PathBuf, DataError> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir).map_err(|e| DataError::io(&dir, e))?;
        let path = self.path_for(state)?;
        let json = serde_json::to_string_pretty(state)
            .map_err(|e| DataError::ConfigSerialize { source: e })?;
        #[cfg(test)]
        self.disk
            .write()
            .map_err(|error| DataError::io(&path, error))?;
        write_config_file_atomically(&path, &json)?;
        Ok(path)
    }

    /// Delete a workflow's state file. Returns `Ok(())` when the file is absent
    /// (idempotent).
    pub fn delete(&self, work_item: Option<u32>, workflow_name: &str) -> Result<(), DataError> {
        let path = self.state_path(work_item, workflow_name);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(DataError::io(&path, e)),
        }
    }
}

/// The private state root for a named project's workflow run over
/// `session_root` (its worktree or checkout): under the data home, keyed by
/// the project's UUID and the run root, and outside every container mount
/// (behaviour review F04). Two projects that share a primary repository
/// never see each other's progress, and nothing is written into a bound
/// repository.
pub fn project_state_root(
    env: &crate::data::config::env::EnvSnapshot,
    pin: &crate::data::project::ProjectPin,
    session_root: &Path,
) -> Result<PathBuf, DataError> {
    // The key also names the project revision the run was admitted with
    // (behaviour review F03): a paused run is offered for resume only while
    // the project's metadata and configuration are unchanged, so its
    // remaining steps never run under settings or bindings it was not
    // admitted with. After a change the run starts fresh (see
    // [`discard_superseded_project_states`]).
    let root = project_state_parent(env, pin, session_root)?.join(revision_key(pin));
    crate::data::fs::private_files::create_private_dir(&root)?;
    Ok(root)
}

/// Remove the saved state of runs over `session_root` that were admitted
/// under an earlier project revision. Returns whether any of them held
/// workflow progress, so the caller can say that a paused run was not
/// resumed because the project changed.
pub fn discard_superseded_project_states(
    env: &crate::data::config::env::EnvSnapshot,
    pin: &crate::data::project::ProjectPin,
    session_root: &Path,
) -> Result<bool, DataError> {
    let parent = project_state_parent(env, pin, session_root)?;
    let current = revision_key(pin);
    let entries = match std::fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(DataError::io(&parent, e)),
    };
    let mut had_progress = false;
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == current {
            continue;
        }
        let path = entry.path();
        // Only plain directories awman created; never follow a link.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let workflows = path.join(".awman").join("workflows");
        had_progress |= std::fs::read_dir(&workflows)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        std::fs::remove_dir_all(&path).map_err(|e| DataError::io(&path, e))?;
    }
    Ok(had_progress)
}

fn project_state_parent(
    env: &crate::data::config::env::EnvSnapshot,
    pin: &crate::data::project::ProjectPin,
    session_root: &Path,
) -> Result<PathBuf, DataError> {
    let root_hash = &sha256_hex(session_root.to_string_lossy().as_bytes())[..16];
    Ok(crate::data::fs::data_paths::data_home(env)?
        .join("project-workflow-state")
        .join(pin.project_id.to_string())
        .join(root_hash))
}

fn revision_key(pin: &crate::data::project::ProjectPin) -> String {
    let key = format!("{}\n{}", pin.metadata_digest, pin.config_revision);
    sha256_hex(key.as_bytes())[..16].to_string()
}

/// A disk that fills up, for tests of what a run does then.
#[cfg(test)]
pub(crate) mod test_disk {
    use std::sync::{Arc, Mutex};

    /// How many more saves fit; `None` is a disk with room. Clones share it.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct Disk(Arc<Mutex<Option<usize>>>);

    impl Disk {
        pub(crate) fn full_after(&self, saves: usize) {
            *self.0.lock().unwrap() = Some(saves);
        }
        pub(crate) fn free(&self) {
            *self.0.lock().unwrap() = None;
        }
        pub(super) fn write(&self) -> std::io::Result<()> {
            match &mut *self.0.lock().unwrap() {
                None => Ok(()),
                Some(0) => Err(std::io::ErrorKind::StorageFull.into()),
                Some(left) => {
                    *left -= 1;
                    Ok(())
                }
            }
        }
    }
}
