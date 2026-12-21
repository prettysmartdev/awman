//! Following one pinned run (WI 0180 §8): every terminal the run opens is
//! shown as a slot through the same terminal transport, replay pipeline and
//! daemon grants as ordinary attach, and the run's published workflow state
//! drives the overview. The follower moves with leader → workflow handoff and
//! later terminal changes of the pinned run, and ends when that run ends or
//! is replaced: it never jumps to a later run.
//!
//! Viewer cancellation is separate from the producer: every token here is a
//! child of the viewer's own token, and teardown cancels bridges and the
//! workflow poller only, under one deadline.
use super::resolve::{read_pinned_terminals, PinnedRun, RunResolver, TerminalSelector};
use super::*;
use crate::command::commands::remote_client::{RemoteWorkflowPoller, WorkflowStateSource};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

struct SlotTask {
    step_name: String,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SlotTask {
    fn drop(&mut self) {
        // Cancels the viewer bridge, never the producer or its container.
        self.cancel.cancel();
        self.task.abort();
    }
}

struct FollowTasks {
    cancel: CancellationToken,
    poller: tokio::task::JoinHandle<()>,
    slots: HashMap<TerminalId, SlotTask>,
}

/// One deadline for the whole viewer teardown, well below the presenter's
/// reply timeout, so a reattach right after a detach is never refused while
/// many slots or a half-dead socket wind down.
pub(crate) const FOLLOW_TEARDOWN_DEADLINE: Duration = Duration::from_secs(3);

impl FollowTasks {
    /// Cancel the poller and every slot bridge at once, then wait for all of
    /// them together under [`FOLLOW_TEARDOWN_DEADLINE`]; whatever is still
    /// running after it is aborted. Producers are never touched.
    async fn teardown(&mut self) {
        self.cancel.cancel();
        let mut slots: Vec<SlotTask> = self.slots.drain().map(|(_, slot)| slot).collect();
        for slot in &slots {
            slot.cancel.cancel();
        }
        let joined = {
            let poller = &mut self.poller;
            let bridges = slots.iter_mut().map(|slot| &mut slot.task);
            tokio::time::timeout(
                FOLLOW_TEARDOWN_DEADLINE,
                futures_util::future::join(poller, futures_util::future::join_all(bridges)),
            )
            .await
        };
        if joined.is_err() {
            self.poller.abort();
            for slot in &slots {
                slot.task.abort();
            }
        }
    }
}

impl Drop for FollowTasks {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.poller.abort();
    }
}

/// The pinned run's workflow state as a poller source.
struct PinnedWorkflow {
    resolver: Arc<dyn RunResolver>,
    pin: PinnedRun,
}

#[async_trait]
impl WorkflowStateSource for PinnedWorkflow {
    async fn fetch_workflow_state(
        &self,
    ) -> Result<Option<crate::data::workflow_state::WorkflowState>, CommandError> {
        self.resolver.workflow_state(&self.pin).await
    }
}

/// One discovery result for the pinned run.
#[derive(Debug)]
enum FollowEvent {
    /// Complete open-slot set, validated against the pin before and after
    /// discovery. Empty is normal during image preparation or phase handoff.
    Snapshot(Vec<TerminalRecord>),
    DaemonUnreachable,
    RunEnded,
}

/// Polls the pinned run's terminals on the startup policy's cadence.
struct RunDiscovery {
    resolver: Arc<dyn RunResolver>,
    pin: PinnedRun,
    selector: TerminalSelector,
    interval: Duration,
    next_poll: tokio::time::Instant,
}

impl RunDiscovery {
    async fn next(&mut self) -> Result<FollowEvent, CommandError> {
        tokio::time::sleep_until(self.next_poll).await;
        self.next_poll = tokio::time::Instant::now() + self.interval;
        match read_pinned_terminals(self.resolver.as_ref(), &self.pin).await {
            Err(_) => Ok(FollowEvent::DaemonUnreachable),
            Ok(None) => Ok(FollowEvent::RunEnded),
            Ok(Some(records)) => Ok(FollowEvent::Snapshot(
                self.selector.select(&self.pin, records)?,
            )),
        }
    }
}

impl AttachCommand {
    pub(super) async fn follow_run(
        &self,
        resolver: Arc<dyn RunResolver>,
        pin: PinnedRun,
        frontend: &mut dyn AttachCommandFrontend,
        cancel: &CancellationToken,
    ) -> Result<AttachOutcome, CommandError> {
        let reachable = Arc::new(AtomicBool::new(true));
        let (state_tx, mut state_rx) = tokio::sync::watch::channel(None);
        let missing_tx = state_tx.clone();
        let session_cancel = cancel.child_token();
        let poller = RemoteWorkflowPoller::new(
            Arc::new(PinnedWorkflow {
                resolver: resolver.clone(),
                pin: pin.clone(),
            }),
            Box::new(move |state| {
                let _ = state_tx.send(Some(state.clone()));
            }),
        )
        .with_reachable(reachable.clone())
        .with_stop_on_disappearance(false)
        .with_missing(Box::new(move || {
            let _ = missing_tx.send(None);
        }))
        .start(session_cancel.clone());
        let mut tasks = FollowTasks {
            cancel: session_cancel,
            poller,
            slots: HashMap::new(),
        };
        let mut discovery = RunDiscovery {
            resolver: resolver.clone(),
            pin,
            selector: self.terminal_selector(),
            interval: self.startup_policy.check_interval,
            next_poll: tokio::time::Instant::now(),
        };
        let hangup = frontend.hangup();
        let startup_deadline = tokio::time::Instant::now() + self.startup_policy.window;
        let mut saw_terminal = false;
        let mut saw_workflow = false;
        let mut has_workflow = false;
        let mut last_terminal = None;
        let mut last_state = AttachViewState::Resolving;
        let mut workflow_open = true;
        // Keep the discovery future alive while the workflow watch changes;
        // restarting it could starve terminal discovery on a busy workflow.
        let result = 'follow: loop {
            let event = {
                let next = discovery.next();
                tokio::pin!(next);
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break 'follow Ok((AttachEnd::Cancelled, DetachReason::User)),
                        _ = hangup.cancelled() => break 'follow Ok((AttachEnd::Cancelled, DetachReason::Hangup)),
                        _ = tokio::time::sleep_until(startup_deadline), if !saw_terminal => break 'follow Ok((AttachEnd::StartupTimedOut, DetachReason::User)),
                        event = &mut next => break event,
                        changed = state_rx.changed(), if workflow_open => {
                            if changed.is_ok() {
                                let state = state_rx.borrow_and_update().clone();
                                if let Some(state) = state {
                                    frontend.publish_workflow(&state);
                                    saw_workflow = true;
                                    has_workflow = true;
                                } else {
                                    frontend.clear_workflow();
                                    has_workflow = false;
                                }
                            } else {
                                workflow_open = false;
                            }
                        }
                    }
                }
            };
            let event = match event {
                Ok(event) => event,
                Err(error) => break Err(error),
            };
            let state = match event {
                FollowEvent::RunEnded => break Ok((AttachEnd::RunCompleted, DetachReason::User)),
                FollowEvent::DaemonUnreachable => AttachViewState::DaemonUnreachable,
                FollowEvent::Snapshot(records) => {
                    let ids: HashSet<_> = records.iter().map(|r| r.id.clone()).collect();
                    tasks.slots.retain(|id, task| {
                        if !ids.contains(id) {
                            frontend.remove_terminal_slot(&task.step_name);
                            return false;
                        }
                        true
                    });
                    let mut connection_failed = false;
                    for record in &records {
                        if tasks
                            .slots
                            .get(&record.id)
                            .is_some_and(|slot| !slot.task.is_finished())
                        {
                            continue;
                        }
                        let options = TerminalClientOptions {
                            annotations: self.annotations.clone(),
                            actor: None,
                            read_only: self.read_only,
                            history: true,
                        };
                        let stream = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break 'follow Ok((AttachEnd::Cancelled, DetachReason::User)),
                            _ = hangup.cancelled() => break 'follow Ok((AttachEnd::Cancelled, DetachReason::Hangup)),
                            _ = tokio::time::sleep_until(startup_deadline), if !saw_terminal => break 'follow Ok((AttachEnd::StartupTimedOut, DetachReason::User)),
                            result = tokio::time::timeout(Duration::from_secs(2), resolver.open_terminal(&record.id, &options, &self.env)) => match result {
                                Ok(Ok(stream)) => stream,
                                _ => { connection_failed = true; continue; }
                            }
                        };
                        let source = record.source.as_ref();
                        let label = source
                            .and_then(|s| s.step_name.as_deref())
                            .unwrap_or("leader");
                        let step_name = format!("{label}:{}", record.id);
                        let slot_cancel = tasks.cancel.child_token();
                        let task = match frontend.bind_terminal_slot(
                            AttachSlot::from_record(step_name.clone(), record),
                            stream,
                            self.read_only,
                            self.host_output_policy,
                            slot_cancel.clone(),
                        ) {
                            Ok(task) => task,
                            Err(error) => break 'follow Err(error),
                        };
                        tasks.slots.insert(
                            record.id.clone(),
                            SlotTask {
                                step_name,
                                cancel: slot_cancel,
                                task,
                            },
                        );
                        saw_terminal = true;
                        last_terminal = Some(record.id.clone());
                    }
                    if connection_failed || !reachable.load(Ordering::Relaxed) {
                        AttachViewState::DaemonUnreachable
                    } else if saw_workflow && !has_workflow {
                        AttachViewState::WorkflowStateMissing
                    } else if !records.is_empty() {
                        AttachViewState::Live
                    } else if !saw_terminal {
                        AttachViewState::WaitingForTerminal
                    } else if !saw_workflow {
                        AttachViewState::WorkflowStateMissing
                    } else {
                        AttachViewState::BetweenTerminals
                    }
                }
            };
            if state != last_state {
                frontend.attach_view_state(state.clone());
                last_state = state;
            }
        };
        tasks.teardown().await;
        let (end, detach_reason) = result?;
        if end == AttachEnd::StartupTimedOut {
            frontend.attach_status(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: end.message(self.startup_policy),
            });
        } else {
            frontend.attach_view_state(AttachViewState::Ended(end));
        }
        Ok(AttachOutcome {
            terminal_id: last_terminal,
            startup_end: Some(end),
            exit_code: i32::from(end == AttachEnd::StartupTimedOut),
            detach_reason,
            owner_view: None,
        })
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    #[tokio::test]
    async fn evicting_a_stalled_slot_aborts_its_owned_bridge() {
        let (hold, released) = tokio::sync::oneshot::channel::<()>();
        let bridge = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let _hold = hold;
            std::future::pending::<()>().await;
        }));
        let slot = SlotTask {
            step_name: "build".into(),
            cancel: CancellationToken::new(),
            task: tokio::spawn(async move {
                let _ = bridge.await;
            }),
        };
        drop(slot);
        assert!(tokio::time::timeout(Duration::from_secs(2), released)
            .await
            .expect("evicted bridge still holds its transport")
            .is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn many_stuck_bridges_are_torn_down_under_one_deadline() {
        let cancel = CancellationToken::new();
        let poller = tokio::spawn(std::future::pending::<()>());
        let mut slots = HashMap::new();
        for _ in 0..7 {
            slots.insert(
                TerminalId::new(),
                SlotTask {
                    step_name: "build".into(),
                    cancel: CancellationToken::new(),
                    // A bridge stuck on a half-dead socket ignores its token.
                    task: tokio::spawn(std::future::pending::<()>()),
                },
            );
        }
        let mut tasks = FollowTasks {
            cancel,
            poller,
            slots,
        };
        let started = tokio::time::Instant::now();
        tasks.teardown().await;
        let elapsed = started.elapsed();
        assert!(elapsed <= FOLLOW_TEARDOWN_DEADLINE, "{elapsed:?}");
        assert!(tasks.slots.is_empty());
        tokio::task::yield_now().await;
        assert!(tasks.poller.is_finished());
    }
}
