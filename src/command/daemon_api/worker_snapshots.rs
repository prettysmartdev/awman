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
use crate::command::session_leases::{self, SessionLeases, MAX_LEASE_EPOCH};
use crate::data::fs::api_db::{failure_codes, SqliteSessionStore};
use crate::data::git_transport::GitAuthSpec;
use crate::data::message::RecordingMessageSink;
use crate::data::workspace_snapshot::{SessionSnapshots, SnapshotId, SnapshotIdError, SnapshotKey};
use crate::engine::error::EngineError;
use crate::engine::git::push_retry::PUSH_FIRST_ATTEMPT_TIMEOUT;
use crate::engine::git::snapshot::{SnapshotMethod, SnapshotRemoval};
use crate::engine::git::snapshot_methods::{SnapshotMethods, SnapshotStore};
use crate::engine::git::transport::TransportGuard;
use crate::engine::lease::LeaseFence;

/// `snapshots` in `/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotStatus {
    /// How new snapshots are stored.
    pub method: String,
    /// The methods whose snapshot IDs this awman can use.
    pub readable: Vec<String>,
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

const MAX_KEY_CHARS: usize = 200;

/// Each running release holds a thread and a Git process.
const MAX_RUNNING_RELEASES: usize = 4;

/// What stops all snapshot work of one daemon, and limits its releases.
pub struct SnapshotGate {
    stop: RwLock<CancellationToken>,
    slots: Arc<Semaphore>,
}

impl Default for SnapshotGate {
    fn default() -> Self {
        Self {
            stop: RwLock::default(),
            slots: Arc::new(Semaphore::new(MAX_RUNNING_RELEASES)),
        }
    }
}

impl SnapshotGate {
    /// Accept work again when the worker feature starts.
    pub fn start(&self) {
        *self.stop.write().expect("snapshot release lock") = CancellationToken::new();
    }
    /// End all of it, and any that a request still begins.
    pub fn stop(&self) {
        self.stop.read().expect("snapshot release lock").cancel();
    }
    pub(super) fn is_stopped(&self) -> bool {
        self.token().is_cancelled()
    }
    pub(super) fn token(&self) -> CancellationToken {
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
    let cancel = api.snapshots.gate.token();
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

pub(super) fn parse_epoch(epoch: &serde_json::Number) -> Result<u64, CommandError> {
    session_leases::parse_epoch(epoch)
        .ok_or_else(|| invalid("lease_epoch must be a whole number from 0 to 9007199254740991"))
}

/// An ID that has the right form, of whatever method.
fn read_id(field: &str, id: &str) -> Result<SnapshotId, CommandError> {
    match id.parse::<SnapshotId>() {
        Ok(id) if id.epoch() <= MAX_LEASE_EPOCH && id.number() < MAX_LEASE_EPOCH => Ok(id),
        Ok(_) => Err(unusable(field, SnapshotIdError::Invalid)),
        Err(error) => Err(unusable(field, error)),
    }
}

fn unusable(field: &str, error: SnapshotIdError) -> CommandError {
    match error {
        SnapshotIdError::Invalid => invalid(format!("{field} is not a snapshot ID")),
        SnapshotIdError::UnknownMethod { method } => {
            CommandError::SnapshotMethodUnavailable { method }
        }
    }
}

/// An ID of one of this awman's `methods`.
pub(super) fn parse_id(
    methods: &SnapshotMethods,
    field: &str,
    id: &str,
) -> Result<SnapshotId, CommandError> {
    let id = read_id(field, id)?;
    methods.check(&id).map_err(|error| unusable(field, error))?;
    Ok(id)
}

/// Refuse a number whose ID [`parse_id`] would not take back.
pub(super) fn check_number(number: u64) -> Result<(), CommandError> {
    if number < MAX_LEASE_EPOCH {
        return Ok(());
    }
    Err(invalid(
        "no snapshot of this lease_epoch can be newer than the last one or `stored`",
    ))
}

pub(super) fn parse_id_of(
    methods: &SnapshotMethods,
    key: &SnapshotKey,
    field: &str,
    id: &str,
) -> Result<SnapshotId, CommandError> {
    let id = parse_id(methods, field, id)?;
    if id.key() != key {
        return Err(invalid(format!("{field} is a snapshot of another key")));
    }
    Ok(id)
}

/// Check `snapshots` of a new session, and return its `from`. Whether the method
/// that made that is here is for [`check_from`].
pub fn validate_snapshots(
    snapshots: &SessionSnapshots,
) -> Result<Option<SnapshotId>, CommandError> {
    parse_key(&snapshots.key)?;
    let from = snapshots.from.as_deref();
    from.map(|from| read_id("from", from)).transpose()
}

pub fn check_from(
    methods: &SnapshotMethods,
    snapshots: &SessionSnapshots,
) -> Result<(), CommandError> {
    let from = snapshots.from.as_deref();
    from.map_or(Ok(()), |from| parse_id(methods, "from", from).map(drop))
}

/// A session that starts from a snapshot of its own key has seen its epoch.
pub fn first_epoch(snapshots: &SessionSnapshots) -> Option<u64> {
    let from: SnapshotId = snapshots.from.as_deref()?.parse().ok()?;
    (*from.key() == SnapshotKey::new(&snapshots.key)).then(|| from.epoch())
}

/// The one check that a caller still owns the session's line of work: before
/// a snapshot is taken, and again before it is pushed. On a leased session
/// that is the live lease's epoch, whose fence is returned. On any other one
/// the caller's own number counts, which only goes up.
pub(super) fn check_epoch(
    leases: &SessionLeases,
    store: &SqliteSessionStore,
    session: &str,
    epoch: u64,
) -> Result<Option<LeaseFence>, CommandError> {
    if leases.is_owned(session)? {
        return leases.permit(session, Some(epoch));
    }
    match store.raise_snapshot_epoch(session, epoch)? {
        true => Ok(None),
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
        .map(|id| parse_id_of(api.engines.git_engine.snapshot_methods(), &key, "keep", &id))
        .transpose()?;
    if let Some(id) = &keep {
        if api.store.snapshot_is_unsafe(id)? {
            return Err(CommandError::SnapshotPending { id: id.to_string() });
        }
    }
    let credential = git_auth
        .map(|spec| {
            git_auth_scope(&url).map(|scope| Arc::new(SessionGitCredential { spec, scope }))
        })
        .transpose()?;
    let transport = transport_for_credential(
        &api.engines.ephemeral_secrets,
        &credential_socket_dir(&api.engines),
        credential.as_ref(),
    )?;
    let method = api.engines.git_engine.snapshot_store(url, transport);
    let slot = Arc::clone(&api.snapshots.gate.slots)
        .try_acquire_owned()
        .map_err(|_| CommandError::SnapshotReleaseBusy)?;
    let deadline = std::time::Instant::now() + PUSH_FIRST_ATTEMPT_TIMEOUT;
    let mut guard = TransportGuard::new(cancel);
    guard.attempt_end = Some(deadline);
    // The slot and the credential ticket (in `method`) end with the Git work.
    let store = api.store.clone();
    let removal = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        remove_older(&store, &method, &key, epoch, keep.as_ref(), None, &guard)
    })
    .await
    .map_err(|error| CommandError::Other(error.to_string()))??;
    Ok(SnapshotsReleased {
        removed: removal.removed.len(),
        failed: removal.failed.len(),
    })
}

/// Remove what [`SnapshotId::may_remove`] allows, but not `spare` or anything
/// that is still on its way, and note in the repository's sessions here what is
/// gone, so that none of them names it again. That is noted first: a snapshot
/// that is taken meanwhile must not name one that is about to go.
pub(super) fn remove_older(
    store: &SqliteSessionStore,
    method: &SnapshotStore,
    key: &SnapshotKey,
    epoch: u64,
    keep: Option<&SnapshotId>,
    spare: Option<&SnapshotId>,
    guard: &TransportGuard,
) -> Result<SnapshotRemoval, CommandError> {
    let mut going = |ids: &mut Vec<SnapshotId>| {
        let pending = store.pending_snapshots()?;
        ids.retain(|id| Some(id) != spare && !pending.contains(id));
        store.mark_snapshots_removed(true, &method.git.url, ids)?;
        Ok(())
    };
    let sink = &mut RecordingMessageSink::new();
    let result = method.remove_older(key, epoch, keep, &mut going, sink, guard);
    // After an error, some may be gone.
    if let Ok(removal) = &result {
        store.mark_snapshots_removed(false, &method.git.url, &removal.failed)?;
    }
    let timed_out = guard.remaining_timeout().is_zero();
    result.map_err(|error| remote_failure(error, timed_out))
}

/// `timed_out`: the deadline of the whole call has passed. A remote that began
/// an answer and then stalled is as unreachable as one that never answered.
pub(super) fn remote_failure(error: EngineError, timed_out: bool) -> CommandError {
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
