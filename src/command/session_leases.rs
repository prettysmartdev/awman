//! The leases that external owners hold on worker sessions: who may touch a
//! session, and what happens when an owner is gone.
//!
//! | Request | Session without an owner | Session with one |
//! |---|---|---|
//! | claim, epoch lower than one seen | `lease_lost` | `lease_lost` |
//! | claim, the same owner and epoch | | renews; `lease_lost` once it has ended |
//! | claim, the same epoch, another owner | | `lease_lost` |
//! | claim, a higher epoch | gets the lease | takes the session over |
//! | command, snapshot or close without an epoch | as without leases | `lease_required` |
//! | ... with the epoch of the live lease | `lease_lost` | goes on |
//! | ... with any other epoch | `lease_lost` | `lease_lost` |
//!
//! An expired lease still counts as an owner, so nobody but a new owner, with
//! a higher epoch, can use the session. A released one doesn't.
//!
//! **Every way that a lease ends is one path**, [`SessionLeases::end`]: its
//! row and the end of its commands are written in one transaction, which also
//! records their containers as not confirmed gone. So no command of a next
//! owner can start before they are, whenever awman stops in between. Only
//! then the containers are killed.
//!
//! **A renewal is written before it counts.** If the write fails, the lease
//! ends when it would have. The other order could keep an owner in this
//! process that a restart has already given up.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::command::{
    commands::api_server::{
        admission::AdmissionError, cancel::TokenRegistry, owned_runtime::CommandContainers,
        queue_worker::finalize_unowned_command, ApiSessionLifecycle, CommandCanceller,
    },
    dispatch::Engines,
    error::CommandError,
};
use crate::data::{
    api_lifecycle_store::CommandLifecycleStore,
    command_cleanups::CommandCleanupStore,
    command_status::{CancelReason, CancelRequest},
    error::DataError,
    fs::{
        api_db::{SessionCommandAdmission, SqliteSessionStore},
        api_paths::ApiPaths,
    },
    ids::CommandId,
    worker::{
        lease_store::LeaseStore,
        owner_leases::{EndedWork, LeaseRefusal, OwnerLease, OwnerLeaseState},
    },
};
use crate::engine::{
    agent_runtime::StopRequest,
    lease::{FenceReason, LeaseClaim, LeaseDecision, LeaseFence},
};

const SHORTEST_TTL: Duration = Duration::from_secs(2);
const LONGEST_TTL: Duration = Duration::from_secs(600);
const MAX_OWNER_CHARS: usize = 200;
/// The highest epoch, which JSON numbers can hold exactly.
pub const MAX_LEASE_EPOCH: u64 = (1 << 53) - 1;

/// What the first stop of the containers of an ended lease may take. The
/// cleanup of the command goes on after it.
const KILL_BUDGET: Duration = Duration::from_secs(2);
/// Until the end of a lease could be written, the write is repeated.
const WRITE_AGAIN_AFTER: Duration = Duration::from_millis(200);

/// `lease` in a request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LeaseRequest {
    pub owner: String,
    /// Numbers of any size, so that one out of range gets its own answer.
    pub epoch: serde_json::Number,
    pub ttl_ms: serde_json::Number,
}

/// A valid epoch, or `None`.
pub fn parse_epoch(epoch: &serde_json::Number) -> Option<u64> {
    epoch.as_u64().filter(|epoch| *epoch <= MAX_LEASE_EPOCH)
}

/// [`parse_epoch`] for `field` of a request.
pub fn epoch_field(field: &str, epoch: &serde_json::Number) -> Result<u64, CommandError> {
    parse_epoch(epoch).ok_or_else(|| {
        CommandError::InvalidRequest(format!(
            "{field} must be a whole number from 0 to {MAX_LEASE_EPOCH}"
        ))
    })
}

/// `lease` as an answer shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseView {
    pub owner: String,
    pub epoch: u64,
    #[serde(with = "crate::data::wire::timestamp")]
    pub expires_at: DateTime<Utc>,
    /// Only of a lease that is not held any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

impl From<&OwnerLease> for LeaseView {
    fn from(lease: &OwnerLease) -> Self {
        let state = match lease.state {
            OwnerLeaseState::Held if lease.expires_at <= Utc::now() => OwnerLeaseState::Expired,
            state => state,
        };
        Self {
            owner: lease.owner.clone(),
            epoch: lease.epoch,
            expires_at: lease.expires_at,
            state: (state != OwnerLeaseState::Held).then(|| state.as_str().into()),
        }
    }
}

/// The answer to a claim or a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeaseAnswer {
    #[serde(flatten)]
    pub lease: LeaseView,
    /// The commands that this request ended.
    pub stopping: Vec<String>,
}

/// A valid lease whose time runs already, on both clocks.
#[derive(Debug, Clone)]
pub struct LeaseTerms {
    claim: LeaseClaim,
    ttl: Duration,
    since: Instant,
    expires_at: DateTime<Utc>,
}

impl LeaseTerms {
    pub fn epoch(&self) -> u64 {
        self.claim.epoch
    }

    /// What is left of it. Measured from before it was written.
    fn left(&self) -> Duration {
        self.ttl.saturating_sub(self.since.elapsed())
    }

    fn row(&self, session: &str) -> OwnerLease {
        OwnerLease {
            session_id: session.into(),
            owner: self.claim.owner.clone(),
            epoch: self.claim.epoch,
            ttl_ms: self.ttl.as_millis() as u64,
            expires_at: self.expires_at,
            state: OwnerLeaseState::Held,
        }
    }

    pub fn view(&self) -> LeaseView {
        LeaseView {
            owner: self.claim.owner.clone(),
            epoch: self.claim.epoch,
            expires_at: self.expires_at,
            state: None,
        }
    }
}

/// What [`SessionLeases`] works with: the parts of the daemon.
pub struct LeaseParts {
    pub store: Arc<SqliteSessionStore>,
    pub lifecycle_store: CommandLifecycleStore,
    pub lifecycle: ApiSessionLifecycle,
    pub canceller: CommandCanceller,
    pub setups: Arc<TokenRegistry>,
    pub engines: Engines,
    pub paths: ApiPaths,
}

/// The one owner of every rule about owner leases.
pub struct SessionLeases {
    me: Weak<Self>,
    parts: LeaseParts,
    rows: LeaseStore,
    shortest_ttl: Duration,
    /// The last lease that each session got in this process. Held while a
    /// claim is decided and written, so of two equal ones the first wins.
    fences: Mutex<HashMap<String, LeaseFence>>,
}

impl SessionLeases {
    pub fn new(parts: LeaseParts) -> Result<Arc<Self>, DataError> {
        Self::with_shortest_ttl(parts, SHORTEST_TTL)
    }

    /// For a test that can't wait for real ones.
    pub fn with_shortest_ttl(
        parts: LeaseParts,
        shortest_ttl: Duration,
    ) -> Result<Arc<Self>, DataError> {
        let rows = LeaseStore::open(parts.store.clone())?;
        Ok(Arc::new_cyclic(|me| Self {
            me: me.clone(),
            parts,
            rows,
            shortest_ttl,
            fences: Default::default(),
        }))
    }

    /// Continue the leases of the daemon before this one, before any request
    /// is answered. Their commands were ended by the restart recovery.
    pub fn restore(&self) -> Result<(), DataError> {
        for lease in self.rows.owner_leases()?.into_values() {
            if lease.state != OwnerLeaseState::Held {
                continue;
            }
            let left = (lease.expires_at - Utc::now())
                .to_std()
                .unwrap_or_default()
                .min(Duration::from_millis(lease.ttl_ms));
            let claim = LeaseClaim::new(lease.owner, lease.epoch);
            let fence = LeaseFence::new(claim, left, lease.expires_at);
            let ended = fence.fence_reason().is_some();
            self.lock().insert(lease.session_id.clone(), fence.clone());
            if ended {
                let (state, reason) = (OwnerLeaseState::Expired, CancelReason::LeaseExpired);
                self.end(&lease.session_id, &fence, state, reason)?;
                self.forget(&lease.session_id, fence.epoch());
            } else {
                self.watch(lease.session_id, fence);
            }
        }
        Ok(())
    }

    /// Check a request's lease and start its time.
    pub fn check(&self, request: &LeaseRequest) -> Result<LeaseTerms, CommandError> {
        let invalid = |reason: String| Err(CommandError::InvalidRequest(reason));
        if !(1..=MAX_OWNER_CHARS).contains(&request.owner.chars().count()) {
            return invalid(format!(
                "lease.owner must have 1 to {MAX_OWNER_CHARS} characters"
            ));
        }
        // It is shown in logs and in terminals.
        if request.owner.chars().any(char::is_control) {
            return invalid("lease.owner must not have control characters".into());
        }
        let epoch = epoch_field("lease.epoch", &request.epoch)?;
        let ttl = request.ttl_ms.as_u64().map(Duration::from_millis);
        let Some(ttl) = ttl.filter(|ttl| (self.shortest_ttl..=LONGEST_TTL).contains(ttl)) else {
            return invalid(format!(
                "lease.ttl_ms must be a whole number from {} to {}",
                SHORTEST_TTL.as_millis(),
                LONGEST_TTL.as_millis()
            ));
        };
        Ok(LeaseTerms {
            claim: LeaseClaim::new(request.owner.clone(), epoch),
            ttl,
            since: Instant::now(),
            expires_at: Utc::now() + ttl,
        })
    }

    /// `PUT` of a lease: get it, renew it or take the session over.
    pub fn claim(
        &self,
        session: &str,
        request: &LeaseRequest,
    ) -> Result<LeaseAnswer, AdmissionError> {
        let terms = self.check(request).map_err(refused)?;
        let stopping = self.apply(session, &terms)?;
        Ok(LeaseAnswer {
            lease: terms.view(),
            stopping: names(&stopping),
        })
    }

    /// Give a session that is being created its first lease.
    pub(crate) fn grant(&self, session: &str, terms: &LeaseTerms) -> Result<(), AdmissionError> {
        self.apply(session, terms).map(drop)
    }

    fn apply(&self, session: &str, terms: &LeaseTerms) -> Result<Vec<CommandId>, AdmissionError> {
        let mut fences = self.lock();
        let open = self
            .parts
            .store
            .command_admission(session)
            .map_err(failed)?;
        let current = self.rows.owner_lease(session).map_err(failed)?;
        let claim = current
            .as_ref()
            .map(|lease| LeaseClaim::new(lease.owner.clone(), lease.epoch));
        let lost = || refused(CommandError::LeaseLost);
        let decision = terms.claim.against(claim.as_ref());
        match open {
            SessionCommandAdmission::Accepted | SessionCommandAdmission::CleanupPending => {}
            // It still belongs to its owner until its last command is gone.
            SessionCommandAdmission::Closing if decision == LeaseDecision::Renew => {}
            other => return Err(AdmissionError::Session(other)),
        }
        let seen = self.parts.store.snapshot_epoch(session).map_err(failed)?;
        if decision == LeaseDecision::Lost || seen.is_some_and(|seen| seen > terms.claim.epoch) {
            return Err(lost());
        }
        if decision == LeaseDecision::Renew {
            let fence = fences.get(session).cloned().ok_or_else(lost)?;
            let ttl_ms = terms.ttl.as_millis() as u64;
            let written = fence.may_report()
                && self
                    .rows
                    .renew_owner_lease(session, terms.claim.epoch, ttl_ms, terms.expires_at)
                    .map_err(failed)?;
            if !written || fence.renew(terms.left(), terms.expires_at).is_err() {
                return Err(lost());
            }
            return Ok(Vec::new());
        }
        // What a session without an owner did until now ends too: it is not
        // the new owner's, and would go on in the owner's workspace.
        let work = self
            .rows
            .replace_owner_lease(&terms.row(session), CancelReason::LeaseLost)
            .map_err(failed)?;
        let fence = LeaseFence::new(terms.claim.clone(), terms.left(), terms.expires_at);
        if let Some(old) = fences.insert(session.into(), fence.clone()) {
            old.fence(FenceReason::Lost);
        }
        drop(fences);
        self.watch(session.into(), fence);
        // The setup of a session that had no owner is what the new one wants.
        if current.is_some_and(|lease| lease.state == OwnerLeaseState::Held) {
            self.parts.setups.cancel(session);
        }
        let stopping = work.stopping();
        self.stop(session, work);
        Ok(stopping)
    }

    /// `DELETE` of a lease. Repeating it changes nothing.
    pub fn release(&self, session: &str, epoch: u64) -> Result<LeaseAnswer, AdmissionError> {
        let fences = self.lock();
        let open = self
            .parts
            .store
            .command_admission(session)
            .map_err(failed)?;
        if open == SessionCommandAdmission::NotFound {
            return Err(AdmissionError::Session(open));
        }
        let row = self.rows.owner_lease(session).map_err(failed)?;
        let fence = fences.get(session).cloned();
        drop(fences);
        let lost = || refused(CommandError::LeaseLost);
        let mut lease = row.filter(|lease| lease.epoch == epoch).ok_or_else(lost)?;
        let mut stopping = Vec::new();
        if lease.state != OwnerLeaseState::Released {
            let fence = fence
                .filter(|fence| fence.epoch() == epoch && fence.may_report())
                .ok_or_else(lost)?;
            lease.state = OwnerLeaseState::Released;
            stopping = self
                .end(session, &fence, lease.state, CancelReason::LeaseReleased)
                .map_err(failed)?
                .ok_or_else(lost)?;
        }
        Ok(LeaseAnswer {
            lease: LeaseView::from(&lease),
            stopping: names(&stopping),
        })
    }

    /// Whether a request that names `epoch`, or none, may touch the session
    /// now. Returns its live lease, if it has one.
    pub fn permit(
        &self,
        session: &str,
        epoch: Option<u64>,
    ) -> Result<Option<LeaseFence>, CommandError> {
        let fence = self.lock().get(session).cloned();
        let row = self.rows.owner_lease(session)?;
        OwnerLease::admits(row.as_ref(), epoch)?;
        let Some(epoch) = epoch else { return Ok(None) };
        // The row can be behind: it is written after the lease expired.
        match fence.filter(|fence| fence.epoch() == epoch && fence.may_report()) {
            Some(fence) => Ok(Some(fence)),
            None => Err(CommandError::LeaseLost),
        }
    }

    /// Why the lease of `epoch` does not admit anything any more.
    pub(crate) fn why_ended(&self, session: &str, epoch: u64) -> CancelReason {
        let fence = self.lock().get(session).cloned();
        let fenced = fence.filter(|fence| fence.epoch() == epoch);
        if let Some(reason) = fenced.and_then(|fence| fence.fence_reason()) {
            return cancelled_by_lease(reason).reason;
        }
        let row = self.rows.owner_lease(session).ok().flatten();
        match row.filter(|lease| lease.epoch == epoch).map(|l| l.state) {
            Some(OwnerLeaseState::Expired) => CancelReason::LeaseExpired,
            Some(OwnerLeaseState::Released) => CancelReason::LeaseReleased,
            Some(OwnerLeaseState::Held) | None => CancelReason::LeaseLost,
        }
    }

    /// The same for a request that may have come over the network, from where
    /// no epoch counts.
    pub fn permit_from(
        &self,
        local_owner: bool,
        session: &str,
        epoch: Option<u64>,
    ) -> Result<Option<LeaseFence>, CommandError> {
        if epoch.is_some() && !local_owner {
            return Err(CommandError::LeaseOwnerOnly);
        }
        self.permit(session, epoch)
    }

    /// The last lease of a session.
    pub fn view(&self, session: &str) -> Result<Option<LeaseView>, DataError> {
        Ok(self
            .rows
            .owner_lease(session)?
            .as_ref()
            .map(LeaseView::from))
    }

    /// The last lease of each session that had one.
    pub fn views(&self) -> Result<HashMap<String, LeaseView>, DataError> {
        let leases = self.rows.owner_leases()?.into_iter();
        Ok(leases
            .map(|(session, lease)| (session, LeaseView::from(&lease)))
            .collect())
    }

    /// Whether the session has an owner, or had one until its lease expired.
    pub fn is_owned(&self, session: &str) -> Result<bool, DataError> {
        let lease = self.rows.owner_lease(session)?;
        Ok(OwnerLease::admits(lease.as_ref(), None).is_err())
    }

    /// Stop the setup of a new session whose lease ended before its token was
    /// there to be fired.
    pub(crate) fn reconcile_setup(&self, session: &str, epoch: u64, setup: &CancellationToken) {
        if self.permit(session, Some(epoch)).is_err() {
            setup.cancel();
        }
    }

    /// End the lease when nobody renews it.
    fn watch(&self, session: String, fence: LeaseFence) {
        let me = self.me.clone();
        tokio::spawn(async move {
            let expired = fence.ended().await == FenceReason::Expired;
            // Nothing may start or report under it any more, also while this
            // is not written yet.
            while let Some(leases) = me.upgrade() {
                let (state, reason) = (OwnerLeaseState::Expired, CancelReason::LeaseExpired);
                let ended = match expired {
                    true => leases.end(&session, &fence, state, reason).map(drop),
                    false => Ok(()),
                };
                match ended {
                    Ok(()) => return leases.forget(&session, fence.epoch()),
                    Err(error) => {
                        tracing::error!(session_id = %session, %error, "Failed to record an expired lease")
                    }
                }
                drop(leases);
                tokio::time::sleep(WRITE_AGAIN_AFTER).await;
            }
        });
    }

    /// The one end of a lease that nobody took over: its queued commands are
    /// cancelled, its running ones and its setup are stopped, and nothing of
    /// them is pushed. `None` if it had ended before.
    fn end(
        &self,
        session: &str,
        fence: &LeaseFence,
        state: OwnerLeaseState,
        reason: CancelReason,
    ) -> Result<Option<Vec<CommandId>>, DataError> {
        let ended = self
            .rows
            .end_owner_lease(session, fence.epoch(), state, reason)?;
        fence.fence(match state {
            OwnerLeaseState::Released => FenceReason::Released,
            _ => FenceReason::Expired,
        });
        let Some(work) = ended else { return Ok(None) };
        self.parts.setups.cancel(session);
        let stopping = work.stopping();
        tracing::info!(session_id = %session, epoch = fence.epoch(), state = state.as_str(), stopping = stopping.len(), "A session's lease ended");
        self.stop(session, work);
        Ok(Some(stopping))
    }

    /// Stop what [`EndedWork`] names. It is recorded already, so whatever
    /// fails here is done by the cleanup of the commands.
    fn stop(&self, session: &str, work: EndedWork) {
        for id in &work.queued {
            self.parts.engines.ephemeral_secrets.remove(id);
            if let Err(error) =
                finalize_unowned_command(&self.parts.store, &self.parts.paths, id.as_str())
            {
                tracing::error!(command_id = %id, %error, "Failed to publish the end of a command");
            }
        }
        for id in &work.running {
            if let Err(error) = self.parts.canceller.cancel(id.as_str()) {
                tracing::error!(command_id = %id, %error, "Failed to stop a command");
            }
        }
        for id in work.running.into_iter().chain(work.finishing) {
            let runtime = self.parts.engines.runtime.clone();
            let executions = CommandCleanupStore::new(self.parts.store.clone())
                .executions(&id)
                .unwrap_or_default();
            tokio::spawn(async move {
                let stopped = CommandContainers::of(id.as_str())
                    .with_executions(executions)
                    .stop(runtime, StopRequest::kill(KILL_BUDGET))
                    .await;
                if let Err(error) = stopped.and_then(|stops| stops.into_result()) {
                    tracing::warn!(command_id = %id, %error, "The containers of an ended lease are not confirmed gone");
                }
            });
        }
        if work.queued.is_empty() || self.parts.setups.is_registered(session) {
            return;
        }
        // A session of a one-shot run closes with its command.
        let (lifecycle, runs) = (
            self.parts.lifecycle.clone(),
            self.parts.lifecycle_store.clone(),
        );
        let session = session.to_owned();
        tokio::spawn(async move {
            for id in &work.queued {
                if let Err(error) = lifecycle.after_command(&runs, &session, id).await {
                    tracing::error!(session_id = %session, %error, "Failed to finish closing session");
                }
            }
        });
    }

    /// The row says from now on that the lease has ended.
    fn forget(&self, session: &str, epoch: u64) {
        let mut fences = self.lock();
        if fences.get(session).is_some_and(|f| f.epoch() == epoch) {
            fences.remove(session);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, LeaseFence>> {
        self.fences.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The end of a lease as what cancels the commands under it.
pub(crate) fn cancelled_by_lease(reason: FenceReason) -> CancelRequest {
    CancelRequest {
        requested_at: Utc::now().to_rfc3339(),
        reason: match reason {
            FenceReason::Expired => CancelReason::LeaseExpired,
            FenceReason::Released => CancelReason::LeaseReleased,
            FenceReason::Lost | FenceReason::Revoked | FenceReason::Closed => {
                CancelReason::LeaseLost
            }
        },
    }
}

impl From<LeaseRefusal> for CommandError {
    fn from(refusal: LeaseRefusal) -> Self {
        match refusal {
            LeaseRefusal::Required => Self::LeaseRequired,
            LeaseRefusal::Lost => Self::LeaseLost,
        }
    }
}

fn names(commands: &[CommandId]) -> Vec<String> {
    commands.iter().map(ToString::to_string).collect()
}

fn refused(error: CommandError) -> AdmissionError {
    AdmissionError::CommandAdmission(error)
}

fn failed(source: DataError) -> AdmissionError {
    AdmissionError::Storage {
        what: "Failed to change the session's lease",
        source,
    }
}
