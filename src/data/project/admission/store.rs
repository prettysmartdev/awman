//! Private, locked admission journal. Consume-before-publish deliberately burns
//! the enqueue right on an interrupted publication; it never guesses success.
use super::*;
use crate::data::{
    config::EnvSnapshot,
    error::DataError,
    fs::{data_paths, private_files},
};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum AdmissionStoreError {
    #[error("{0:?}")]
    Refused(AdmissionRefusal),
    #[error("private project admission storage unavailable")]
    Storage(#[from] DataError),
}
impl From<AdmissionRefusal> for AdmissionStoreError {
    fn from(value: AdmissionRefusal) -> Self {
        Self::Refused(value)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredAdmission {
    pub record: AdmissionRecord,
    /// Digest of the exact queued intent, never the bearer token.
    pub intent_digest: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    target: String,
    location: String,
    records: Vec<StoredAdmission>,
}
#[derive(Clone)]
pub struct AdmissionStore {
    root: PathBuf,
}
impl AdmissionStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_paths::data_home(env)?.join("project-admissions"),
        })
    }
    fn location(&self) -> Result<String, AdmissionStoreError> {
        Ok(crate::data::fs::hash::sha256_hex(format!(
            "{}:{}",
            self.root.display(),
            crate::data::project::approval::folder_identity(&self.root)?
        )))
    }
    /// Read the journal, refusing (never truncating or resetting) one that
    /// is larger than [`MAX_JOURNAL_BYTES`].
    fn load(&self, path: &std::path::Path) -> Result<Option<Journal>, AdmissionStoreError> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DataError::io(path, e).into()),
            Ok(meta) if meta.len() > MAX_JOURNAL_BYTES => {
                return Err(DataError::Other(
                    "project admission journal exceeds its size limit".into(),
                )
                .into())
            }
            Ok(_) => {}
        }
        let journal: Option<Journal> = private_files::read_private_json(path)?;
        if let Some(journal) = &journal {
            if journal.version != 1 {
                return Err(AdmissionRefusal::UnsupportedVersion.into());
            }
            if journal.location != self.location()? {
                return Err(AdmissionRefusal::TargetMismatch.into());
            }
        }
        Ok(journal)
    }
    /// A lookup: never rewrites the journal (an ordinary Default job's
    /// dequeue pays only a bounded read). `None` when no journal exists yet.
    fn read<T>(
        &self,
        f: impl FnOnce(Option<&Journal>) -> Result<T, AdmissionStoreError>,
    ) -> Result<T, AdmissionStoreError> {
        private_files::create_private_dir(&self.root)?;
        let _lock =
            private_files::lock_private_exclusive(&self.root.join("journal.lock"), || Ok(()))?;
        let journal = self.load(&self.root.join("journal.json"))?;
        f(journal.as_ref())
    }
    fn transaction<T>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T, AdmissionStoreError>,
    ) -> Result<T, AdmissionStoreError> {
        private_files::create_private_dir(&self.root)?;
        let _lock =
            private_files::lock_private_exclusive(&self.root.join("journal.lock"), || Ok(()))?;
        let path = self.root.join("journal.json");
        let location = self.location()?;
        let mut journal: Journal = self.load(&path)?.unwrap_or_else(|| Journal {
            version: 1,
            target: uuid::Uuid::new_v4().to_string(),
            location,
            records: Vec::new(),
        });
        let result = f(&mut journal)?;
        let pruned = prune(&mut journal, now_unix());
        private_files::write_private_json_atomic(&path, &journal, || Ok(()))?;
        self.remove_run_state(&pruned);
        Ok(result)
    }
    /// Best effort: the private per-run state of pruned admissions. A file
    /// left behind is never authority (its journal record is gone).
    fn remove_run_state(&self, pruned: &[(ProjectId, uuid::Uuid)]) {
        let Some(home) = self.root.parent() else {
            return;
        };
        for (project, run) in pruned {
            let _ = private_files::remove_private_file(
                &home
                    .join("project-job-admissions")
                    .join(format!("{run}.json")),
            );
            let snapshot = home
                .join("project-runs")
                .join(project.to_string())
                .join(run.to_string());
            if std::fs::symlink_metadata(&snapshot).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_dir_all(&snapshot);
            }
        }
    }
    pub fn target(&self) -> Result<String, AdmissionStoreError> {
        if let Some(target) = self.read(|j| Ok(j.map(|j| j.target.clone())))? {
            return Ok(target);
        }
        self.transaction(|j| Ok(j.target.clone()))
    }
    pub fn issue(&self, record: AdmissionRecord) -> Result<(), AdmissionStoreError> {
        self.transaction(|j| {
            if !record.version.is_supported() {
                return Err(AdmissionRefusal::UnsupportedVersion.into());
            }
            if record.binding.target != j.target {
                return Err(AdmissionRefusal::TargetMismatch.into());
            }
            if record.state != AdmissionState::Issued
                || record.binding.job_id.is_some()
                || j.records.iter().any(|r| {
                    r.record.binding.run_id == record.binding.run_id
                        || r.record.token_hash == record.token_hash
                })
            {
                return Err(AdmissionRefusal::Replayed.into());
            }
            j.records.push(StoredAdmission {
                record,
                intent_digest: None,
            });
            Ok(())
        })
    }
    pub fn presented(
        &self,
        token: &AdmissionToken,
        target: &str,
        caller: &str,
        project: ProjectId,
        now: u64,
    ) -> Result<AdmissionRecord, AdmissionStoreError> {
        self.read(|j| {
            let r = j
                .into_iter()
                .flat_map(|j| j.records.iter())
                .find(|r| r.record.token_hash.matches(token))
                .ok_or(AdmissionRefusal::Unknown)?;
            check(&r.record, target, caller, project, now)?;
            if !r.record.enqueue_right_available(now) {
                return Err(AdmissionRefusal::Replayed.into());
            }
            Ok(r.record.clone())
        })
    }
    /// Atomic one-shot reservation. Publication failure never restores Issued.
    pub fn enqueue(
        &self,
        token: &AdmissionToken,
        binding: &AdmissionBinding,
        intent_digest: String,
        now: u64,
    ) -> Result<AdmissionRecord, AdmissionStoreError> {
        self.transaction(|j| {
            if j.records
                .iter()
                .any(|r| binding.job_id.is_some() && r.record.binding.job_id == binding.job_id)
            {
                return Err(AdmissionRefusal::Replayed.into());
            }
            let r = j
                .records
                .iter_mut()
                .find(|r| r.record.token_hash.matches(token))
                .ok_or(AdmissionRefusal::Unknown)?;
            check(
                &r.record,
                &binding.target,
                &binding.caller,
                binding.project_id,
                now,
            )?;
            if r.record.binding.run_id != binding.run_id {
                return Err(AdmissionRefusal::RunMismatch.into());
            }
            if !r.record.enqueue_right_available(now) {
                return Err(AdmissionRefusal::Replayed.into());
            }
            if binding.job_id.as_ref().is_none_or(String::is_empty) {
                return Err(AdmissionRefusal::JobMismatch.into());
            }
            r.record.binding.job_id.clone_from(&binding.job_id);
            r.record.state = AdmissionState::Enqueued;
            r.intent_digest = Some(intent_digest);
            Ok(r.record.clone())
        })
    }
    pub fn for_run(&self, run: uuid::Uuid) -> Result<Option<StoredAdmission>, AdmissionStoreError> {
        self.read(|j| {
            Ok(j.into_iter()
                .flat_map(|j| j.records.iter())
                .find(|r| r.record.binding.run_id == run)
                .cloned())
        })
    }
    pub fn for_job(&self, job: &str) -> Result<Option<StoredAdmission>, AdmissionStoreError> {
        // Default-only targets need no project store (including unsupported
        // named-project platforms). An existing malformed/symlinked store
        // still enters the strict reader and fails closed.
        match std::fs::symlink_metadata(&self.root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(DataError::io(&self.root, error).into()),
            Ok(_) => {}
        }
        self.read(|j| {
            Ok(j.into_iter()
                .flat_map(|j| j.records.iter())
                .find(|r| r.record.binding.job_id.as_deref() == Some(job))
                .cloned())
        })
    }
    /// Dequeue is a durable CAS. Started means outcome may be uncertain: no
    /// automatic restart/retry. Recovery needs a separate proven-safe retry.
    pub fn start(
        &self,
        binding: &AdmissionBinding,
        digest: &str,
        now: u64,
    ) -> Result<AdmissionRecord, AdmissionStoreError> {
        self.transaction(|j| {
            let r = j
                .records
                .iter_mut()
                .find(|r| r.record.binding.run_id == binding.run_id)
                .ok_or(AdmissionRefusal::Unknown)?;
            check(
                &r.record,
                &binding.target,
                &binding.caller,
                binding.project_id,
                now,
            )?;
            if r.record.binding != *binding || r.intent_digest.as_deref() != Some(digest) {
                return Err(AdmissionRefusal::JobMismatch.into());
            }
            if r.record.state != AdmissionState::Enqueued {
                return Err(AdmissionRefusal::Replayed.into());
            }
            r.record.state = AdmissionState::Started;
            Ok(r.record.clone())
        })
    }
    pub fn check_started(&self, binding: &AdmissionBinding) -> Result<(), AdmissionStoreError> {
        self.read(|j| {
            let r = j
                .into_iter()
                .flat_map(|j| j.records.iter())
                .find(|r| r.record.binding.run_id == binding.run_id)
                .ok_or(AdmissionRefusal::Unknown)?;
            check(
                &r.record,
                &binding.target,
                &binding.caller,
                binding.project_id,
                0,
            )?;
            if r.record.binding != *binding {
                return Err(AdmissionRefusal::JobMismatch.into());
            }
            if r.record.state != AdmissionState::Started {
                return Err(AdmissionRefusal::Replayed.into());
            }
            Ok(())
        })
    }
    /// Revocation is irreversible and applies only to a usable admission
    /// (issued, enqueued or started); finished history is never rewritten.
    /// The record names who revoked it and when. Returns the state it had: a
    /// `Started` run is not stopped, the revocation takes effect at its next
    /// checkpoint. Revoking a revoked admission changes nothing.
    pub fn revoke(&self, run: uuid::Uuid, by: &str) -> Result<AdmissionState, AdmissionStoreError> {
        self.transaction(|j| {
            let r = j
                .records
                .iter_mut()
                .find(|r| r.record.binding.run_id == run)
                .ok_or(AdmissionRefusal::Unknown)?;
            let previous = r.record.state.clone();
            match previous {
                AdmissionState::Issued | AdmissionState::Enqueued | AdmissionState::Started => {
                    r.record.state = AdmissionState::Revoked {
                        reason: format!("revoked by {by} at {}", now_unix()),
                    };
                }
                AdmissionState::Revoked { .. } => {}
                AdmissionState::Terminal => return Err(AdmissionRefusal::Replayed.into()),
            }
            Ok(previous)
        })
    }
    pub fn finish(&self, binding: &AdmissionBinding) -> Result<(), AdmissionStoreError> {
        self.transaction(|j| {
            let r = j
                .records
                .iter_mut()
                .find(|r| r.record.binding.run_id == binding.run_id)
                .ok_or(AdmissionRefusal::Unknown)?;
            if r.record.binding != *binding {
                return Err(AdmissionRefusal::JobMismatch.into());
            }
            // A command can finish with a refusal before start. Its completed
            // job still cannot be revived by a later retry of the queue row.
            if matches!(
                r.record.state,
                AdmissionState::Enqueued | AdmissionState::Started
            ) {
                r.record.state = AdmissionState::Terminal;
            }
            Ok(())
        })
    }
}
fn check(
    r: &AdmissionRecord,
    target: &str,
    caller: &str,
    project: ProjectId,
    now: u64,
) -> Result<(), AdmissionStoreError> {
    if !r.version.is_supported() {
        return Err(AdmissionRefusal::UnsupportedVersion.into());
    }
    if r.binding.target != target {
        return Err(AdmissionRefusal::TargetMismatch.into());
    }
    if r.binding.caller != caller {
        return Err(AdmissionRefusal::CallerMismatch.into());
    }
    if r.binding.project_id != project {
        return Err(AdmissionRefusal::ProjectChanged.into());
    }
    if matches!(r.state, AdmissionState::Revoked { .. }) {
        return Err(AdmissionRefusal::Revoked.into());
    }
    if r.state == AdmissionState::Terminal {
        return Err(AdmissionRefusal::Replayed.into());
    }
    if r.is_expired(now) {
        return Err(AdmissionRefusal::Expired.into());
    }
    Ok(())
}

/// The journal is refused above this size rather than read without a bound.
pub const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
/// How long a finished, revoked or expired admission is kept after it can
/// no longer be used, so a late presentation is still recognized.
pub const ADMISSION_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Drop records that can never be used again (terminal, revoked or expired
/// before starting) once their retention has passed. A started run is kept
/// until it finishes. Returns the pruned `(project, run)` pairs.
fn prune(journal: &mut Journal, now: u64) -> Vec<(ProjectId, uuid::Uuid)> {
    let mut pruned = Vec::new();
    journal.records.retain(|stored| {
        let r = &stored.record;
        let finished = match r.state {
            AdmissionState::Terminal | AdmissionState::Revoked { .. } => true,
            AdmissionState::Issued | AdmissionState::Enqueued => r.is_expired(now),
            AdmissionState::Started => false,
        };
        let keep_until = r
            .unstarted_expiry()
            .max(r.issued_at)
            .saturating_add(ADMISSION_RETENTION_SECS);
        if finished && now >= keep_until {
            pruned.push((r.binding.project_id, r.binding.run_id));
            false
        } else {
            true
        }
    });
    pruned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(state: AdmissionState, issued_at: u64) -> StoredAdmission {
        StoredAdmission {
            record: AdmissionRecord {
                version: AdmissionSnapshotVersion::CURRENT,
                token_hash: AdmissionToken::from_entropy([issued_at as u8; 32]).hash(),
                binding: AdmissionBinding {
                    target: "t".into(),
                    caller: "owner".into(),
                    project_id: ProjectId::new(),
                    run_id: uuid::Uuid::new_v4(),
                    job_id: None,
                },
                identities: AdmissionIdentities {
                    revision: "r".into(),
                    metadata_digest: "m".into(),
                    bindings_digest: "b".into(),
                    setup_source: crate::data::project::SetupSource::Project,
                    setup_identity: "i".into(),
                },
                issued_at,
                queue_deadline: None,
                state,
            },
            intent_digest: None,
        }
    }

    /// Review finding M6: unusable records are pruned after their retention;
    /// usable and started ones are kept.
    #[test]
    fn only_unusable_records_past_retention_are_pruned() {
        let day = 24 * 60 * 60;
        let now = 100 * day;
        let old = now - ADMISSION_UNSTARTED_TTL_SECS - ADMISSION_RETENTION_SECS - 1;
        let mut journal = Journal {
            version: 1,
            target: "t".into(),
            location: "l".into(),
            records: vec![
                stored(AdmissionState::Terminal, old),
                stored(AdmissionState::Revoked { reason: "x".into() }, old),
                stored(AdmissionState::Issued, old),
                stored(AdmissionState::Started, old),
                stored(AdmissionState::Terminal, now - day),
                stored(AdmissionState::Issued, now - 1),
            ],
        };
        let pruned = prune(&mut journal, now);
        assert_eq!(pruned.len(), 3);
        let left: Vec<_> = journal
            .records
            .iter()
            .map(|r| r.record.state.clone())
            .collect();
        assert_eq!(
            left,
            [
                AdmissionState::Started,
                AdmissionState::Terminal,
                AdmissionState::Issued
            ]
        );
    }
}
