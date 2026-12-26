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
use crate::data::fs::api_db::failure_codes;
use crate::data::git_transport::GitAuthSpec;
use crate::data::message::RecordingMessageSink;
use crate::data::workspace_snapshot::{
    SnapshotId, SnapshotIdError, SnapshotKey, SnapshotMethodName,
};
use crate::engine::error::EngineError;
use crate::engine::git::push_retry::PUSH_FIRST_ATTEMPT_TIMEOUT;
use crate::engine::git::snapshot::{GitRefs, SnapshotMethod};
use crate::engine::git::transport::TransportGuard;

/// `snapshots` on the `worker` record of `/v1/status`.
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
    pub epoch: u64,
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
    /// The IDs of the snapshots that this request removed.
    pub removed: Vec<String>,
}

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

/// Remove the key's snapshots up to `epoch` that are older than `keep`, or all
/// of them without one. `git_auth` serves this request only.
async fn run(
    api: &WorkerApi,
    request: SnapshotRelease,
    git_auth: Option<Arc<GitAuthSpec>>,
    cancel: CancellationToken,
) -> Result<SnapshotsReleased, CommandError> {
    let url = request.repo_url;
    validate_repo_url(&url, DEFAULT_REPO_URL_SCHEMES, git_auth.is_some())?;
    let invalid = |reason: &str| CommandError::SnapshotInvalid {
        reason: reason.into(),
    };
    if request.key.is_empty() {
        return Err(invalid("key must be non-empty"));
    }
    let key = SnapshotKey::new(&request.key);
    let keep = request
        .keep
        .map(|id| id.parse::<SnapshotId>())
        .transpose()
        .map_err(|error| match error {
            SnapshotIdError::Invalid => invalid("keep is not a snapshot ID"),
            SnapshotIdError::UnknownMethod { method } => {
                CommandError::SnapshotMethodUnavailable { method }
            }
        })?;
    if keep.as_ref().is_some_and(|keep| *keep.key() != key) {
        return Err(invalid("keep is a snapshot of another key"));
    }
    // LEASE FENCE: once sessions have owner leases, refuse here with
    // `lease_lost` when this daemon knows a higher epoch for the key.
    //
    // Every snapshot is on the remote before its ID is given out, so `keep`
    // can't be pending yet. When it can, refuse a pending one here too.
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
    let removed = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        method.remove_older(
            &key,
            request.epoch,
            keep.as_ref(),
            &mut RecordingMessageSink::new(),
            &guard,
        )
    })
    .await
    .map_err(|error| CommandError::Other(error.to_string()))?
    .map_err(|error| remote_failure(error, std::time::Instant::now() >= deadline))?;
    Ok(SnapshotsReleased {
        removed: removed.iter().map(ToString::to_string).collect(),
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
        assert!(!matches!(
            remote_failure(stalled(), false),
            CommandError::SnapshotRemoteFailed { .. }
        ));
    }
}
