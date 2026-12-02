//! Workflow side of live auth-block recovery (WI 0077).
//!
//! The execution owner (Layer 2) runs the recovery coordinator and publishes
//! its sanitized projection through an [`AuthRecoveryWatch`]. Engine loops —
//! workflow steps, parallel slots, squad agents and dynamic leaders — only
//! read it to decide **whether generic blocked/stuck policy is suspended**.
//! Nothing here refreshes credentials, writes to an agent, relaunches a step
//! or grants any authority: a watch is a view, never a command.
//!
//! Policy (`aspec/architecture/design.md`, Live auth recovery):
//!
//! - A current **root** auth block (`blocked`, kind `auth`, no descendant
//!   `id`) is routed to recovery instead of the generic blocked policy while
//!   recovery or evidenced user login is pending
//!   ([`AuthRecoveryGate::pending`]). During that time no `AgentBlocked`
//!   countdown, stuck countdown, problem board or needs-you pause runs; the
//!   step stays running and pending its outcome.
//! - `automatic_exhausted`, `unsupported`, `failed` and `cancelled` are not
//!   pending: the generic blocked/stuck policy applies again, without replay.
//! - A short settle window covers the instant between the agent's report and
//!   the owner publishing its first decision. It is bounded, so a forged block
//!   on an execution whose owner never engages cannot hold a run.
//! - Permission and question blocks, descendant reports and executions with no
//!   watch keep their existing policy.
//! - Explicit cancellation, run deadlines and worker lease expiry are not
//!   suspended; callers keep observing them and report their real cause.
//! - An exited process keeps its terminal outcome. Its final report (or an
//!   episode still open when it exited) only **classifies** the failure as an
//!   auth failure, which makes it ineligible for any automatic retry.

use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::data::auth_recovery::{AuthRecoverySnapshot, AuthRecoveryState};
use crate::data::program_status::{BlockedKind, EffectiveStatus, ProgramState};

/// How long a root auth block on an execution with a recovery watch waits for
/// the owner's first decision before generic policy applies. The raw
/// observation reaches the owner before the debounced display report reaches
/// the engine, so this is normally never reached.
pub const AUTH_RECOVERY_SETTLE: Duration = Duration::from_secs(1);

/// What the execution owner publishes after each coordinator change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthRecoveryGate {
    /// Latest sanitized projection; `None` before any episode opened.
    pub snapshot: Option<AuthRecoverySnapshot>,
    /// The coordinator's `suspends_blocked_policy()` when this was published.
    pub suspends_blocked_policy: bool,
}

impl AuthRecoveryGate {
    /// Whether generic blocked/stuck policy is suspended. Requires both the
    /// owner's flag and a pending projection state, so an exhausted,
    /// unsupported, failed or cancelled episode never suspends even if a
    /// publisher sets the flag by mistake.
    pub fn pending(&self) -> bool {
        self.suspends_blocked_policy
            && self.snapshot.as_ref().is_some_and(|s| {
                matches!(
                    s.progress.state,
                    AuthRecoveryState::Checking
                        | AuthRecoveryState::CredentialDelivered
                        | AuthRecoveryState::ContinuationDelivered
                        | AuthRecoveryState::AwaitingUserAuth
                )
            })
    }

    fn state(&self) -> Option<AuthRecoveryState> {
        self.snapshot.as_ref().map(|s| s.progress.state)
    }
}

/// How long a snapshot-only projection may hold generic policy in
/// `credential_delivered` / `continuation_delivered` without a new revision.
/// Those states suspend only while the owner still has work in flight; a
/// snapshot cannot say so, so the hold is bounded instead.
pub const AUTH_RECOVERY_DELIVERED_HOLD: Duration = Duration::from_secs(60);

type SnapshotReceiver = watch::Receiver<Option<AuthRecoverySnapshot>>;

#[derive(Debug, Clone)]
enum WatchSource {
    /// A gate with the coordinator's own suspension flag.
    Gate(watch::Receiver<AuthRecoveryGate>),
    /// The execution's published projection ([`AgentExecution::recovery_state`]).
    ///
    /// [`AgentExecution::recovery_state`]: crate::engine::agent_runtime::execution::AgentExecution::recovery_state
    Snapshot(SnapshotReceiver),
}

/// Read side of an execution's recovery projection.
#[derive(Debug, Clone)]
pub struct AuthRecoveryWatch {
    source: WatchSource,
    closed: bool,
    /// When the current delivered-state revision was first seen.
    delivered_since: Option<((uuid::Uuid, u64), Instant)>,
}

impl AuthRecoveryWatch {
    pub fn new(rx: watch::Receiver<AuthRecoveryGate>) -> Self {
        Self::with_source(WatchSource::Gate(rx))
    }

    /// A watch over a bare snapshot projection. Suspension is derived from the
    /// state: `checking` and `awaiting_user_auth` suspend; the delivered
    /// states suspend for at most [`AUTH_RECOVERY_DELIVERED_HOLD`] per
    /// revision; every other state never does.
    pub fn from_snapshots(rx: SnapshotReceiver) -> Self {
        Self::with_source(WatchSource::Snapshot(rx))
    }

    /// The projection the execution owner attached to `execution`, if any.
    pub fn from_execution(
        execution: &crate::engine::agent_runtime::execution::AgentExecution,
    ) -> Option<Self> {
        execution
            .recovery_gate()
            .map(Self::new)
            .or_else(|| execution.recovery_state().map(Self::from_snapshots))
    }

    fn with_source(source: WatchSource) -> Self {
        Self {
            source,
            closed: false,
            delivered_since: None,
        }
    }

    /// A publisher and its watch, starting with no episode.
    pub fn channel() -> (watch::Sender<AuthRecoveryGate>, Self) {
        let (tx, rx) = watch::channel(AuthRecoveryGate::default());
        (tx, Self::new(rx))
    }

    /// The latest published gate, marking it seen.
    pub fn current(&mut self) -> AuthRecoveryGate {
        self.read(true)
    }

    fn read(&mut self, mark_seen: bool) -> AuthRecoveryGate {
        let closed = match &self.source {
            WatchSource::Gate(rx) => rx.has_changed().is_err(),
            WatchSource::Snapshot(rx) => rx.has_changed().is_err(),
        };
        let mut gate = match &mut self.source {
            WatchSource::Gate(rx) if mark_seen => rx.borrow_and_update().clone(),
            WatchSource::Gate(rx) => rx.borrow().clone(),
            WatchSource::Snapshot(rx) => {
                let snapshot = if mark_seen {
                    rx.borrow_and_update().clone()
                } else {
                    rx.borrow().clone()
                };
                let suspends = match snapshot.as_ref().map(|s| s.progress.state) {
                    Some(AuthRecoveryState::Checking | AuthRecoveryState::AwaitingUserAuth) => true,
                    Some(
                        AuthRecoveryState::CredentialDelivered
                        | AuthRecoveryState::ContinuationDelivered,
                    ) => {
                        let key = snapshot
                            .as_ref()
                            .map(|s| (s.episode.episode_id, s.revision))
                            .expect("state implies a snapshot");
                        let since = match self.delivered_since {
                            Some((seen, since)) if seen == key => since,
                            _ => {
                                let now = Instant::now();
                                self.delivered_since = Some((key, now));
                                now
                            }
                        };
                        since.elapsed() < AUTH_RECOVERY_DELIVERED_HOLD
                    }
                    _ => false,
                };
                AuthRecoveryGate {
                    snapshot,
                    suspends_blocked_policy: suspends,
                }
            }
        };
        if closed || self.closed {
            gate.suspends_blocked_policy = false;
        }
        gate
    }

    /// Resolves when a new gate is published. Once the publisher is gone the
    /// last gate stands and this pends forever.
    pub async fn changed(&mut self) {
        if !self.closed {
            let changed = match &mut self.source {
                WatchSource::Gate(rx) => rx.changed().await.is_ok(),
                WatchSource::Snapshot(rx) => rx.changed().await.is_ok(),
            };
            if changed {
                return;
            }
        }
        if !self.closed {
            self.closed = true;
            return;
        }
        std::future::pending::<()>().await
    }
}

/// Whether `status` is a current root auth block: the only report recovery
/// can act on.
pub fn is_root_auth_block(status: Option<&EffectiveStatus>) -> bool {
    status.is_some_and(|s| {
        s.state == ProgramState::Blocked && s.kind == Some(BlockedKind::Auth) && s.id.is_none()
    })
}

/// Where a root auth block goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthBlockRouting {
    /// Generic blocked policy (no recovery pending, or no watch).
    Generic,
    /// Recovery is pending (or settling): suspend generic blocked policy.
    Recovery,
}

/// Per-execution recovery policy state held by an engine loop.
#[derive(Debug, Default)]
pub struct AuthBlockPolicy {
    watch: Option<AuthRecoveryWatch>,
    /// When the current root auth block was first reported.
    block_seen: Option<Instant>,
    /// An episode was seen open (not resumed) and no non-auth report has
    /// arrived since. Survives the owner cancelling it at stream end.
    unresolved: bool,
    root_worked: bool,
    /// The routing last applied to the current root auth block.
    applied: Option<AuthBlockRouting>,
    /// The episode and revision `unresolved` was last updated from, so a
    /// stale projection cannot re-classify after a later non-auth report.
    seen: Option<(uuid::Uuid, u64)>,
}

impl AuthBlockPolicy {
    pub fn new(watch: Option<AuthRecoveryWatch>) -> Self {
        Self {
            watch,
            ..Self::default()
        }
    }

    /// Whether the owner installed a recovery watch for this execution.
    pub fn observed(&self) -> bool {
        self.watch.is_some()
    }

    /// Record a report the engine applied. Anything other than a root auth
    /// block ends the current block (and its settle window).
    pub fn note_report(&mut self, status: Option<&EffectiveStatus>) {
        let _ = self.gate(); // consume a prior projection before newer root work
        if is_root_auth_block(status) {
            self.root_worked = false;
            self.unresolved = true;
            self.block_seen.get_or_insert_with(Instant::now);
        } else {
            self.block_seen = None;
            self.applied = None;
            if status.is_some_and(|s| s.id.is_none() && s.state == ProgramState::Working) {
                self.unresolved = false;
                self.root_worked = true;
            }
        }
    }

    /// The latest gate (default when no watch), updating the exit
    /// classification as a side effect.
    pub fn gate(&mut self) -> AuthRecoveryGate {
        let gate = self
            .watch
            .as_mut()
            .map(AuthRecoveryWatch::current)
            .unwrap_or_default();
        let revision = gate
            .snapshot
            .as_ref()
            .map(|s| (s.episode.episode_id, s.revision));
        if revision.is_some() && revision != self.seen {
            if self
                .seen
                .is_some_and(|seen| revision.is_some_and(|next| seen.0 != next.0))
            {
                self.root_worked = false;
            }
            self.seen = revision;
            match gate.state() {
                Some(AuthRecoveryState::Resumed) => self.unresolved = false,
                None => {}
                Some(_) if !self.root_worked => self.unresolved = true,
                Some(_) => {}
            }
        }
        gate
    }

    fn settling(&self) -> bool {
        self.watch.is_some()
            && self
                .block_seen
                .is_some_and(|since| since.elapsed() < AUTH_RECOVERY_SETTLE)
    }

    /// Where `status` goes now. Only a root auth block can be routed to
    /// recovery.
    pub fn routing(&mut self, status: Option<&EffectiveStatus>) -> AuthBlockRouting {
        if !is_root_auth_block(status) || self.watch.is_none() {
            return AuthBlockRouting::Generic;
        }
        if self.gate().pending() || self.settling() {
            AuthBlockRouting::Recovery
        } else {
            AuthBlockRouting::Generic
        }
    }

    /// Whether silence (stuck) countdowns are suspended: recovery is pending,
    /// or a root auth block is still settling.
    pub fn suspends_stuck(&mut self) -> bool {
        self.block_seen.is_some()
            && self.watch.is_some()
            && (self.gate().pending() || self.settling())
    }

    /// Remember the routing applied to the current root auth block.
    pub fn mark_applied(&mut self, routing: AuthBlockRouting) {
        self.applied = Some(routing);
    }

    /// The routing for `status` when it differs from the one last applied
    /// (recovery became pending, or stopped being pending). `None` when
    /// nothing changed or `status` is not a root auth block.
    pub fn changed_routing(
        &mut self,
        status: Option<&EffectiveStatus>,
    ) -> Option<AuthBlockRouting> {
        if !is_root_auth_block(status) || self.watch.is_none() {
            return None;
        }
        let routing = self.routing(status);
        (self.applied != Some(routing)).then_some(routing)
    }

    /// Resolves when the routing may have changed: a new gate, or the end of
    /// the settle window. Pends forever without a watch.
    pub async fn next_change(&mut self) {
        let settle_end = self
            .block_seen
            .map(|since| since + AUTH_RECOVERY_SETTLE)
            .filter(|end| *end > Instant::now());
        // A pending projection can lapse without a new revision (a bounded
        // delivered hold), so recheck it periodically while it suspends.
        let pending = self.watch.as_mut().is_some_and(|w| w.read(false).pending());
        let recheck = pending.then(|| Instant::now() + AUTH_RECOVERY_SETTLE);
        let wake = match (settle_end, recheck) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(watch) = self.watch.as_mut() else {
            return std::future::pending().await;
        };
        match wake {
            Some(end) => {
                tokio::select! {
                    _ = watch.changed() => {}
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(end)) => {}
                }
            }
            None => watch.changed().await,
        }
    }

    /// Whether an exit now is classified as an auth failure by the recovery
    /// projection: an episode open, awaiting user login or exhausted (any
    /// state but resumed) and not ended by a later non-auth report.
    pub fn unresolved_at_exit(&mut self) -> bool {
        let _ = self.gate();
        self.unresolved
    }
}

/// Whether a step that ended with `final_report` and `policy` is a classified
/// auth failure. `descriptor_match` is the agent descriptor's output signature
/// (only consulted for a real non-zero exit). Classification never authorizes
/// recovery or relaunch; it only removes the failure from automatic retry.
pub fn classify_terminal_auth_failure(
    final_report: Option<&EffectiveStatus>,
    policy: Option<&mut AuthBlockPolicy>,
    descriptor_match: bool,
) -> bool {
    is_root_auth_block(final_report)
        || policy.is_some_and(AuthBlockPolicy::unresolved_at_exit)
        || descriptor_match
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::auth_recovery::{
        AuthRecoveryNextAction, AuthRecoveryOutcome, AuthRecoveryProgress, AuthRecoveryReason,
        CredentialAuthorityId, RecoveryEpisodeId,
    };
    use crate::data::ids::ExecutionId;

    fn status(state: ProgramState, kind: Option<BlockedKind>) -> EffectiveStatus {
        EffectiveStatus {
            state,
            kind,
            progress: None,
            msg: None,
            app: None,
            id: None,
        }
    }

    fn gate(state: AuthRecoveryState, suspends: bool) -> AuthRecoveryGate {
        let (reason, next_action, outcome) = match state {
            AuthRecoveryState::AwaitingUserAuth => (
                Some(AuthRecoveryReason::LoginNeeded),
                AuthRecoveryNextAction::AuthenticateOnOwnerHost,
                Some(AuthRecoveryOutcome::ManualAuthRequired),
            ),
            AuthRecoveryState::Resumed => (
                None,
                AuthRecoveryNextAction::None,
                Some(AuthRecoveryOutcome::ResumedAutomatically),
            ),
            AuthRecoveryState::AutomaticExhausted
            | AuthRecoveryState::Unsupported
            | AuthRecoveryState::Failed
            | AuthRecoveryState::Cancelled => (
                Some(AuthRecoveryReason::AttemptBudgetExhausted),
                AuthRecoveryNextAction::RetryOwnerLocally,
                None,
            ),
            _ => (None, AuthRecoveryNextAction::Wait, None),
        };
        let snapshot = AuthRecoverySnapshot::new(
            RecoveryEpisodeId {
                episode_id: uuid::Uuid::new_v4(),
                execution_id: ExecutionId::new(),
                stream_generation: 1,
                authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
                workflow_step: None,
            },
            3,
            AuthRecoveryProgress {
                state,
                attempt_count: 1,
                reason,
                next_action,
                outcome,
            },
        )
        .unwrap();
        AuthRecoveryGate {
            snapshot: Some(snapshot),
            suspends_blocked_policy: suspends,
        }
    }

    #[test]
    fn errors_and_descendants_keep_the_exit_barrier_but_root_work_clears_it() {
        let (tx, watch) = AuthRecoveryWatch::channel();
        let mut policy = AuthBlockPolicy::new(Some(watch));
        tx.send(gate(AuthRecoveryState::AwaitingUserAuth, true))
            .unwrap();
        policy.note_report(Some(&status(
            ProgramState::Blocked,
            Some(BlockedKind::Auth),
        )));
        policy.note_report(Some(&status(ProgramState::Error, None)));
        assert!(policy.unresolved_at_exit());
        let mut child = status(ProgramState::Blocked, Some(BlockedKind::Auth));
        child.id = Some("child".into());
        policy.note_report(Some(&child));
        assert!(policy.unresolved_at_exit());
        assert!(!policy.suspends_stuck());
        // A revision not polled before root work cannot reclassify its exit.
        tx.send(gate(AuthRecoveryState::Checking, true)).unwrap();
        policy.note_report(Some(&status(ProgramState::Working, None)));
        assert!(!policy.unresolved_at_exit());
        assert!(!policy.suspends_stuck());
        drop(tx);
        assert!(!policy.gate().pending());
    }

    #[test]
    fn only_pending_states_with_the_owner_flag_suspend() {
        for state in [
            AuthRecoveryState::Checking,
            AuthRecoveryState::CredentialDelivered,
            AuthRecoveryState::ContinuationDelivered,
            AuthRecoveryState::AwaitingUserAuth,
        ] {
            assert!(gate(state, true).pending(), "{state:?}");
            assert!(!gate(state, false).pending(), "{state:?}");
        }
        for state in [
            AuthRecoveryState::AutomaticExhausted,
            AuthRecoveryState::Unsupported,
            AuthRecoveryState::Failed,
            AuthRecoveryState::Cancelled,
            AuthRecoveryState::Resumed,
        ] {
            assert!(!gate(state, true).pending(), "{state:?}");
        }
        assert!(!AuthRecoveryGate::default().pending());
    }

    #[test]
    fn an_execution_snapshot_projection_derives_a_bounded_suspension() {
        let (tx, rx) = watch::channel(None);
        let mut watch = AuthRecoveryWatch::from_snapshots(rx);
        assert!(!watch.current().pending());
        for (state, pending) in [
            (AuthRecoveryState::Checking, true),
            (AuthRecoveryState::AwaitingUserAuth, true),
            (AuthRecoveryState::CredentialDelivered, true),
            (AuthRecoveryState::AutomaticExhausted, false),
            (AuthRecoveryState::Unsupported, false),
            (AuthRecoveryState::Failed, false),
            (AuthRecoveryState::Cancelled, false),
            (AuthRecoveryState::Resumed, false),
        ] {
            tx.send_replace(gate(state, true).snapshot);
            assert_eq!(watch.current().pending(), pending, "{state:?}");
        }
        // A delivered revision that never changes stops suspending.
        let delivered = gate(AuthRecoveryState::ContinuationDelivered, true).snapshot;
        let key = delivered
            .as_ref()
            .map(|s| (s.episode.episode_id, s.revision))
            .unwrap();
        tx.send_replace(delivered);
        watch.delivered_since = Some((key, Instant::now() - AUTH_RECOVERY_DELIVERED_HOLD));
        assert!(!watch.current().pending());
    }

    #[test]
    fn only_root_auth_blocks_are_routed_to_recovery() {
        let (tx, watch) = AuthRecoveryWatch::channel();
        tx.send(gate(AuthRecoveryState::Checking, true)).unwrap();
        let mut policy = AuthBlockPolicy::new(Some(watch));
        let auth = status(ProgramState::Blocked, Some(BlockedKind::Auth));
        let mut nested = auth.clone();
        nested.id = Some("child".into());
        let permission = status(ProgramState::Blocked, Some(BlockedKind::Permission));
        assert_eq!(policy.routing(Some(&auth)), AuthBlockRouting::Recovery);
        assert_eq!(policy.routing(Some(&nested)), AuthBlockRouting::Generic);
        assert_eq!(policy.routing(Some(&permission)), AuthBlockRouting::Generic);
        assert_eq!(policy.routing(None), AuthBlockRouting::Generic);
        let mut unobserved = AuthBlockPolicy::new(None);
        assert_eq!(unobserved.routing(Some(&auth)), AuthBlockRouting::Generic);
        assert!(!unobserved.suspends_stuck());
    }

    #[test]
    fn exhaustion_releases_generic_policy_after_the_settle_window() {
        let (tx, watch) = AuthRecoveryWatch::channel();
        let mut policy = AuthBlockPolicy::new(Some(watch));
        let auth = status(ProgramState::Blocked, Some(BlockedKind::Auth));
        policy.note_report(Some(&auth));
        // Settling: the owner has not decided yet.
        assert_eq!(policy.routing(Some(&auth)), AuthBlockRouting::Recovery);
        policy.mark_applied(AuthBlockRouting::Recovery);
        tx.send(gate(AuthRecoveryState::AutomaticExhausted, false))
            .unwrap();
        policy.block_seen = Some(Instant::now() - AUTH_RECOVERY_SETTLE);
        assert_eq!(
            policy.changed_routing(Some(&auth)),
            Some(AuthBlockRouting::Generic)
        );
        assert!(!policy.suspends_stuck());
    }

    #[test]
    fn exit_classification_survives_owner_cancellation_but_not_resumption() {
        let (tx, watch) = AuthRecoveryWatch::channel();
        let mut policy = AuthBlockPolicy::new(Some(watch));
        let auth = status(ProgramState::Blocked, Some(BlockedKind::Auth));
        policy.note_report(Some(&auth));
        tx.send(gate(AuthRecoveryState::AwaitingUserAuth, true))
            .unwrap();
        assert!(policy.suspends_stuck());
        tx.send(gate(AuthRecoveryState::Cancelled, false)).unwrap();
        assert!(classify_terminal_auth_failure(
            None,
            Some(&mut policy),
            false
        ));

        tx.send(gate(AuthRecoveryState::Resumed, false)).unwrap();
        assert!(!classify_terminal_auth_failure(
            None,
            Some(&mut policy),
            false
        ));
        // A later working report also ends the block, and the same (stale)
        // projection cannot classify it again.
        tx.send(gate(AuthRecoveryState::Checking, true)).unwrap();
        let _ = policy.gate();
        policy.note_report(Some(&status(ProgramState::Working, None)));
        assert!(!policy.unresolved_at_exit());
        assert!(classify_terminal_auth_failure(Some(&auth), None, false));
        assert!(classify_terminal_auth_failure(None, None, true));
        assert!(!classify_terminal_auth_failure(
            Some(&status(ProgramState::Blocked, Some(BlockedKind::Question))),
            None,
            false
        ));
    }
}
