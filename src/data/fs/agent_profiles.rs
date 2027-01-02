//! Owner-private profile records. The manifest is the only mutable durable
//! record; a free OS lease never implies that an execution stopped.
use super::{private_files::*, DataPaths};
use crate::data::error::DataError;
use crate::data::fs::path_guard::TrustedBase;
use crate::data::ids::ExecutionId;
use crate::data::session::{AgentName, Session};
use crate::data::settings_profile::{NativeSessionId, ProfileState, SettingsProfileName};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const MAX_NATIVE_SESSIONS: usize = 10_000;
/// Holds the keyed hashes of each run's redaction set.
const REDACTION_DIR: &str = "redaction";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRepository {
    pub key: String,
    pub root_sha256: String,
}
#[derive(Debug, Clone)]
pub struct ProfileRepoBinding {
    pub root: PathBuf,
    pub repository: ProfileRepository,
}
impl ProfileRepoBinding {
    pub fn from_session(session: &Session) -> Result<Self, DataError> {
        Self::new(session.definition_root())
    }
    pub fn new(root: &Path) -> Result<Self, DataError> {
        let root = std::fs::canonicalize(root).map_err(|e| DataError::io(root, e))?;
        let hash = super::hash::sha256_hex(root.to_string_lossy().as_bytes());
        Ok(Self {
            root,
            repository: ProfileRepository {
                key: hash[..16].into(),
                root_sha256: hash,
            },
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStateAtExit {
    Complete,
    Interrupted,
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeSessionRecord {
    pub id: NativeSessionId,
    pub first_generation: u64,
    pub last_generation: u64,
    pub created_at: String,
    pub last_used_at: String,
    pub execution_id: ExecutionId,
    pub turn_state: TurnStateAtExit,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    Published,
    RetainedPrevious,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfilePublication {
    pub generation: u64,
    pub at: String,
    pub status: PublicationStatus,
    pub reason: Option<String>,
    /// For the notice at the end of the run; the lasting record is
    /// [`ProfileManifest::refused_sessions`].
    #[serde(skip)]
    pub report: SessionReport,
}
/// What a publication kept of an aw run, and what it did not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionReport {
    /// The run's own sessions that can be resumed.
    pub kept: Vec<NativeSessionId>,
    /// Sessions by ID, and why each cannot be resumed.
    pub refused: std::collections::BTreeMap<String, String>,
    /// Hooks whose state was dropped from the sessions that were kept.
    pub hooks: std::collections::BTreeSet<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    Running,
    Publishing,
    OwnerLost,
    LivenessUnknown,
    RuntimeUnavailable,
    SnapshotRejected,
    SnapshotIo,
    CleanupTimeout,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileCleanup {
    pub reason: CleanupReason,
    pub since: String,
    pub last_attempt: Option<String>,
    pub last_error: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileOwner {
    /// Lost comparison material after a crash forbids publishing new history.
    #[serde(default)]
    pub redaction_required: bool,
    /// A crash during import must retain the previous complete generation.
    #[serde(default)]
    pub run_initialized: bool,
    #[serde(default)]
    pub native_identity_rejected: bool,
    /// The cancellation deadline passed with the runtime client still alive,
    /// so a container that no lookup finds may yet be created and started.
    #[serde(default)]
    pub stop_unconfirmed: bool,
    /// Written just before the runtime is asked to create the container.
    /// Without it no container of this execution can exist.
    #[serde(default)]
    pub launch_attempted: bool,
    /// The runtime endpoint that ran this execution. Only that endpoint can
    /// prove its container gone. `None` in records of an older awman, and
    /// for a runtime that has no endpoint identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_endpoint: Option<String>,
    pub execution_id: ExecutionId,
    /// The run served a command of the daemon's worker, so its credentials
    /// came from the daemon that uses this data folder. Only that daemon can
    /// tell that one of them changed. A foreground run has no such owner: no
    /// later process is known to have its environment.
    #[serde(default)]
    pub worker: bool,
    /// The fixed Git name and email that the run was given. They are not
    /// secret, but its output is redacted with them, and a command's own flag
    /// can have set them: nothing else on this machine knows them then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_identity: Vec<String>,
    pub session_id: String,
    pub command_id: Option<String>,
    pub runtime: String,
    pub resource_name: String,
    pub resource_label: String,
    pub owner_pid: u32,
    pub started_at: String,
    pub cancel_timeout: String,
    pub output_drain_timeout: String,
    pub base_generation: u64,
    pub agent_session: Option<NativeSessionId>,
    pub observed_native_sessions: Vec<NativeSessionId>,
}
/// An interrupted run whose history waits for a process that knows every
/// secret value the run was given, for example the command secrets that only
/// its caller has. Its private copy and its hashes stay owner-only at
/// [`ProfileLease::run_dir`] until they are proven, refused or too old.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingHistory {
    pub execution_id: ExecutionId,
    pub native_sessions: Vec<NativeSessionId>,
    pub base_generation: u64,
    /// When recovery found the run lost.
    pub since: String,
    /// See [`ProfileOwner::worker`].
    #[serde(default)]
    pub worker: bool,
    /// See [`ProfileOwner::git_identity`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_identity: Vec<String>,
    /// The history is published; only its private copy is left to remove.
    #[serde(default)]
    pub published: bool,
}
/// A conversation that may not be resumed any more, and the stable reason.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefusedNativeSession {
    pub id: NativeSessionId,
    pub reason: String,
    pub execution_id: ExecutionId,
    pub at: String,
}
/// The oldest refusals are dropped beyond this many: such a conversation is
/// then simply not found, unless an earlier state of it was published.
const MAX_REFUSED_SESSIONS: usize = 1_000;
/// The keyed hashes of a run's redaction set: never a value, and never the
/// key. `check` tells a replaced key from a set that holds nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactionRecord {
    pub schema: u32,
    pub execution_id: ExecutionId,
    pub check: String,
    pub values: Vec<RedactionRecordValue>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionRecordValue {
    pub hash: String,
    /// The value came with the command and has no source on this machine.
    pub caller: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileManifest {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub refused_sessions: std::collections::BTreeMap<String, String>,
    pub schema: u32,
    pub repository: ProfileRepository,
    pub provider: String,
    #[serde(default)]
    pub state_layout: String,
    pub name: SettingsProfileName,
    pub created_at: String,
    pub state: ProfileState,
    pub current_generation: u64,
    pub owner: Option<ProfileOwner>,
    pub cleanup: Option<ProfileCleanup>,
    pub last_publication: Option<ProfilePublication>,
    pub native_sessions: Vec<NativeSessionRecord>,
    #[serde(default)]
    pub history_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingHistory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedNativeSession>,
}
pub fn now() -> String {
    awman_time::Utc::now().to_rfc3339()
}
impl ProfileManifest {
    pub fn new(repo: &ProfileRepoBinding, agent: &AgentName, name: &SettingsProfileName) -> Self {
        Self {
            schema: 1,
            repository: repo.repository.clone(),
            provider: agent.as_str().into(),
            state_layout: String::new(),
            name: name.clone(),
            created_at: now(),
            state: ProfileState::Inactive,
            current_generation: 0,
            owner: None,
            cleanup: None,
            last_publication: None,
            native_sessions: vec![],
            refused_sessions: Default::default(),
            history_unavailable: None,
            pending: vec![],
            refused: vec![],
        }
    }
    /// Refuse every conversation in `ids` from now on.
    pub fn refuse(
        &mut self,
        ids: impl IntoIterator<Item = NativeSessionId>,
        execution_id: &ExecutionId,
        reason: &str,
    ) {
        for id in ids {
            self.refused.retain(|refused| refused.id != id);
            self.refused.push(RefusedNativeSession {
                id,
                reason: reason.into(),
                execution_id: execution_id.clone(),
                at: now(),
            });
        }
        let excess = self.refused.len().saturating_sub(MAX_REFUSED_SESSIONS);
        self.refused.drain(..excess);
    }
    /// Whether a run's private copy still belongs to this profile.
    fn keeps_run(&self, id: &str) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| owner.execution_id.as_str() == id)
            || self
                .pending
                .iter()
                .any(|pending| pending.execution_id.as_str() == id)
    }
}
#[derive(Debug, Clone)]
pub struct ProfileLayout {
    /// Beneath the data home's trusted base, spelled lexically below it.
    root: TrustedBase,
    repository: ProfileRepository,
    agent: String,
    name: SettingsProfileName,
    boundary: TrustedBase,
}
impl ProfileLayout {
    pub fn new(
        paths: &DataPaths,
        repo: &ProfileRepoBinding,
        agent: &AgentName,
        name: &SettingsProfileName,
    ) -> Self {
        Self {
            root: paths
                .agent_profiles_dir(&repo.root)
                .beneath(agent.as_str())
                .beneath(name.as_str()),
            repository: repo.repository.clone(),
            agent: agent.as_str().into(),
            name: name.clone(),
            boundary: paths.agent_profiles_dir(&repo.root),
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn exists(&self) -> bool {
        self.root.symlink_metadata().is_ok()
    }
    pub fn try_lock(&self, wait: Duration) -> Result<Option<ProfileLease>, DataError> {
        // Validate each existing component rather than following an alias inside
        // the store. Data home's ancestors may legitimately be shared (e.g. /tmp).
        let parent = self
            .root
            .parent()
            .ok_or_else(|| DataError::Other("profile parent absent".into()))?;
        private_chain(&self.boundary, parent)?;
        let Some(_namespace) = lock_private_timeout(
            &parent.join(format!(".{}.namespace.lock", self.name.as_str())),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        else {
            return Ok(None);
        };
        private_chain(&self.boundary, &self.root)?;
        let lock = self.root.join("profile.lock");
        let Some(file) = lock_private_timeout(&lock, LockMode::Exclusive, wait, || Ok(()))? else {
            return Ok(None);
        };
        // A delete may have unlinked the inode while this caller waited. Never
        // authorize a new writer using a lease on that old inode.
        let current = open_private_file(&lock)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let a = file.metadata().map_err(|e| DataError::io(&lock, e))?;
            let b = current.metadata().map_err(|e| DataError::io(&lock, e))?;
            if a.ino() != b.ino() || a.dev() != b.dev() {
                return Err(DataError::Other("profile was deleted; retry".into()));
            }
        }
        for child in ["generations", "staging", "runs", REDACTION_DIR] {
            create_private_dir(&self.root.join(child))?;
        }
        // The private chain has been validated and this lease owns the store.
        // The root is already in the data home's trusted spelling; every
        // guest-writable component below the run root stays unchecked until
        // it is opened through the secure copier/config reader.
        Ok(Some(ProfileLease {
            layout: self.clone(),
            _file: file,
        }))
    }
}
fn private_chain(boundary: &Path, root: &Path) -> Result<(), DataError> {
    let data_home = boundary.ancestors().nth(4).unwrap_or(boundary);
    // Configuration may legitimately place the data home below a symlinked
    // system path (for example macOS /var). Enforce the private-chain policy
    // only from the profile store boundary down.
    let mut path = PathBuf::new();
    for part in root.components() {
        path.push(part);
        if path.starts_with(data_home) {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                check_store_parent(&path, data_home, &meta)?;
            }
        }
        if !path.starts_with(boundary) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            check_store_parent(&path, data_home, &meta)?;
            if meta.file_type().is_symlink() {
                return Err(DataError::Other("profile path contains a symlink".into()));
            }
        }
        if path.starts_with(boundary) {
            create_private_dir(&path)?;
        }
    }
    Ok(())
}
pub struct ProfileLease {
    layout: ProfileLayout,
    _file: File,
}
impl ProfileLease {
    pub fn layout(&self) -> &ProfileLayout {
        &self.layout
    }
    pub fn read_manifest(&self) -> Result<Option<ProfileManifest>, DataError> {
        let m = read_manifest(&self.layout.root.join("manifest.json"))?;
        if let Some(m) = &m {
            self.validate(m)?;
        }
        Ok(m)
    }
    fn validate(&self, m: &ProfileManifest) -> Result<(), DataError> {
        if m.schema > 1 {
            return Err(DataError::Other("profile created by a newer awman".into()));
        }
        if m.schema != 1
            || m.repository != self.layout.repository
            || m.provider != self.layout.agent
            || m.name != self.layout.name
        {
            return Err(DataError::Other(
                "profile directory belongs to a different repository or agent".into(),
            ));
        }
        if m.refused_sessions.len() > 128
            || m.refused_sessions.iter().any(|(id, reason)| {
                id.len() > 36 || reason.len() > 1024 || reason.chars().any(char::is_control)
            })
        {
            return Err(DataError::Other(
                "invalid bounded profile refusal record".into(),
            ));
        }
        if m.native_sessions.len() > MAX_NATIVE_SESSIONS
            || (m.state.admits_writer() && (m.owner.is_some() || m.cleanup.is_some()))
            || (!m.state.admits_writer() && m.owner.is_none())
        {
            return Err(DataError::Other(
                "inconsistent profile ownership record".into(),
            ));
        }
        Ok(())
    }
    pub fn write_manifest(&self, m: &ProfileManifest) -> Result<(), DataError> {
        self.validate(m)?;
        if serde_json::to_vec_pretty(m)
            .map_err(|source| DataError::ConfigSerialize { source })?
            .len() as u64
            > MAX_MANIFEST_BYTES
        {
            return Err(DataError::Other("profile manifest exceeds 1 MiB".into()));
        }
        write_private_json_atomic(&self.layout.root.join("manifest.json"), m, || Ok(()))
    }
    pub fn run_dir(&self, id: &ExecutionId) -> PathBuf {
        self.layout.root.join("runs").join(id.as_str())
    }
    pub fn create_run_dir(&self, id: &ExecutionId) -> Result<PathBuf, DataError> {
        let p = self.run_dir(id);
        create_private_dir_new(&p)?;
        Ok(p)
    }
    /// A published generation's tree: host-owned, beneath the trusted base.
    pub fn generation_tree(&self, n: u64) -> TrustedBase {
        self.generation_dir(n).beneath("tree")
    }
    fn generation_dir(&self, n: u64) -> TrustedBase {
        self.layout
            .root
            .beneath("generations")
            .beneath(format!("g-{n:08}"))
    }
    pub fn begin_staging(&self) -> Result<PathBuf, DataError> {
        let p = self.layout.root.join("staging/snapshot");
        remove_tree(&p)?;
        create_private_dir_new(&p)?;
        create_private_dir_new(&p.join("tree"))?;
        Ok(p)
    }
    pub fn publish(&self, staging: PathBuf, next: &ProfileManifest) -> Result<(), DataError> {
        self.validate(next)?;
        if staging != self.layout.root.join("staging/snapshot") {
            return Err(DataError::Other("foreign profile staging path".into()));
        }
        let old = self.read_manifest()?.map_or(0, |m| m.current_generation);
        if next.current_generation != old + 1 {
            return Err(DataError::Other("stale profile generation".into()));
        }
        let target = self.generation_dir(next.current_generation);
        // Only an uncommitted generation can occupy the next name after a crash.
        remove_tree(&target)?;
        let snapshot = staging.join("snapshot.json");
        let mut metadata = read_private_json::<serde_json::Value>(&snapshot)?
            .ok_or_else(|| DataError::Other("profile snapshot metadata absent".into()))?;
        metadata["generation"] = serde_json::json!(next.current_generation);
        write_private_json_atomic(&snapshot, &metadata, || Ok(()))?;
        sync_tree(&staging)?;
        std::fs::rename(&staging, &target).map_err(|e| DataError::io(&target, e))?;
        sync_private_dir(&self.layout.root.join("generations"));
        self.write_manifest(next)
    }
    /// The keyed hashes of a run's redaction set. Beside the run's private
    /// copy, never inside it: the guest can write there.
    pub fn redaction_record_path(&self, id: &ExecutionId) -> PathBuf {
        self.layout
            .root
            .join(REDACTION_DIR)
            .join(format!("{}.json", id.as_str()))
    }
    /// The run's hashes; `None` when they are absent or not this run's.
    pub fn read_redaction_record(
        &self,
        id: &ExecutionId,
    ) -> Result<Option<RedactionRecord>, DataError> {
        Ok(
            read_private_json::<RedactionRecord>(&self.redaction_record_path(id))?
                .filter(|record| record.schema == 1 && &record.execution_id == id),
        )
    }
    /// Remove a run's private copy and its hashes. The copy goes first: hashes
    /// without a copy prove nothing about anything that is left.
    pub fn remove_run_dir(&self, id: &ExecutionId) -> Result<(), DataError> {
        self.remove_run_tree(id)?;
        remove_tree(&self.redaction_record_path(id))
    }
    /// Remove what a crash or an older awman left of runs that `m` no longer
    /// names: an unredacted copy never stays without a record that ends it.
    pub fn sweep_runs(&self, m: &ProfileManifest) -> Result<(), DataError> {
        for child in ["runs", REDACTION_DIR] {
            let dir = self.layout.root.join(child);
            for entry in std::fs::read_dir(&dir).map_err(|e| DataError::io(&dir, e))? {
                let entry = entry.map_err(|e| DataError::io(&dir, e))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !m.keeps_run(name.strip_suffix(".json").unwrap_or(&name)) {
                    remove_tree(&entry.path())?;
                }
            }
        }
        Ok(())
    }
    fn remove_run_tree(&self, id: &ExecutionId) -> Result<(), DataError> {
        let runs = self.layout.root.join("runs");
        let live = self.run_dir(id);
        let tombstone = runs.join(format!(".{}.removing", id.as_str()));
        // A previous interrupted removal leaves only a hidden tombstone. Never
        // make that partially removed tree visible at the live run path.
        remove_tree(&tombstone)?;
        match std::fs::rename(&live, &tombstone) {
            Ok(()) => sync_private_dir(&runs),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(DataError::io(&live, e)),
        }
        remove_tree(&tombstone)
    }
    /// Remove every generation but `keep` and the ones that a pending history
    /// is based on.
    pub fn prune_generations(&self, keep: &[u64]) -> Result<(), DataError> {
        let mut keep = keep.to_vec();
        if let Some(m) = self.read_manifest()? {
            keep.extend(m.pending.iter().map(|pending| pending.base_generation));
        }
        let dir = self.layout.root.join("generations");
        for e in std::fs::read_dir(&dir).map_err(|e| DataError::io(&dir, e))? {
            let p = e.map_err(|e| DataError::io(&dir, e))?.path();
            if !keep.iter().any(|n| *p == *self.generation_dir(*n)) {
                remove_tree(&p)?;
            }
        }
        Ok(())
    }
    pub fn remove_uninitialized(self) -> Result<(), DataError> {
        if self.read_manifest()?.is_some() {
            return Err(DataError::Other("profile is initialized".into()));
        }
        let parent = self.layout.root.parent().unwrap();
        let _namespace = lock_private_timeout(
            &parent.join(format!(".{}.namespace.lock", self.layout.name.as_str())),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        .ok_or(DataError::ProfileLockBusy)?;
        remove_tree(&self.layout.root)
    }
    pub fn remove_profile(self) -> Result<(), DataError> {
        let parent = self.layout.root.parent().unwrap();
        let _namespace = lock_private_timeout(
            &parent.join(format!(".{}.namespace.lock", self.layout.name.as_str())),
            LockMode::Exclusive,
            Duration::ZERO,
            || Ok(()),
        )?
        .ok_or(DataError::ProfileLockBusy)?;
        let m = self
            .read_manifest()?
            .ok_or_else(|| DataError::Other("profile not found".into()))?;
        if !m.state.admits_writer() {
            return Err(DataError::ProfileLockBusy);
        }
        let root = &self.layout.root;
        let parent = root.parent().unwrap();
        let tombstone = parent.join(format!(
            ".{}.deleting-{}",
            self.layout.name,
            uuid::Uuid::new_v4()
        ));
        std::fs::rename(root, &tombstone).map_err(|e| DataError::io(root, e))?;
        sync_private_dir(parent);
        remove_tree(&tombstone)?;
        Ok(())
    }
}
fn read_manifest(path: &Path) -> Result<Option<ProfileManifest>, DataError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(DataError::io(path, e)),
    }
    let file = open_private_file(path)?;
    let mut bytes = vec![];
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| DataError::io(path, e))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(DataError::Other("profile manifest exceeds 1 MiB".into()));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| DataError::Other(format!("invalid profile manifest: {e}")))
}
/// Removal never follows a symlink, including links planted by a guest.
pub fn remove_tree(path: &Path) -> Result<(), DataError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(DataError::io(path, e)),
    }
    .map_err(|e| DataError::io(path, e))
}
fn sync_tree(path: &Path) -> Result<(), DataError> {
    let m = std::fs::symlink_metadata(path).map_err(|e| DataError::io(path, e))?;
    if m.is_dir() {
        create_private_dir(path)?;
        for e in std::fs::read_dir(path).map_err(|e| DataError::io(path, e))? {
            sync_tree(&e.map_err(|e| DataError::io(path, e))?.path())?;
        }
    } else if !m.is_file() || m.file_type().is_symlink() {
        return Err(DataError::Other("unsafe profile snapshot entry".into()));
    }
    let f = if m.is_file() {
        open_private_file(path)?
    } else {
        File::open(path).map_err(|e| DataError::io(path, e))?
    };
    f.sync_all().map_err(|e| DataError::io(path, e))
}
#[derive(Debug, Clone, Serialize)]
pub struct ProfileListing {
    pub agent: String,
    pub name: String,
    pub state: ProfileState,
    pub created_at: Option<String>,
    pub current_generation: u64,
    pub native_session_count: usize,
    pub execution_id: Option<ExecutionId>,
    pub cleanup_reason: Option<String>,
    pub last_publication: Option<ProfilePublication>,
    /// Interrupted runs whose history waits for its secrets. A count: a
    /// listing never names a conversation.
    #[serde(skip_serializing_if = "is_zero")]
    pub waiting_history_count: usize,
    #[serde(skip)]
    pub pending: Vec<PendingHistory>,
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
/// Every profile below the data folder, whichever repository it belongs to,
/// with its record as it reads now. What cannot be read safely is skipped and
/// logged, so one damaged store never hides another.
pub fn every_profile(paths: &DataPaths) -> Vec<(ProfileLayout, ProfileManifest)> {
    let mut found = vec![];
    for (key, repo) in children(&paths.repos_dir()) {
        let boundary = repo.beneath(crate::data::settings_profile::AGENT_PROFILES_DIR);
        for (agent, agent_dir) in children(&boundary) {
            for (name, root) in children(&agent_dir) {
                let (Ok(_), Ok(name)) = (AgentName::new(&agent), SettingsProfileName::parse(&name))
                else {
                    continue;
                };
                let read = check_existing_chain(&boundary, &root)
                    .and_then(|()| read_manifest(&root.join("manifest.json")));
                let manifest = match read {
                    Ok(Some(manifest)) => manifest,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(profile = %root.display(), %error, "a settings profile cannot be read");
                        continue;
                    }
                };
                // The lease validates everything else.
                if manifest.repository.key == key {
                    let layout = ProfileLayout {
                        repository: manifest.repository.clone(),
                        agent: agent.clone(),
                        name,
                        boundary: boundary.clone(),
                        root,
                    };
                    found.push((layout, manifest));
                }
            }
        }
    }
    found
}
/// The named children of `dir`; none when it is absent or unreadable.
fn children(dir: &TrustedBase) -> Vec<(String, TrustedBase)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let names = entries.flatten().map(|entry| entry.file_name());
    names
        .filter_map(|name| name.into_string().ok())
        .map(|name| (name.clone(), dir.beneath(name)))
        .collect()
}
pub fn list_profiles(
    paths: &DataPaths,
    repo: &ProfileRepoBinding,
    agent: Option<&AgentName>,
) -> Result<Vec<ProfileListing>, DataError> {
    let root = paths.agent_profiles_dir(&repo.root);
    let mut out = vec![];
    if std::fs::symlink_metadata(&root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(out);
    }
    check_existing_chain(&root, &root)?;
    for a in std::fs::read_dir(&root).map_err(|e| DataError::io(&root, e))? {
        let a = a.map_err(|e| DataError::io(&root, e))?;
        let Some(an) = a.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if AgentName::new(&an).is_err() || agent.is_some_and(|v| v.as_str() != an) {
            continue;
        }
        if check_existing_chain(&root, &a.path()).is_err() {
            // An unsafe/foreign provider directory must not block unrelated
            // profiles in this repository.
            continue;
        }
        let entries = match std::fs::read_dir(a.path()) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for n in entries {
            let n = n.map_err(|e| DataError::io(a.path(), e))?;
            let name = n.file_name().to_string_lossy().into_owned();
            if SettingsProfileName::parse(&name).is_err() {
                continue;
            }
            let m = check_existing_chain(&root, &n.path())
                .and_then(|_| read_manifest(&n.path().join("manifest.json")));
            let mut row = ProfileListing {
                agent: an.clone(),
                name: name.clone(),
                state: ProfileState::Closing,
                created_at: None,
                current_generation: 0,
                native_session_count: 0,
                execution_id: None,
                cleanup_reason: Some("manifest unreadable".into()),
                last_publication: None,
                waiting_history_count: 0,
                pending: vec![],
            };
            if let Ok(Some(m)) = m {
                if m.schema == 1
                    && m.repository == repo.repository
                    && m.provider == an
                    && m.name.as_str() == name
                {
                    row.state = m.state;
                    row.created_at = Some(m.created_at);
                    row.current_generation = m.current_generation;
                    row.native_session_count = m.native_sessions.len();
                    row.execution_id = m.owner.map(|o| o.execution_id);
                    row.cleanup_reason = m.cleanup.map(|c| {
                        serde_json::to_value(c.reason)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_default()
                    });
                    row.last_publication = m.last_publication;
                    row.waiting_history_count =
                        m.pending.iter().filter(|run| !run.published).count();
                    row.pending = m.pending;
                }
            }
            out.push(row);
        }
    }
    out.sort_by(|a, b| (&a.agent, &a.name).cmp(&(&b.agent, &b.name)));
    Ok(out)
}

pub fn record_command_owner(
    paths: &super::ApiPaths,
    session: &str,
    command: &str,
    owner: bool,
) -> Result<(), DataError> {
    write_private_json_atomic(
        &paths
            .command_dir(session, command)
            .join("profile-owner.json"),
        &owner,
        || Ok(()),
    )
}
pub fn command_owner(
    paths: &super::ApiPaths,
    session: &str,
    command: &str,
) -> Result<bool, DataError> {
    Ok(read_private_json::<bool>(
        &paths
            .command_dir(session, command)
            .join("profile-owner.json"),
    )?
    .unwrap_or(false))
}

fn check_existing_chain(boundary: &Path, root: &Path) -> Result<(), DataError> {
    let data_home = boundary.ancestors().nth(4).unwrap_or(boundary);
    let mut path = PathBuf::new();
    for part in root.components() {
        path.push(part);
        let meta = std::fs::symlink_metadata(&path).map_err(|e| DataError::io(&path, e))?;
        check_store_parent(&path, data_home, &meta)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(DataError::Other("unsafe profile directory".into()));
        }
        #[cfg(unix)]
        if path.starts_with(boundary) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
                return Err(DataError::Other(
                    "profile directory is not owner-private".into(),
                ));
            }
        }
    }
    Ok(())
}

fn check_store_parent(
    path: &Path,
    data_home: &Path,
    meta: &std::fs::Metadata,
) -> Result<(), DataError> {
    #[cfg(unix)]
    if path.starts_with(data_home) {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
            return Err(DataError::Other(
                "profile data parents must be owned by this user and not writable by others".into(),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, data_home, meta);
    Ok(())
}
