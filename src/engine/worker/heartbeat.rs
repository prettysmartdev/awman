//! Lease heartbeats.
//!
//! [`HeartbeatLoop::spawn`] posts `POST /v1/leases/{id}/heartbeat` every
//! `heartbeat_ms` (the server's value; [`DEFAULT_HEARTBEAT`] when absent) and
//! immediately whenever the run's state changes. A `cancel: true` answer, a
//! `409 lease_lost` or a revoked link fires [`HeartbeatControl::cancelled`];
//! after a lost lease [`HeartbeatControl::may_report`] is false, so the run's
//! result is discarded instead of posted.
//!
//! The lease itself is a [`LeaseFence`]: a heartbeat answer is one of the
//! sources that renew it.

use std::sync::Arc;
use std::time::Duration;

use awman_time::{DateTime, Utc};
use awman_wsp::{HeartbeatRequest, HeartbeatState};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::error::WorkerEngineError;
use super::session::{LeaseApi, LeaseRef};
use crate::engine::lease::{FenceReason, LeaseClaim, LeaseFence};

/// The heartbeat interval when the server sends none (15 s).
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

/// `heartbeat_ms` from registration, or [`DEFAULT_HEARTBEAT`].
pub fn heartbeat_interval(heartbeat_ms: Option<u64>) -> Duration {
    match heartbeat_ms {
        Some(ms) if ms > 0 => Duration::from_millis(ms),
        _ => DEFAULT_HEARTBEAT,
    }
}

/// What the next heartbeat reports.
#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatStatus {
    pub state: HeartbeatState,
    pub step: Option<String>,
    pub progress: Option<serde_json::Value>,
}

impl HeartbeatStatus {
    pub fn new(state: HeartbeatState) -> Self {
        Self {
            state,
            step: None,
            progress: None,
        }
    }
}

/// How the loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatEnd {
    /// The server answered `cancel: true`.
    Cancelled { reason: Option<String> },
    /// `409 lease_lost`: stop the run and discard its result.
    LeaseLost,
    /// The link was revoked.
    LinkRevoked,
    /// The owner stopped the loop (the run finished).
    Stopped,
}

/// The run's side of a heartbeat loop.
#[derive(Clone)]
pub struct HeartbeatControl {
    status: Arc<watch::Sender<HeartbeatStatus>>,
    lease: LeaseFence,
    stop: CancellationToken,
    /// How many [`AwaitingInputGuard`]s are held (pending dialogs).
    waiting: Arc<watch::Sender<usize>>,
}

impl HeartbeatControl {
    /// Report a new state (sent at once, not at the next tick).
    pub fn set_status(&self, status: HeartbeatStatus) {
        self.status.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });
    }

    pub fn set_state(&self, state: HeartbeatState) {
        let mut status = self.status.borrow().clone();
        status.state = state;
        self.set_status(status);
    }

    /// The lease shared by heartbeats, events, credentials and reporting.
    pub fn lease_fence(&self) -> &LeaseFence {
        &self.lease
    }

    /// Fires on `cancel: true`, a lost lease or a revoked link: the run must
    /// stop and its containers be cancelled.
    pub fn cancelled(&self) -> CancellationToken {
        self.lease.cancelled()
    }

    /// False once the lease was lost: never post the result or a release.
    pub fn may_report(&self) -> bool {
        self.lease.may_report()
    }

    /// The lease was lost.
    pub fn fence(&self) {
        self.lease.fence(FenceReason::Lost);
    }

    /// The link was revoked, and every lease with it.
    pub fn fence_revoked(&self) {
        self.lease.fence(FenceReason::Revoked);
    }

    /// Unlike ordinary cancellation, fencing forbids further events.
    pub fn fenced(&self) -> CancellationToken {
        self.lease.fenced()
    }

    pub fn cancel_reason(&self) -> Option<String> {
        self.lease.cancel_reason()
    }

    /// The lease expiry from the latest renewal.
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.lease.expires_at()
    }

    pub fn expiry_watch(&self) -> watch::Receiver<DateTime<Utc>> {
        self.lease.expiry_watch()
    }

    /// End the loop (the run finished; the result follows).
    pub fn stop(&self) {
        self.stop.cancel();
    }

    /// The signal a higher layer holds while a step dialog waits for a
    /// person (an interactive, non-yolo run): while any guard is held, a
    /// `running` lease reports `awaiting_input`, sent at once.
    pub fn awaiting_input(&self) -> AwaitingInputSignal {
        AwaitingInputSignal {
            waiting: self.waiting.clone(),
        }
    }
}

/// Marks a lease as waiting for a person while an [`AwaitingInputGuard`] is
/// held. Cheap to clone; usable from synchronous code.
#[derive(Clone)]
pub struct AwaitingInputSignal {
    waiting: Arc<watch::Sender<usize>>,
}

impl AwaitingInputSignal {
    /// Report `awaiting_input` until the returned guard is dropped.
    pub fn hold(&self) -> AwaitingInputGuard {
        self.waiting.send_modify(|n| *n += 1);
        AwaitingInputGuard {
            waiting: self.waiting.clone(),
        }
    }

    pub fn is_waiting(&self) -> bool {
        *self.waiting.borrow() > 0
    }
}

/// Held while a dialog is pending; dropping it clears the signal.
pub struct AwaitingInputGuard {
    waiting: Arc<watch::Sender<usize>>,
}

impl Drop for AwaitingInputGuard {
    fn drop(&mut self) {
        self.waiting.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Time left until an expiry that the server sent, read as soon as it arrives.
fn time_left(expires_at: DateTime<Utc>) -> Duration {
    (expires_at - Utc::now()).to_std().unwrap_or_default()
}

/// The state a beat reports: a pending dialog turns `running` into
/// `awaiting_input`; preparing and pushing are reported as they are.
fn reported_state(state: HeartbeatState, waiting: usize) -> HeartbeatState {
    match state {
        HeartbeatState::Running if waiting > 0 => HeartbeatState::AwaitingInput,
        state => state,
    }
}

pub struct HeartbeatLoop;

impl HeartbeatLoop {
    /// Start heartbeating `lease` at `interval`, first beat immediately.
    pub fn spawn(
        api: Arc<dyn LeaseApi>,
        lease: LeaseRef,
        interval: Duration,
        initial: HeartbeatStatus,
        expires_at: DateTime<Utc>,
    ) -> (HeartbeatControl, JoinHandle<HeartbeatEnd>) {
        let (status_tx, mut status_rx) = watch::channel(initial);
        let control = HeartbeatControl {
            status: Arc::new(status_tx),
            lease: LeaseFence::new(
                LeaseClaim::new(lease.server_lease_id.clone(), lease.epoch),
                time_left(expires_at),
                expires_at,
            ),
            stop: CancellationToken::new(),
            waiting: Arc::new(watch::channel(0).0),
        };
        let task = {
            let control = control.clone();
            tokio::spawn(async move {
                let mut waiting_rx = control.waiting.subscribe();
                let mut retry_soon = false;
                let mut first = true;
                // Set once the server answers `cancel: true`. The loop keeps
                // beating after that, so the lease stays valid while the run
                // stops and its partial result is posted.
                let mut cancelled: Option<Option<String>> = None;
                let stopped = |cancelled: &Option<Option<String>>| match cancelled {
                    Some(reason) => HeartbeatEnd::Cancelled {
                        reason: reason.clone(),
                    },
                    None => HeartbeatEnd::Stopped,
                };
                let fenced = |reason| match reason {
                    FenceReason::Revoked => HeartbeatEnd::LinkRevoked,
                    _ => HeartbeatEnd::LeaseLost,
                };
                loop {
                    if !first {
                        let wait = if retry_soon { interval / 3 } else { interval };
                        tokio::select! {
                            biased;
                            reason = control.lease.ended() => return fenced(reason),
                            _ = control.stop.cancelled() => return stopped(&cancelled),
                            changed = status_rx.changed() => {
                                if changed.is_err() {
                                    return stopped(&cancelled);
                                }
                            }
                            _ = waiting_rx.changed() => {}
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                    first = false;
                    let status = status_rx.borrow_and_update().clone();
                    let request = HeartbeatRequest {
                        state: reported_state(status.state, *waiting_rx.borrow_and_update()),
                        step: status.step,
                        progress: status.progress,
                    };
                    let answer = tokio::select! {
                        biased;
                        reason = control.lease.ended() => return fenced(reason),
                        _ = control.stop.cancelled() => return stopped(&cancelled),
                        answer = api.heartbeat(&lease, &request) => answer,
                    };
                    match answer {
                        Ok(response) => {
                            let expires_in = time_left(response.expires_at);
                            if let Err(ended) = control.lease.renew(expires_in, response.expires_at)
                            {
                                return fenced(ended.0);
                            }
                            retry_soon = false;
                            if response.cancel && cancelled.is_none() {
                                control.lease.cancel(response.cancel_reason.clone());
                                cancelled = Some(response.cancel_reason);
                            }
                        }
                        Err(WorkerEngineError::LeaseLost) => {
                            control.fence();
                            return HeartbeatEnd::LeaseLost;
                        }
                        Err(WorkerEngineError::LinkRevoked) => {
                            control.fence_revoked();
                            return HeartbeatEnd::LinkRevoked;
                        }
                        Err(error) => {
                            tracing::warn!(lease = %lease.server_lease_id, %error, "lease heartbeat failed; retrying");
                            retry_soon = true;
                        }
                    }
                }
            })
        };
        (control, task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::execution_event::ExecutionEvent;
    use awman_wsp::{Credentials, HeartbeatResponse};
    use tokio::sync::mpsc;
    use tokio::time::Instant;

    /// Answers each heartbeat with the next scripted answer, then never again.
    struct ScriptedApi(tokio::sync::Mutex<mpsc::UnboundedReceiver<Answer>>);
    type Answer = Result<Duration, WorkerEngineError>;

    #[async_trait::async_trait]
    impl LeaseApi for ScriptedApi {
        async fn heartbeat(
            &self,
            _: &LeaseRef,
            _: &HeartbeatRequest,
        ) -> Result<HeartbeatResponse, WorkerEngineError> {
            let answer = self.0.lock().await.recv().await;
            match answer {
                Some(answer) => Ok(HeartbeatResponse {
                    expires_at: Utc::now() + answer?,
                    cancel: false,
                    cancel_reason: None,
                }),
                None => std::future::pending().await,
            }
        }
        async fn post_events(
            &self,
            _: &LeaseRef,
            _: &[ExecutionEvent],
        ) -> Result<usize, WorkerEngineError> {
            unreachable!("only heartbeats")
        }
        async fn credentials(&self, _: &LeaseRef) -> Result<Credentials, WorkerEngineError> {
            unreachable!("only heartbeats")
        }
    }

    fn spawn(
        ttl: Duration,
    ) -> (
        mpsc::UnboundedSender<Answer>,
        HeartbeatControl,
        JoinHandle<HeartbeatEnd>,
    ) {
        let (answers, rx) = mpsc::unbounded_channel();
        let (control, task) = HeartbeatLoop::spawn(
            Arc::new(ScriptedApi(tokio::sync::Mutex::new(rx))),
            LeaseRef {
                server_lease_id: "server-lease".into(),
                epoch: 3,
            },
            Duration::from_secs(1),
            HeartbeatStatus::new(HeartbeatState::Running),
            Utc::now() + ttl,
        );
        (answers, control, task)
    }

    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_answer_and_a_direct_renewal_move_the_same_fence() {
        let start = Instant::now();
        let (answers, control, task) = spawn(Duration::from_secs(60));
        let mut expiry = control.expiry_watch();
        assert_eq!(control.lease_fence().owner(), "server-lease");
        assert_eq!(control.lease_fence().epoch(), 3);

        answers.send(Ok(Duration::from_secs(120))).unwrap();
        expiry.changed().await.unwrap();
        let from_heartbeat = control.expires_at();
        assert!(from_heartbeat > Utc::now() + Duration::from_secs(100));

        let direct = Duration::from_secs(300);
        control
            .lease_fence()
            .renew(direct, Utc::now() + direct)
            .unwrap();
        assert!(control.expires_at() > from_heartbeat);

        // No answer comes any more: the loop ends at the direct renewal's
        // deadline, not at the one from the heartbeat.
        assert_eq!(task.await.unwrap(), HeartbeatEnd::LeaseLost);
        assert!(start.elapsed() >= direct);
        assert!(!control.may_report());
        assert_eq!(
            control.lease_fence().fence_reason(),
            Some(FenceReason::Expired)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_tells_a_lost_lease_from_a_revoked_link() {
        for (error, end, reason) in [
            (
                WorkerEngineError::LeaseLost,
                HeartbeatEnd::LeaseLost,
                FenceReason::Lost,
            ),
            (
                WorkerEngineError::LinkRevoked,
                HeartbeatEnd::LinkRevoked,
                FenceReason::Revoked,
            ),
        ] {
            let (answers, control, task) = spawn(Duration::from_secs(60));
            answers.send(Err(error)).unwrap();
            assert_eq!(task.await.unwrap(), end);
            assert_eq!(control.lease_fence().fence_reason(), Some(reason));
        }
    }
}
