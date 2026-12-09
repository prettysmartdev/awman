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
use std::{
    fs::File,
    path::{Path, PathBuf},
    time::Duration,
};

/// The two per-project lock files. Lifecycle is shared by every use and
/// exclusive for deletion; setup is shared by writable setup mounts and
/// exclusive for setup mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseLock {
    Lifecycle,
    Setup,
}
impl LeaseLock {
    fn path(self, root: &Path, id: ProjectId) -> PathBuf {
        let name = match self {
            Self::Lifecycle => "lifecycle",
            Self::Setup => "setup",
        };
        root.join(format!("{id}.{name}.lock"))
    }
}

/// A lease that another use holds: the store's in-use refusal.
fn in_use(reason: &str) -> DataError {
    DataError::Project(super::ProjectStoreError::InUse(reason.into()))
}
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
    /// The runtime endpoint (for example `docker:<daemon id>`) that may hold
    /// this use's containers, recorded when a launch acquires the lease.
    /// Reconciliation accepts an absence proof only from that endpoint.
    /// `None` for a use that launches nothing, or whose endpoint could not
    /// be identified (a launching owner then never clears automatically).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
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
    /// Take `lock` without waiting. Contention is a
    /// [`super::ProjectStoreError::InUse`]; anything else is the I/O error.
    fn lock(&self, id: ProjectId, lock: LeaseLock, mode: LockMode) -> Result<File, DataError> {
        private_files::create_private_dir(&self.root)?;
        private_files::lock_private_timeout(
            &lock.path(&self.root, id),
            mode,
            Duration::ZERO,
            || Ok(()),
        )?
        .ok_or_else(|| in_use("another session, run or edit holds its lease"))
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
        runtime: Option<String>,
    ) -> Result<ProjectUseLease, DataError> {
        let lifecycle = self.lock(id, LeaseLock::Lifecycle, LockMode::Shared)?;
        let setup = if setup {
            Some(self.lock(id, LeaseLock::Setup, LockMode::Shared)?)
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
            runtime,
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
        self.acquire_record(id, owner, false, None)
    }
    /// A use that may start containers on `runtime` (its endpoint identity,
    /// `None` when it could not be read).
    pub fn acquire_launch_use(
        &self,
        id: ProjectId,
        owner: ProjectUseOwner,
        runtime: Option<String>,
    ) -> Result<ProjectUseLease, DataError> {
        self.acquire_record(id, owner, false, runtime)
    }
    pub fn acquire_writable_setup(&self, id: ProjectId) -> Result<ProjectUseLease, DataError> {
        self.acquire_writable_setup_on(id, None)
    }
    /// A writable setup mount held by a launch on `runtime`.
    pub fn acquire_writable_setup_on(
        &self,
        id: ProjectId,
        runtime: Option<String>,
    ) -> Result<ProjectUseLease, DataError> {
        self.acquire_record(
            id,
            ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
            true,
            runtime,
        )
    }
    pub fn acquire_delete(&self, id: ProjectId) -> Result<File, DataError> {
        let lock = self.lock(id, LeaseLock::Lifecycle, LockMode::Exclusive)?;
        if !self.outstanding_uses(id)?.is_empty() {
            return Err(in_use(
                "sessions, jobs or runs that ended without closing still hold leases",
            ));
        }
        Ok(lock)
    }
    pub(crate) fn acquire_mutation(&self, id: ProjectId) -> Result<File, DataError> {
        let lock = self.lock(id, LeaseLock::Setup, LockMode::Exclusive)?;
        if self
            .outstanding_uses(id)?
            .iter()
            .any(|r| matches!(r.owner, ProjectUseOwner::WritableSetup(_)))
        {
            return Err(in_use(
                "a writable setup mount that ended without closing still holds its lease",
            ));
        }
        Ok(lock)
    }
    /// How many of `records` no process holds any more: markers a crash left
    /// behind and reconciliation has not cleared. Read-only; a lock that cannot
    /// be checked is not counted (the marker still blocks).
    pub fn abandoned_uses(&self, records: &[ProjectUseRecord]) -> usize {
        records
            .iter()
            .filter(|record| {
                matches!(
                    private_files::lock_private_timeout(
                        &self.owner_lock_path(record),
                        LockMode::Shared,
                        Duration::ZERO,
                        || Ok(()),
                    ),
                    Ok(Some(_))
                )
            })
            .count()
    }

    fn marker_path(&self, record: &ProjectUseRecord) -> PathBuf {
        self.records_dir(record.project_id)
            .join(format!("{}.json", record.id))
    }

    fn owner_lock_path(&self, record: &ProjectUseRecord) -> PathBuf {
        self.marker_path(record).with_extension("lock")
    }

    /// Remove the exact marker `record` only while its owner is gone and new
    /// conflicting launches are excluded (setup lock for writers, lifecycle
    /// lock otherwise). This closes the gap between runtime inspection and
    /// marker removal. Only Layer 2 reconciliation may
    /// supply `proof`; an unknown record never authorizes cleanup.
    pub fn examine_crashed_use(
        &self,
        record: &ProjectUseRecord,
        proof: impl FnOnce() -> Result<bool, DataError>,
    ) -> Result<CrashedUseAttempt, DataError> {
        private_files::create_private_dir(&self.root)?;
        // Idle project tabs hold lifecycle leases. They must not prevent
        // recovery of an abandoned writer. The exclusive setup lock excludes
        // every new or live writable mount while its runtime is checked.
        let lock = if matches!(record.owner, ProjectUseOwner::WritableSetup(_)) {
            LeaseLock::Setup
        } else {
            LeaseLock::Lifecycle
        };
        let Some(_lifecycle) = private_files::lock_private_timeout(
            &lock.path(&self.root, record.project_id),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        else {
            return Ok(CrashedUseAttempt::OwnerLive);
        };
        let path = self.marker_path(record);
        let Some(_owner) = private_files::lock_private_timeout(
            &self.owner_lock_path(record),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        else {
            return Ok(CrashedUseAttempt::OwnerLive);
        };
        let current: Option<ProjectUseRecord> = private_files::read_private_json(&path)?;
        if current.as_ref() != Some(record) {
            return Ok(CrashedUseAttempt::MarkerChanged);
        }
        if !proof()? {
            return Ok(CrashedUseAttempt::Unproven);
        }
        // Recheck after the potentially slow runtime query as well. A changed
        // marker is never removed based on evidence collected for its prior bytes.
        let current: Option<ProjectUseRecord> = private_files::read_private_json(&path)?;
        if current.as_ref() != Some(record) {
            return Ok(CrashedUseAttempt::MarkerChanged);
        }
        private_files::remove_private_file(&path)?;
        Ok(CrashedUseAttempt::Removed)
    }
}

/// What [`ProjectLeaseStore::examine_crashed_use`] did with one marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashedUseAttempt {
    Removed,
    /// A process still holds a conflicting project lease or this marker.
    OwnerLive,
    /// The marker on disk is not the record that was examined.
    MarkerChanged,
    /// The proof did not establish that the use has ended.
    Unproven,
}

#[cfg(test)]
mod reconciliation_lock_tests {
    use super::*;
    use crate::data::config::env::EnvSnapshot;

    fn fixture(
        label: &'static str,
    ) -> (
        awman_test_support::TestSandbox,
        ProjectLeaseStore,
        ProjectUseRecord,
        PathBuf,
    ) {
        let sandbox = super::super::testing::named(label);
        let env = EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().to_string_lossy().as_ref()),
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().as_ref(),
            ),
        ]);
        let store = ProjectLeaseStore::from_env(&env).unwrap();
        let record = ProjectUseRecord {
            version: 1,
            id: uuid::Uuid::new_v4(),
            project_id: ProjectId::new(),
            owner: ProjectUseOwner::Session(crate::data::session::SessionId::new()),
            runtime: None,
        };
        let path = store
            .records_dir(record.project_id)
            .join(format!("{}.json", record.id));
        private_files::create_private_dir(&store.records_dir(record.project_id)).unwrap();
        private_files::write_private_json_atomic(&path, &record, || Ok(())).unwrap();
        (sandbox, store, record, path)
    }

    #[test]
    fn failed_runtime_proof_keeps_the_marker() {
        let (_sandbox, store, record, path) = fixture("lease-runtime-proof-failed");
        assert_eq!(store.abandoned_uses(std::slice::from_ref(&record)), 1);
        assert_eq!(
            store.examine_crashed_use(&record, || Ok(false)).unwrap(),
            CrashedUseAttempt::Unproven
        );
        assert!(path.exists());
    }

    #[test]
    fn a_held_use_is_neither_abandoned_nor_examined() {
        let (_sandbox, store, record, _path) = fixture("lease-held-use");
        let live = store.acquire_use(record.project_id).unwrap();
        assert_eq!(store.abandoned_uses(std::slice::from_ref(live.record())), 0);
        // Any live use of the project keeps every marker, even a dead one.
        for marker in [live.record(), &record] {
            assert_eq!(
                store
                    .examine_crashed_use(marker, || panic!("no inspection of a live project"))
                    .unwrap(),
                CrashedUseAttempt::OwnerLive
            );
        }
        assert_eq!(store.outstanding_uses(record.project_id).unwrap().len(), 2);
    }

    #[test]
    fn a_marker_changed_during_runtime_inspection_is_kept() {
        let (_sandbox, store, record, path) = fixture("lease-marker-changed-during-inspection");
        let result = store.examine_crashed_use(&record, || {
            let changed = ProjectUseRecord {
                owner: ProjectUseOwner::Operation(uuid::Uuid::new_v4()),
                ..record.clone()
            };
            private_files::write_private_json_atomic(&path, &changed, || Ok(()))?;
            Ok(true)
        });
        assert_eq!(result.unwrap(), CrashedUseAttempt::MarkerChanged);
        assert!(path.exists());
    }

    #[test]
    fn exact_marker_is_removed_after_proof_under_locks() {
        let (_sandbox, store, record, path) = fixture("lease-runtime-proof-success");
        assert_eq!(
            store.examine_crashed_use(&record, || Ok(true)).unwrap(),
            CrashedUseAttempt::Removed
        );
        assert!(!path.exists());
    }
}
