//! Workspace snapshots of a session: `POST` and `GET` below
//! `/v1/worker/sessions/{id}/snapshots`.
//!
//! A snapshot is taken while the caller waits, one at a time in each session,
//! and is then `pending`: a commit in a private Git directory on this machine.
//! One background job for each session stores them in that order.
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::worker::WorkerApi;
use super::worker_snapshots::{check_epoch, check_number, parse_epoch, parse_id, parse_id_of};
use super::worker_snapshots::{remote_failure, remove_older, SnapshotGate};
use crate::command::commands::api_server::admission::AdmissionError;
use crate::command::commands::api_server::SetupReadiness;
use crate::command::dispatch::ephemeral_secrets::SessionGitCredential;
use crate::command::error::CommandError;
use crate::command::session_git_transport::{
    credential_socket_dir, git_auth_scope, transport_for_credential,
};
use crate::command::session_leases::SessionLeases;
use crate::data::error::DataError;
use crate::data::fs::api_db::{
    failure_codes, SessionCommandAdmission, SessionRecord, SqliteSessionStore,
};
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::git_transport::GitAuthSpec;
use crate::data::message::RecordingMessageSink;
use crate::data::session_snapshots::{SnapshotFailure, SnapshotKind, SnapshotRow, SnapshotStage};
use crate::data::workspace_snapshot::{SnapshotId, SnapshotKey, WorkspaceSnapshot};
use crate::engine::error::EngineError;
use crate::engine::git::auth_classify::GitFailureClass;
use crate::engine::git::push_retry::{
    backoff, PushRetryDecision, PushRetryPolicy, PUSH_FIRST_ATTEMPT_TIMEOUT,
    PUSH_RETRY_ATTEMPT_TIMEOUT,
};
use crate::engine::git::remote_push::RemotePushGit;
use crate::engine::git::snapshot::SnapshotMethod;
use crate::engine::git::snapshot_methods::SnapshotStore;
use crate::engine::git::transport::{HostGitTransport, TransportGuard};
use crate::engine::git::GitEngine;
use crate::engine::lease::LeaseFence;

/// How often a running store looks whether its session was closed.
const CLOSE_CHECK: Duration = Duration::from_millis(200);

/// The body of the `POST`, without `git_auth`.
#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotTake {
    pub lease_epoch: serde_json::Number,
    #[serde(default = "yes")]
    pub wait: bool,
    #[serde(default)]
    pub stored: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotView {
    pub id: String,
    pub state: SnapshotStage,
    /// Only in the answer to the `POST`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    pub failure: Option<SnapshotFailure>,
}

impl SnapshotView {
    fn new(row: SnapshotRow, changed: Option<bool>) -> Self {
        Self {
            id: row.id.to_string(),
            state: row.stage,
            changed,
            failure: row.failure,
        }
    }
}

/// The snapshot work of one daemon that belongs to sessions.
#[derive(Default)]
pub struct SessionSnapshotWork {
    pub gate: SnapshotGate,
    lanes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Lane>>>>,
    /// Marked whenever the state of any snapshot changed.
    changed: watch::Sender<()>,
}

/// Held while a snapshot of its session is taken.
#[derive(Default)]
struct Lane {
    /// The last background job. The next one waits for it.
    last: Option<JoinHandle<()>>,
    /// The private Git directory of the last snapshot, which makes the next one
    /// cheaper. Not after a failure that an object in it may have caused.
    kept: Option<Arc<RemotePushGit>>,
    /// The `stored` whose older ones are gone.
    cleaned: Arc<Mutex<Option<SnapshotId>>>,
}

impl SessionSnapshotWork {
    fn lane(&self, session: &str) -> Arc<tokio::sync::Mutex<Lane>> {
        let mut lanes = self.lanes.lock().expect("snapshot lanes lock");
        lanes.entry(session.into()).or_default().clone()
    }

    /// The session is closed. A job that still runs ends by itself, and then
    /// `clean_up` runs in the background. A session with neither starts no
    /// task, so nothing of it outlives the close.
    pub fn forget(&self, session: &str, clean_up: Option<impl FnOnce() + Send + 'static>) {
        let lane = self
            .lanes
            .lock()
            .expect("snapshot lanes lock")
            .remove(session);
        if lane.is_none() && clean_up.is_none() {
            return;
        }
        let lane = lane.unwrap_or_default();
        tokio::spawn(async move {
            let mut lane = lane.lock().await;
            lane.kept = None;
            if let Some(clean_up) = clean_up {
                lane.queue(async {
                    let _ = tokio::task::spawn_blocking(clean_up).await;
                });
            }
        });
    }

    /// Let the session's next snapshot copy everything again.
    async fn drop_kept(&self, session: &str) {
        let lanes = || self.lanes.lock().expect("snapshot lanes lock");
        let lane = lanes().get(session).cloned();
        if let Some(lane) = lane {
            lane.lock().await.kept = None;
        }
    }

    /// End all work. What is still `pending` fails with the next start.
    pub fn stop(&self) {
        self.gate.stop();
        self.lanes.lock().expect("snapshot lanes lock").clear();
    }
}

impl Lane {
    /// Run `job` in the background, after all that came before it.
    fn queue(&mut self, job: impl Future<Output = ()> + Send + 'static) {
        let previous = self.last.take();
        self.last = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            job.await;
        }));
    }
}

/// Take a snapshot of the session's workspace as it is now.
pub async fn take(
    api: &WorkerApi,
    session: &str,
    request: SnapshotTake,
    git_auth: Option<Arc<GitAuthSpec>>,
) -> Result<SnapshotView, AdmissionError> {
    if !api.push_enabled() {
        return Err(AdmissionError::FeatureDisabled);
    }
    check_open(&api.store, session)?;
    match api.lifecycle().setup_readiness(session).await {
        SetupReadiness::Ready => {}
        other => return Err(AdmissionError::Setup(other)),
    }
    let taking = Taking::new(api, session, &request, git_auth)?;
    // Finished also if the client goes away, or the next one would overlap it.
    let (id, changed) = tokio::spawn(taking.run())
        .await
        .map_err(|error| CommandError::Other(format!("snapshot task failed: {error}")))
        .and_then(|taken| taken)
        .or_else(|error| {
            check_open(&api.store, session)?;
            match api.snapshots.gate.is_stopped() {
                true => Err(AdmissionError::FeatureDisabled),
                false => Err(AdmissionError::CommandAdmission(error)),
            }
        })?;
    let until = (!request.wait).then(Instant::now);
    let row = state_of(api, session, &id, until).await?;
    Ok(SnapshotView::new(row, Some(changed)))
}

/// The state of a snapshot that the session knows, once it is final or after
/// `wait`.
pub async fn get(
    api: &WorkerApi,
    session: &str,
    id: &str,
    wait: Duration,
) -> Result<SnapshotView, AdmissionError> {
    let record = api.store.get_session(session).map_err(storage)?;
    let record = record.ok_or(AdmissionError::Session(SessionCommandAdmission::NotFound))?;
    if record.snapshots.is_none() {
        return Err(refused(CommandError::SnapshotsNotEnabled));
    }
    let methods = api.engines.git_engine.snapshot_methods();
    let id = parse_id(methods, "the ID", id).map_err(refused)?;
    let row = state_of(api, session, &id, Some(Instant::now() + wait)).await?;
    if row.removed {
        return Err(refused(CommandError::SnapshotNotFound {
            id: id.to_string(),
        }));
    }
    Ok(SnapshotView::new(row, None))
}

fn refused(error: CommandError) -> AdmissionError {
    AdmissionError::CommandAdmission(error)
}

fn storage(source: DataError) -> AdmissionError {
    let what = "Failed to read the session's snapshots";
    AdmissionError::Storage { what, source }
}

fn check_open(store: &SqliteSessionStore, session: &str) -> Result<(), AdmissionError> {
    match store.command_admission(session).map_err(storage)? {
        // A snapshot is also taken beside a running container.
        SessionCommandAdmission::Accepted | SessionCommandAdmission::CleanupPending => Ok(()),
        other => Err(AdmissionError::Session(other)),
    }
}

/// The snapshot's row once its state is final, or as it is at `until`.
async fn state_of(
    api: &WorkerApi,
    session: &str,
    id: &SnapshotId,
    until: Option<Instant>,
) -> Result<SnapshotRow, AdmissionError> {
    let mut changes = api.snapshots.changed.subscribe();
    let stop = api.snapshots.gate.token();
    loop {
        let row = api.store.snapshot(session, id).map_err(storage)?;
        let row =
            row.ok_or_else(|| refused(CommandError::SnapshotNotFound { id: id.to_string() }))?;
        if row.stage != SnapshotStage::Pending || until.is_some_and(|end| Instant::now() >= end) {
            return Ok(row);
        }
        let end = until.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            _ = changes.changed() => {}
            _ = tokio::time::sleep_until(end.into()) => {}
            _ = stop.cancelled() => return Err(AdmissionError::FeatureDisabled),
        }
    }
}

/// The store of a session's snapshots, for one owner of its key.
struct Remote {
    store: Arc<SqliteSessionStore>,
    leases: Arc<SessionLeases>,
    session: String,
    key: SnapshotKey,
    epoch: u64,
    method: SnapshotStore,
    stop: CancellationToken,
    /// Whether to give up when the session is closed.
    until_closed: bool,
}

struct Taking {
    to: Remote,
    work: Arc<SessionSnapshotWork>,
    clone: PathBuf,
    /// The newest snapshot that the caller has kept.
    stored: Option<SnapshotId>,
    /// The method that stores the new one, as its ID names it.
    made_by: String,
}

impl Taking {
    fn new(
        api: &WorkerApi,
        session: &str,
        request: &SnapshotTake,
        git_auth: Option<Arc<GitAuthSpec>>,
    ) -> Result<Self, AdmissionError> {
        let record = api.store.get_session(session).map_err(storage)?;
        let record = record.ok_or(AdmissionError::Session(SessionCommandAdmission::NotFound))?;
        let prepare = || -> Result<Self, CommandError> {
            let snapshots = record.snapshots.ok_or(CommandError::SnapshotsNotEnabled)?;
            let key = SnapshotKey::new(&snapshots.key);
            let epoch = parse_epoch(&request.lease_epoch)?;
            let methods = api.engines.git_engine.snapshot_methods();
            let stored = request.stored.as_deref();
            let stored = stored
                .map(|id| parse_id_of(methods, &key, "stored", id))
                .transpose()?;
            let url = record.repo_url.unwrap_or_default();
            let secrets = &api.engines.ephemeral_secrets;
            let credential = match git_auth {
                Some(spec) => Some(Arc::new(SessionGitCredential {
                    spec,
                    scope: git_auth_scope(&url)?,
                })),
                None if record.git_auth_kind.is_some() => Some(
                    secrets
                        .session_git_auth(session)
                        .ok_or(CommandError::CredentialsLost)?,
                ),
                None => None,
            };
            let sockets = credential_socket_dir(&api.engines);
            let transport = transport_for_credential(secrets, &sockets, credential.as_ref())?;
            Ok(Self {
                to: Remote {
                    store: api.store.clone(),
                    leases: api.leases.clone(),
                    session: session.into(),
                    key,
                    epoch,
                    method: api.engines.git_engine.snapshot_store(url, transport),
                    stop: api.snapshots.gate.token(),
                    until_closed: true,
                },
                work: api.snapshots.clone(),
                clone: record.cloned_path.unwrap_or(record.workdir).into(),
                stored,
                made_by: methods.for_new(api.snapshot_method()).into(),
            })
        };
        prepare().map_err(refused)
    }

    /// The ID, and whether it is a new one.
    async fn run(self) -> Result<(SnapshotId, bool), CommandError> {
        let lane = self.work.lane(&self.to.session);
        let mut lane = lane.lock().await;
        self.to.check_epoch()?;
        if let Some(id) = &self.stored {
            if self.to.store.snapshot_is_unsafe(id)? {
                return Err(CommandError::SnapshotPending { id: id.to_string() });
            }
        }
        let (key, epoch, stored) = (&self.to.key, self.to.epoch, self.stored.as_ref());
        let number = (self.to.store).next_snapshot_number(&self.to.session, key, epoch, stored)?;
        check_number(number)?;
        let last = || self.to.store.last_snapshot(&self.to.session);
        let (git, taken, last) = loop {
            let base = last()?;
            let failure = base.as_ref().and_then(|row| row.failure.as_ref());
            if failure.is_some_and(may_be_a_bad_object) {
                // Its job may not have dropped it yet.
                lane.kept = None;
            }
            let base = base.filter(SnapshotRow::can_be_named_again);
            let (git, taken) = self.read(&mut lane.kept, number, base.as_ref()).await?;
            // The last one may have failed or been released meanwhile.
            if taken.is_some() || last()?.is_some_and(|row| row.can_be_named_again()) {
                break (git, taken, base);
            }
        };
        let (id, taken) = match (taken, last) {
            (Some(new), _) => {
                let kind = SnapshotKind::Taken;
                self.to
                    .store
                    .insert_snapshot(&self.to.session, kind, &new)?;
                (new.id.clone(), Some((git, new.id)))
            }
            (None, Some(last)) => (last.id, None),
            (None, None) => return Err(CommandError::Other("nothing to compare with".into())),
        };
        let changed = taken.is_some();
        let clean = self
            .stored
            .clone()
            .filter(|id| lane.cleaned.lock().expect("lane lock").as_ref() != Some(id));
        if changed || clean.is_some() {
            let cleaned = lane.cleaned.clone();
            lane.queue(self.finish(taken, clean, id.clone(), cleaned));
        }
        Ok((id, changed))
    }

    /// The new snapshot, if anything changed since `last`, and the private
    /// directory that holds it, which is then also the `kept` one.
    async fn read(
        &self,
        kept: &mut Option<Arc<RemotePushGit>>,
        number: u64,
        last: Option<&SnapshotRow>,
    ) -> Result<(Arc<RemotePushGit>, Option<WorkspaceSnapshot>), CommandError> {
        let (key, epoch) = (self.to.key.clone(), self.to.epoch);
        let placed = self.to.store.placed_files(&self.to.session)?;
        let base = last.map(|row| WorkspaceSnapshot {
            id: row.id.clone(),
            tree: row.tree.clone(),
            head: row.head.clone(),
        });
        let (clone, git_refs) = (self.clone.clone(), self.to.method.git.clone());
        let made_by = self.made_by.clone();
        let guard = TransportGuard::new(self.to.stop.clone());
        let before = kept.take();
        let read = tokio::task::spawn_blocking(move || {
            let placed = still_placed(&clone, &placed);
            let read = || -> Result<_, EngineError> {
                let mut git = git_refs.engine.isolate_snapshot(
                    &clone,
                    &git_refs.url,
                    git_refs.transport.clone(),
                    guard.clone(),
                    before.as_deref(),
                )?;
                let taken =
                    git.take_snapshot(&key, epoch, number, base.as_ref(), &placed, &guard)?;
                let taken = taken.map(|taken| WorkspaceSnapshot {
                    id: taken.id.of_method(&made_by),
                    ..taken
                });
                Ok((Arc::new(git), taken))
            };
            let read = read();
            let keep = match &read {
                Ok((git, _)) => Some(git.clone()),
                Err(error) if is_refusal(error) => before,
                Err(_) => None,
            };
            (keep, read)
        });
        let (keep, read) = read
            .await
            .map_err(|error| CommandError::Other(error.to_string()))?;
        *kept = keep;
        Ok(read?)
    }

    /// The background part: store the snapshot, and then remove those that the
    /// caller no longer needs. `answered` is what the caller was given, which
    /// stays, even if the caller has kept one of a later owner.
    async fn finish(
        self,
        taken: Option<(Arc<RemotePushGit>, SnapshotId)>,
        clean: Option<SnapshotId>,
        answered: SnapshotId,
        cleaned: Arc<Mutex<Option<SnapshotId>>>,
    ) {
        if let Some((git, id)) = taken {
            let policy = PushRetryPolicy::for_command(None);
            let result = self.to.store_retrying(git, &id, policy).await;
            if self.to.stop.is_cancelled() {
                // It stays `pending` until the next start says that it failed.
                return;
            }
            if let Err(error) = &result {
                tracing::warn!(session_id = %self.to.session, code = error.code, message = %error.message, "A workspace snapshot was not stored");
            }
            let failed = result.is_err();
            let bad_object = result.as_ref().is_err_and(may_be_a_bad_object);
            if let Err(error) = self.to.store.finish_snapshot(&self.to.session, &id, result) {
                tracing::error!(session_id = %self.to.session, %error, "Failed to record a snapshot's state");
            }
            // Only now: this waits for a snapshot that is being taken, which
            // must learn that the last one failed.
            if bad_object {
                self.work.drop_kept(&self.to.session).await;
            }
            self.work.changed.send_replace(());
            if failed {
                return;
            }
        }
        let Some(keep) = clean else { return };
        let deadline = Instant::now() + PUSH_FIRST_ATTEMPT_TIMEOUT;
        let mut guard = TransportGuard::new(self.to.stop.clone());
        guard.attempt_end = Some(deadline);
        let removal = tokio::task::spawn_blocking({
            let keep = keep.clone();
            move || {
                let (key, epoch) = (&self.to.key, self.to.epoch);
                remove_older(
                    &self.to.store,
                    &self.to.method,
                    key,
                    epoch,
                    Some(&keep),
                    Some(&answered),
                    &guard,
                )
            }
        })
        .await;
        match removal {
            Ok(Ok(removal)) if removal.failed.is_empty() => {
                *cleaned.lock().expect("lane lock") = Some(keep);
            }
            // The next clean-up finds them again.
            Ok(Ok(removal)) => {
                tracing::info!(
                    failed = removal.failed.len(),
                    "Some snapshots were not removed"
                )
            }
            Ok(Err(error)) => tracing::info!(%error, "Older snapshots were not removed"),
            Err(error) => tracing::error!(%error, "Snapshot clean-up panicked"),
        }
    }
}

/// Wait until the lease that a store runs under ends. For ever without one.
async fn ended(lease: &Option<LeaseFence>) {
    match lease {
        Some(lease) => lease.fenced().cancelled().await,
        None => std::future::pending().await,
    }
}

impl Remote {
    /// Store it with the retries that `policy` allows.
    async fn store_retrying(
        &self,
        git: Arc<RemotePushGit>,
        id: &SnapshotId,
        policy: PushRetryPolicy,
    ) -> Result<(), SnapshotFailure> {
        let closed = || SnapshotFailure {
            code: "session_closed".into(),
            message: "the session was closed before the snapshot was stored".into(),
        };
        let (mut attempt, mut first_failure) = (1, None);
        loop {
            if !self.is_open() {
                return Err(closed());
            }
            let lease = self.check_epoch().map_err(failure)?;
            let cancel = self.stop.child_token();
            let end = Instant::now() + policy.attempt_timeout(attempt);
            let mut guard = TransportGuard::new(cancel.clone());
            guard.attempt_end = Some(end);
            guard.deadline = policy.bounded_deadline();
            let mut push = tokio::task::spawn_blocking({
                let (method, git, id) = (self.method.clone(), git.clone(), id.clone());
                move || method.store(&git, &id, &mut RecordingMessageSink::new(), &guard)
            });
            let pushed = tokio::select! {
                pushed = &mut push => pushed,
                _ = self.closed() => {
                    cancel.cancel();
                    let _ = push.await;
                    return Err(closed());
                }
                _ = ended(&lease) => {
                    cancel.cancel();
                    let _ = push.await;
                    return Err(failure(CommandError::LeaseLost));
                }
            };
            let error = match pushed {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => error,
                Err(error) => EngineError::Git(format!("push task failed: {error}")),
            };
            let timed_out = Instant::now() >= end;
            let class = match GitFailureClass::of(&error) {
                GitFailureClass::Other if timed_out => GitFailureClass::Transport,
                class => class,
            };
            let now = Utc::now();
            let first = *first_failure.get_or_insert(now);
            let PushRetryDecision::Retry {
                after,
                attempt: next,
            } = policy.decide(attempt, class, now, first)
            else {
                return Err(failure(remote_failure(error, timed_out)));
            };
            attempt = next;
            tokio::select! {
                go_on = backoff(after, &self.stop) => if !go_on { return Err(closed()) },
                _ = self.closed() => return Err(closed()),
                _ = ended(&lease) => return Err(failure(CommandError::LeaseLost)),
            }
        }
    }

    fn check_epoch(&self) -> Result<Option<LeaseFence>, CommandError> {
        check_epoch(&self.leases, &self.store, &self.session, self.epoch)
    }

    fn is_open(&self) -> bool {
        // An unreadable store says nothing about the session.
        !self.until_closed
            || !matches!(
                self.store.command_admission(&self.session),
                Ok(SessionCommandAdmission::Closing
                    | SessionCommandAdmission::Closed
                    | SessionCommandAdmission::NotFound)
            )
    }

    /// Wait until the session is closed or closing.
    async fn closed(&self) {
        let mut check = tokio::time::interval(CLOSE_CHECK);
        loop {
            check.tick().await;
            if !self.is_open() {
                return;
            }
        }
    }
}

/// Notes awman's own pushes from a session with snapshots, so that a session
/// that starts from an older one knows whose work is in the branch.
pub(crate) struct PushNote {
    to: Remote,
    work: Arc<SessionSnapshotWork>,
}

impl SessionSnapshotWork {
    /// `None` for a session without snapshots.
    pub(crate) fn push_note(
        self: &Arc<Self>,
        store: &Arc<SqliteSessionStore>,
        leases: &Arc<SessionLeases>,
        session: &SessionRecord,
        engine: &GitEngine,
        transport: &HostGitTransport,
        cancel: &CancellationToken,
    ) -> Option<PushNote> {
        let key = SnapshotKey::new(&session.snapshots.as_ref()?.key);
        Some(PushNote {
            to: Remote {
                store: store.clone(),
                leases: leases.clone(),
                session: session.id.clone(),
                key,
                epoch: 0,
                method: engine.snapshot_store(session.repo_url.clone()?, transport.clone()),
                stop: cancel.clone(),
                until_closed: false,
            },
            work: self.clone(),
        })
    }
}

impl PushNote {
    /// The session's next number, for `commit`. `None` if no snapshot can be
    /// older than the push, or after a failure, which must not stop a push.
    pub(crate) async fn reserve(mut self, commit: &str) -> Option<(Self, SnapshotId)> {
        let Remote {
            store,
            session,
            key,
            epoch,
            ..
        } = &mut self.to;
        let lane = self.work.lane(session);
        // Not between the number and the record of a snapshot, whose epoch
        // may be a new one.
        let _lane = lane.lock().await;
        let mut reserve = || -> Result<Option<SnapshotId>, CommandError> {
            let Some(seen) = store.snapshot_epoch(session)? else {
                return Ok(None);
            };
            *epoch = seen;
            let number = store.next_snapshot_number(session, key, *epoch, None)?;
            let id = SnapshotId::new(key.clone(), *epoch, number, commit)
                .map_err(|error| CommandError::Other(error.to_string()))?;
            let (tree, head) = (String::new(), String::new());
            let id = WorkspaceSnapshot { id, tree, head };
            store.insert_snapshot(session, SnapshotKind::Seen, &id)?;
            Ok(Some(id.id))
        };
        match reserve() {
            Ok(id) => id.map(|id| (self, id)),
            Err(error) => {
                tracing::error!(session_id = %session, %error, "awman's push is not noted");
                None
            }
        }
    }

    /// After the push: `sent` if it carried the ref. If not, the command waits
    /// for one short attempt within its `deadline`. Then remove earlier ones in
    /// the background.
    pub(crate) async fn finish(
        self,
        git: Arc<RemotePushGit>,
        id: SnapshotId,
        sent: bool,
        deadline: Option<DateTime<Utc>>,
    ) {
        let session = self.to.session.clone();
        if !sent {
            let once = PushRetryPolicy {
                max_attempts: 1,
                first_attempt_timeout: PUSH_RETRY_ATTEMPT_TIMEOUT,
                ..PushRetryPolicy::for_command(deadline)
            };
            if let Err(error) = self.to.store_retrying(git.clone(), &id, once).await {
                tracing::warn!(session_id = %session, code = error.code, message = %error.message, "awman's push is not noted");
                return;
            }
        }
        let work = self.work.clone();
        let mut guard = TransportGuard::new(work.gate.token());
        let removal = async move {
            guard.attempt_end = Some(Instant::now() + PUSH_FIRST_ATTEMPT_TIMEOUT);
            let removal = tokio::task::spawn_blocking(move || {
                let method = &self.to.method.git;
                method.remove_earlier_pushes(&git, &id, &guard)
            });
            // The next push finds them again.
            match removal.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::info!(%error, "Earlier notes were not removed"),
                Err(error) => tracing::error!(%error, "The removal of earlier notes panicked"),
            }
        };
        // The command doesn't wait for a snapshot that is being taken.
        tokio::spawn(async move { work.lane(&session).lock().await.queue(removal) });
    }
}

/// What the caller hears of a failed store: one of the codes of a push, or
/// `lease_lost`.
fn failure(error: CommandError) -> SnapshotFailure {
    let code = match &error {
        CommandError::SnapshotRemoteFailed { .. }
        | CommandError::GitAuthFailed { .. }
        | CommandError::LeaseLost
        | CommandError::SnapshotLeaseLost { .. } => error.code(),
        _ => failure_codes::PUSH_FAILED,
    };
    SnapshotFailure {
        code: code.into(),
        message: error.to_string(),
    }
}

/// Whether the store may have failed because of an object in the private
/// directory. Not if the remote never answered.
fn may_be_a_bad_object(failure: &SnapshotFailure) -> bool {
    failure.code != failure_codes::PUSH_UNREACHABLE
}

/// Whether the workspace can't be taken as it is, which says nothing about the
/// objects of the snapshot before.
fn is_refusal(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::SnapshotIncomplete { .. }
            | EngineError::SnapshotWorkspaceChanged { .. }
            | EngineError::SnapshotEmptyRepository
    )
}

/// The files of `placed`, each with the hash of what awman wrote, that are
/// still awman's. One that the agent changed is the agent's work.
fn still_placed(clone: &Path, placed: &BTreeMap<String, String>) -> Vec<String> {
    let Ok(root) = WorkTree::open(clone) else {
        return Vec::new();
    };
    let same = |(path, hash): &(&String, &String)| hash_of(&root, path).as_ref() == Some(*hash);
    let placed = placed.iter().filter(same);
    placed.map(|(path, _)| path.clone()).collect()
}

/// The hash of a file that awman may have placed, which is never large.
pub(crate) fn hash_of(root: &WorkTree, path: &str) -> Option<String> {
    const MAX_BYTES: u64 = 16 << 20;
    let Ok(WorkTreeEntry::File { file, .. }) = root.entry(Path::new(path)) else {
        return None;
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_BYTES).then(|| sha256_hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_remote_that_never_answered_says_nothing_about_the_objects() {
        for (code, suspect) in [
            (failure_codes::PUSH_UNREACHABLE, false),
            (failure_codes::PUSH_FAILED, true),
        ] {
            let error = CommandError::SnapshotRemoteFailed {
                code,
                message: String::new(),
            };
            assert_eq!(may_be_a_bad_object(&failure(error)), suspect, "{code}");
        }
    }
}
