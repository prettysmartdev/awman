//! Private cross-process lifetime and writable-setup leases, including crash evidence.
use super::ProjectId;
use crate::data::{
    config::env::EnvSnapshot,
    error::DataError,
    fs::{
        data_paths,
        private_files::{self, LockMode},
    },
    session::SessionId,
};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::PathBuf, time::Duration};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ProjectUseOwner {
    Session(SessionId),
    Invocation(uuid::Uuid),
    Job(String),
    Operation(uuid::Uuid),
    WritableSetup(uuid::Uuid),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectUseRecord {
    pub version: u32,
    pub id: uuid::Uuid,
    pub project_id: ProjectId,
    pub owner: ProjectUseOwner,
}
/// The durable marker is removed on a normal drop; a process crash leaves it for explicit recovery.
#[derive(Debug)]
pub struct ProjectUseLease {
    _lifecycle: File,
    _setup: Option<File>,
    _owner_lock: File,
    record: ProjectUseRecord,
    path: PathBuf,
}
impl ProjectUseLease {
    pub fn record(&self) -> &ProjectUseRecord {
        &self.record
    }
}
impl Drop for ProjectUseLease {
    fn drop(&mut self) {
        // Keep the marker whenever cleanup cannot be proved. Deletion will fail closed.
        if private_files::remove_private_file(&self.path).is_ok() {
            let _ = self._owner_lock.unlock();
            let _ = private_files::remove_private_file(&self.path.with_extension("lock"));
        }
    }
}
#[derive(Debug, Clone)]
pub struct ProjectLeaseStore {
    root: PathBuf,
}
impl ProjectLeaseStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_paths::data_home(env)?.join("project-leases"),
        })
    }
    fn lock(&self, id: ProjectId, suffix: &str, mode: LockMode) -> Result<File, DataError> {
        private_files::create_private_dir(&self.root)?;
        private_files::lock_private_timeout(
            &self.root.join(format!("{id}.{suffix}.lock")),
            mode,
            Duration::ZERO,
            || Ok(()),
        )?
        .ok_or_else(|| {
            DataError::Other("project is in use; retry after its active lease closes".into())
        })
    }
    fn records_dir(&self, id: ProjectId) -> PathBuf {
        self.root.join(id.to_string())
    }
    pub fn outstanding_uses(&self, id: ProjectId) -> Result<Vec<ProjectUseRecord>, DataError> {
        let root = self.records_dir(id);
        let entries = match std::fs::read_dir(&root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(DataError::io(&root, e)),
        };
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| DataError::io(&root, e))?;
            let path = entry.path();
            if path.extension() != Some(std::ffi::OsStr::new("json")) {
                continue;
            }
            let record: ProjectUseRecord = private_files::read_private_json(&path)?
                .ok_or_else(|| DataError::Other("project use marker disappeared".into()))?;
            if record.version != 1
                || record.project_id != id
                || path.file_stem().and_then(|s| s.to_str()) != Some(record.id.to_string().as_str())
            {
                return Err(DataError::Other("invalid project lifecycle marker".into()));
            }
            records.push(record);
        }
        records.sort_by_key(|r| r.id);
        Ok(records)
    }
    fn acquire_record(
        &self,
        id: ProjectId,
        owner: ProjectUseOwner,
        setup: bool,
    ) -> Result<ProjectUseLease, DataError> {
        let lifecycle = self.lock(id, "lifecycle", LockMode::Shared)?;
        let setup = if setup {
            Some(self.lock(id, "setup", LockMode::Shared)?)
        } else {
            None
        };
        let dir = self.records_dir(id);
        private_files::create_private_dir(&dir)?;
        let record = ProjectUseRecord {
            version: 1,
            id: uuid::Uuid::new_v4(),
            project_id: id,
            owner,
        };
        let path = dir.join(format!("{}.json", record.id));
        let owner_lock =
            private_files::lock_private_exclusive(&path.with_extension("lock"), || Ok(()))?;
        private_files::write_private_json_atomic(&path, &record, || Ok(()))?;
        Ok(ProjectUseLease {
            _lifecycle: lifecycle,
            _setup: setup,
            _owner_lock: owner_lock,
            record,
            path,
        })
    }
    pub fn acquire_use(&self, id: ProjectId) -> Result<ProjectUseLease, DataError> {
        self.acquire_use_for(id, ProjectUseOwner::Operation(uuid::Uuid::new_v4()))
    }
    pub fn acquire_use_for(
        &self,
        id: ProjectId,
        owner: ProjectUseOwner,
    ) -> Result<ProjectUseLease, DataError> {
        self.acquire_record(id, owner, false)
    }
    pub fn acquire_writable_setup(&self, id: ProjectId) -> Result<ProjectUseLease, DataError> {
        self.acquire_record(
            id,
            ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
            true,
        )
    }
    pub fn acquire_delete(&self, id: ProjectId) -> Result<File, DataError> {
        let lock = self.lock(id, "lifecycle", LockMode::Exclusive)?;
        if !self.outstanding_uses(id)?.is_empty() {
            return Err(DataError::Other("project has unreconciled lifecycle uses; recover those sessions/jobs/runs before deletion".into()));
        }
        Ok(lock)
    }
    pub(crate) fn acquire_mutation(&self, id: ProjectId) -> Result<File, DataError> {
        let lock = self.lock(id, "setup", LockMode::Exclusive)?;
        if self
            .outstanding_uses(id)?
            .iter()
            .any(|r| matches!(r.owner, ProjectUseOwner::WritableSetup(_)))
        {
            return Err(DataError::Other(
                "project has an unreconciled writable setup mount".into(),
            ));
        }
        Ok(lock)
    }
    /// Call only after Layer 2 reconciles this exact persisted session/job/run with its runtime.
    /// An alive owner can never be cleared, and an unknown record never authorizes cleanup.
    pub fn reconcile_crashed_use(&self, record: &ProjectUseRecord) -> Result<(), DataError> {
        let _lifecycle = self.lock(record.project_id, "lifecycle", LockMode::Exclusive)?;
        let path = self
            .records_dir(record.project_id)
            .join(format!("{}.json", record.id));
        let owner = private_files::lock_private_timeout(
            &path.with_extension("lock"),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        .ok_or_else(|| DataError::Other("project use still has a live owner".into()))?;
        let current: Option<ProjectUseRecord> = private_files::read_private_json(&path)?;
        if current.as_ref() != Some(record) {
            return Err(DataError::Other("project recovery marker changed".into()));
        }
        private_files::remove_private_file(&path)?;
        drop(owner);
        Ok(())
    }
}
