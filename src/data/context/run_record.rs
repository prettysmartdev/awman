//! Where each workflow run keeps its state.
//!
//! `context/workflows/<run>` names only the run. Workflow state lives in the
//! run's repository, worktree or private state root, and no list of those
//! exists, so without a record "no state was found" proves nothing. The
//! engine writes a [`WorkflowRunRecord`] when a run starts or resumes;
//! `awman clean` reads the state from exactly that place.
//!
//! Records live at `<awman home>/context/.workflow-runs/<run>.json`, owner-only
//! and outside the run directory that agents can write.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::data::error::DataError;
use crate::data::fs::context_dirs::{validate_context_path, ContextDirResolver};
use crate::data::fs::private_files::{
    create_private_dir, read_private_json, remove_private_file, write_private_json_atomic,
};
use crate::data::workflow_state_store::WorkflowStateStore;

pub const WORKFLOW_RUN_RECORD_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunRecord {
    pub schema_version: u32,
    pub invocation_id: Uuid,
    /// The root of the run's `WorkflowStateStore`.
    pub state_root: PathBuf,
    pub state_path: PathBuf,
}

impl WorkflowRunRecord {
    pub fn new(invocation_id: Uuid, state_root: PathBuf, state_path: PathBuf) -> Self {
        Self {
            schema_version: WORKFLOW_RUN_RECORD_SCHEMA,
            invocation_id,
            state_root,
            state_path,
        }
    }
}

/// What the recorded place says about a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunState {
    /// Its state is gone, or a later run replaced it. Nothing can resume it.
    Absent,
    /// Every step, phase and publication is finished.
    Finished,
    /// It is running or can be resumed.
    Unfinished { workflow: String },
    /// The state could not be established. Protects the run.
    Unknown { reason: String },
}

impl WorkflowRunRecord {
    /// Read the run's current state.
    ///
    /// A missing file means "no state" only while the place that would hold
    /// it is known: the state root is still a repository, or it was inside
    /// one of awman's own `owned_roots`. A missing repository may just be
    /// unmounted, so it is unknown.
    pub fn state(&self, owned_roots: &[PathBuf]) -> RunState {
        let unknown = |reason: String| RunState::Unknown { reason };
        match std::fs::symlink_metadata(&self.state_path) {
            Ok(_) => match WorkflowStateStore::read_state_path(&self.state_path) {
                Ok(Some(state)) if state.invocation_id != self.invocation_id => RunState::Absent,
                Ok(Some(state)) if state.is_finished() => RunState::Finished,
                Ok(Some(state)) => RunState::Unfinished {
                    workflow: state.workflow_name,
                },
                Ok(None) => RunState::Absent,
                Err(e) => unknown(format!("its workflow state cannot be read: {e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let owned = owned_roots
                    .iter()
                    .any(|root| root.is_dir() && self.state_root.starts_with(root));
                if owned || self.state_root.join(".git").exists() {
                    RunState::Absent
                } else {
                    unknown(format!(
                        "the repository that held its workflow state is not available: {}",
                        self.state_root.display()
                    ))
                }
            }
            Err(e) => unknown(DataError::io(&self.state_path, e).to_string()),
        }
    }
}

impl ContextDirResolver {
    fn run_records_dir(&self) -> Result<PathBuf, DataError> {
        let dir = self.awman_home().join("context").join(".workflow-runs");
        validate_context_path(self.awman_home(), &dir)?;
        Ok(dir)
    }

    pub fn record_workflow_run(&self, record: &WorkflowRunRecord) -> Result<(), DataError> {
        let dir = self.run_records_dir()?;
        create_private_dir(&dir)?;
        write_private_json_atomic(
            &dir.join(format!("{}.json", record.invocation_id)),
            record,
            || Ok(()),
        )
    }

    /// The run's record. `Ok(None)` when it was never written (a run of an
    /// earlier awman, or one that never reached its first step).
    pub fn workflow_run_record(
        &self,
        invocation: Uuid,
    ) -> Result<Option<WorkflowRunRecord>, DataError> {
        let path = self.run_records_dir()?.join(format!("{invocation}.json"));
        read_run_record(&path, invocation)
    }

    /// Forget the record once the run's directory was removed.
    pub fn forget_workflow_run(&self, invocation: Uuid) -> Result<(), DataError> {
        remove_private_file(&self.run_records_dir()?.join(format!("{invocation}.json")))
    }

    /// The run directories that exist now. Entries that are not named by a
    /// run id are not awman's.
    pub fn workflow_run_ids(&self) -> Result<Vec<Uuid>, DataError> {
        let root = self.workflow_runs_root();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DataError::io(&root, e)),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let name = entry.map_err(|e| DataError::io(&root, e))?.file_name();
            // Only the canonical spelling awman writes.
            if let Some(id) = name
                .to_str()
                .and_then(|n| Uuid::parse_str(n).ok().filter(|id| id.to_string() == n))
            {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }
}

fn read_run_record(path: &Path, id: Uuid) -> Result<Option<WorkflowRunRecord>, DataError> {
    match read_private_json::<WorkflowRunRecord>(path)? {
        Some(r) if r.schema_version != WORKFLOW_RUN_RECORD_SCHEMA || r.invocation_id != id => {
            Err(DataError::Other(format!(
                "workflow run record {} does not describe run {id}",
                path.display()
            )))
        }
        record => Ok(record),
    }
}
