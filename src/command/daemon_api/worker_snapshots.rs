//! Clean-up of workspace snapshots from any machine, without a session:
//! `POST /v1/worker/snapshots/release`.
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::worker::WorkerApi;
use crate::command::commands::api_server::admission::AdmissionError;
use crate::command::dispatch::ephemeral_secrets::SessionGitCredential;
use crate::command::error::CommandError;
use crate::command::session_create::{validate_repo_url, DEFAULT_REPO_URL_SCHEMES};
use crate::command::session_git_transport::{
    credential_socket_dir, git_auth_scope, git_failure_code, transport_for_credential,
};
use crate::data::fs::api_db::{failure_codes, SqliteSessionStore};
use crate::data::git_transport::GitAuthSpec;
use crate::data::message::RecordingMessageSink;
use crate::data::workspace_snapshot::{
    SessionSnapshots, SnapshotId, SnapshotIdError, SnapshotKey, SnapshotMethodName,
};
use crate::engine::error::EngineError;
use crate::engine::git::push_retry::PUSH_FIRST_ATTEMPT_TIMEOUT;
use crate::engine::git::snapshot::{GitRefs, SnapshotMethod};
use crate::engine::git::transport::TransportGuard;

/// `snapshots` in `/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotStatus {
    /// How new snapshots are stored.
    pub method: SnapshotMethodName,
    /// The methods whose snapshot IDs this awman can use.
    pub readable: Vec<SnapshotMethodName>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotRelease {
    pub repo_url: String,
    pub key: String,
    /// A number of any size, so that one out of range gets its own answer.
    pub lease_epoch: serde_json::Number,
    /// Required, because `null` removes everything: leaving it out by mistake
    /// must not mean the same.
    #[serde(deserialize_with = "required")]
    pub keep: Option<String>,
}

fn required<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(d)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotsReleased {
    /// How many of the snapshots that may go are gone.
    pub removed: usize,
    /// How many are still there. The next call tries them again.
    pub failed: usize,
}

/// The highest `lease_epoch`, which JSON numbers can hold exactly.
const MAX_LEASE_EPOCH: u64 = (1 << 53) - 1;
const MAX_KEY_CHARS: usize = 200;

/// Each running release holds a thread and a Git process.
const MAX_RUNNING_RELEASES: usize = 4;

/// The running releases of one daemon.
pub struct SnapshotReleases {
    stop: RwLock<CancellationToken>,
    slots: Arc<Semaphore>,
}

impl Default for SnapshotReleases {
    fn default() -> Self {
        Self {
            stop: RwLock::default(),
            slots: Arc::new(Semaphore::new(MAX_RUNNING_RELEASES)),
        }
    }
}

impl SnapshotReleases {
    /// Accept releases again when the worker feature starts.
    pub fn start(&self) {
        *self.stop.write().expect("snapshot release lock") = CancellationToken::new();
    }
    /// End every release, and any that a request still begins.
    pub fn stop(&self) {
        self.stop.read().expect("snapshot release lock").cancel();
    }
    fn token(&self) -> CancellationToken {
        let stop = self.stop.read().expect("snapshot release lock");
        stop.child_token()
    }
}

/// [`run`] under the same gate as session creation. A stopping worker ends it,
/// and so does dropping this future, which is what a client disconnect does.
pub async fn release(
    api: &WorkerApi,
    request: SnapshotRelease,
    git_auth: Option<Arc<GitAuthSpec>>,
) -> Result<SnapshotsReleased, AdmissionError> {
    if !api.push_enabled() {
        return Err(AdmissionError::FeatureDisabled);
    }
    let cancel = api.snapshot_releases.token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    run(api, request, git_auth, cancel.clone())
        .await
        .map_err(|error| {
            if cancel.is_cancelled() {
                AdmissionError::FeatureDisabled
            } else {
                AdmissionError::CommandAdmission(error)
            }
        })
}

fn invalid(reason: impl Into<String>) -> CommandError {
    CommandError::SnapshotInvalid {
        reason: reason.into(),
    }
}

fn parse_key(key: &str) -> Result<SnapshotKey, CommandError> {
    if !(1..=MAX_KEY_CHARS).contains(&key.chars().count()) {
        return Err(invalid("key must have 1 to 200 characters"));
    }
    Ok(SnapshotKey::new(key))
}

fn parse_epoch(epoch: &serde_json::Number) -> Result<u64, CommandError> {
    epoch
        .as_u64()
        .filter(|epoch| *epoch <= MAX_LEASE_EPOCH)
        .ok_or_else(|| invalid("lease_epoch must be a whole number from 0 to 9007199254740991"))
}

fn parse_id(field: &str, id: &str) -> Result<SnapshotId, CommandError> {
    match id.parse::<SnapshotId>() {
        Ok(id) if id.epoch() <= MAX_LEASE_EPOCH && id.number() < MAX_LEASE_EPOCH => Ok(id),
        Ok(_) | Err(SnapshotIdError::Invalid) => {
            Err(invalid(format!("{field} is not a snapshot ID")))
        }
        Err(SnapshotIdError::UnknownMethod { method }) => {
            Err(CommandError::SnapshotMethodUnavailable { method })
        }
    }
}

fn parse_id_of(key: &SnapshotKey, field: &str, id: &str) -> Result<SnapshotId, CommandError> {
    let id = parse_id(field, id)?;
    if id.key() != key {
        return Err(invalid(format!("{field} is a snapshot of another key")));
    }
    Ok(id)
}

/// Check `snapshots` of a new session, and return its `from`.
pub fn validate_snapshots(
    snapshots: &SessionSnapshots,
) -> Result<Option<SnapshotId>, CommandError> {
    parse_key(&snapshots.key)?;
    let from = snapshots.from.as_deref();
    from.map(|from| parse_id("from", from)).transpose()
}

/// A session that starts from a snapshot of its own key has seen its epoch.
pub fn first_epoch(snapshots: &SessionSnapshots) -> Option<u64> {
    let from: SnapshotId = snapshots.from.as_deref()?.parse().ok()?;
    (*from.key() == SnapshotKey::new(&snapshots.key)).then(|| from.epoch())
}

/// The one check that a caller still owns the session's line of work: before
/// a snapshot is taken, and again before it is pushed. Until sessions have
/// owner leases, the caller's own number counts, which only goes up.
#[allow(dead_code)]
fn check_epoch(store: &SqliteSessionStore, session: &str, epoch: u64) -> Result<(), CommandError> {
    match store.raise_snapshot_epoch(session, epoch)? {
        true => Ok(()),
        false => Err(CommandError::SnapshotLeaseLost { epoch }),
    }
}

/// Remove the key's snapshots up to `lease_epoch` that are older than `keep`, or all
/// of them without one. `git_auth` serves this request only.
async fn run(
    api: &WorkerApi,
    request: SnapshotRelease,
    git_auth: Option<Arc<GitAuthSpec>>,
    cancel: CancellationToken,
) -> Result<SnapshotsReleased, CommandError> {
    let url = request.repo_url;
    validate_repo_url(&url, DEFAULT_REPO_URL_SCHEMES, git_auth.is_some())?;
    let key = parse_key(&request.key)?;
    // Compared with the snapshots only and stored nowhere: a release needs no
    // lease and locks out no session.
    let epoch = parse_epoch(&request.lease_epoch)?;
    let keep = request
        .keep
        .map(|id| parse_id_of(&key, "keep", &id))
        .transpose()?;
    // A `keep` that a session here still has as `pending` or `failed` is to be
    // `409 snapshot_pending`. There is none until sessions take snapshots.
    let credential = git_auth
        .map(|spec| {
            git_auth_scope(&url).map(|scope| Arc::new(SessionGitCredential { spec, scope }))
        })
        .transpose()?;
    let method = GitRefs {
        engine: (*api.engines.git_engine).clone(),
        transport: transport_for_credential(
            &api.engines.ephemeral_secrets,
            &credential_socket_dir(&api.engines),
            credential.as_ref(),
        )?,
        url,
    };
    let slot = Arc::clone(&api.snapshot_releases.slots)
        .try_acquire_owned()
        .map_err(|_| CommandError::SnapshotReleaseBusy)?;
    let deadline = std::time::Instant::now() + PUSH_FIRST_ATTEMPT_TIMEOUT;
    let mut guard = TransportGuard::new(cancel);
    guard.attempt_end = Some(deadline);
    // The slot and the credential ticket (in `method`) end with the Git work.
    let removal = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        method.remove_older(
            &key,
            epoch,
            keep.as_ref(),
            &mut RecordingMessageSink::new(),
            &guard,
        )
    })
    .await
    .map_err(|error| CommandError::Other(error.to_string()))?
    .map_err(|error| remote_failure(error, std::time::Instant::now() >= deadline))?;
    Ok(SnapshotsReleased {
        removed: removal.removed.len(),
        failed: removal.failed.len(),
    })
}

/// `timed_out`: the deadline of the whole call has passed. A remote that began
/// an answer and then stalled is as unreachable as one that never answered.
fn remote_failure(error: EngineError, timed_out: bool) -> CommandError {
    let message = error.to_string();
    match (&error, git_failure_code(&error)) {
        (EngineError::SnapshotNotFound { id }, _) => {
            CommandError::SnapshotNotFound { id: id.clone() }
        }
        (EngineError::GitAuth { .. }, _) => CommandError::GitAuthFailed { message },
        (_, Some((_, code))) => CommandError::SnapshotRemoteFailed { code, message },
        _ if timed_out => CommandError::SnapshotRemoteFailed {
            code: failure_codes::PUSH_UNREACHABLE,
            message,
        },
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_ran_out_of_time_is_unreachable_not_internal() {
        let stalled = || EngineError::Git("git ls-remote to r: operation timed out".into());
        assert!(matches!(
            remote_failure(stalled(), true),
            CommandError::SnapshotRemoteFailed { code, .. } if code == failure_codes::PUSH_UNREACHABLE
        ));
        // Not known to be the remote's answer, so it may be this machine's fault.
        let local = EngineError::Git("workspace snapshot: git init failed".into());
        assert_eq!(remote_failure(local, false).http_status(), 500);
    }
}
