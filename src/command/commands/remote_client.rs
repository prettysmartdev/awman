//! Layer 2 — remote workflow polling.
//!
//! The HTTP client itself is Layer 1 (`engine::remote`, WI 0114 F-28). What
//! stays here is the presentation cadence a command drives
//! (`RemoteWorkflowPoller`) and its sources (attach supplies its pinned run's
//! source). The engine's types are re-exported so existing
//! `commands::remote_client::…` paths keep working.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::command::error::CommandError;
use crate::data::workflow_state::WorkflowState;

pub use crate::engine::remote::client::{
    ExecArg, ExecJobResponse, JobStatus, RemoteClient, RemoteResponse, SessionSetupStatusResponse,
    StartSessionRequest, StartSessionResponse,
};
pub use crate::engine::remote::events::ExecutionEventSink;

/// How often a remote workflow snapshot is refreshed.
pub const REMOTE_WORKFLOW_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Source of workflow snapshots for [`RemoteWorkflowPoller`].
#[async_trait]
pub trait WorkflowStateSource: Send + Sync {
    /// Fetch the current workflow snapshot. `Ok(None)` means that no workflow
    /// state exists right now, not that the source is unreachable.
    async fn fetch_workflow_state(&self) -> Result<Option<WorkflowState>, CommandError>;

    /// Whether the remote job reached a terminal status. Sources without a
    /// separate job-status route leave the default in place.
    async fn is_terminal(&self) -> bool {
        false
    }
}

/// Workflow source backed by the API server's per-command routes.
pub struct RemoteApiWorkflowSource {
    client: Arc<RemoteClient>,
    command_id: String,
}

impl RemoteApiWorkflowSource {
    pub fn new(client: Arc<RemoteClient>, command_id: impl Into<String>) -> Self {
        Self {
            client,
            command_id: command_id.into(),
        }
    }
}

#[async_trait]
impl WorkflowStateSource for RemoteApiWorkflowSource {
    async fn fetch_workflow_state(&self) -> Result<Option<WorkflowState>, CommandError> {
        let Some(value) = self.client.get_workflow_state(&self.command_id).await? else {
            return Ok(None);
        };
        serde_json::from_value(value).map(Some).map_err(|error| {
            CommandError::RemoteTransport(format!("invalid remote workflow state: {error}"))
        })
    }

    async fn is_terminal(&self) -> bool {
        self.client
            .job_status(&self.command_id)
            .await
            .is_ok_and(JobStatus::is_terminal)
    }
}

/// Polls a remote workflow and publishes each successful snapshot to a
/// caller-owned presentation callback.
pub struct RemoteWorkflowPoller {
    source: Arc<dyn WorkflowStateSource>,
    reachable: Arc<AtomicBool>,
    on_state: Box<dyn FnMut(&WorkflowState) + Send>,
    on_missing: Option<Box<dyn FnMut() + Send>>,
    initial_state_seen: bool,
    stop_on_disappearance: bool,
}

impl RemoteWorkflowPoller {
    pub fn new(
        source: Arc<dyn WorkflowStateSource>,
        on_state: Box<dyn FnMut(&WorkflowState) + Send>,
    ) -> Self {
        Self {
            source,
            reachable: Arc::new(AtomicBool::new(true)),
            on_state,
            on_missing: None,
            initial_state_seen: false,
            stop_on_disappearance: true,
        }
    }

    /// Publish source reachability into a caller-owned indicator.
    pub fn with_reachable(mut self, flag: Arc<AtomicBool>) -> Self {
        self.reachable = flag;
        self
    }

    /// Seed disappearance detection when the caller fetched and published an
    /// initial snapshot before starting this poller.
    pub fn with_initial_state_seen(mut self, seen: bool) -> Self {
        self.initial_state_seen = seen;
        self
    }

    /// Run followers own their lifetime; a missing snapshot during a phase
    /// transition must not stop overview polling.
    pub fn with_stop_on_disappearance(mut self, stop: bool) -> Self {
        self.stop_on_disappearance = stop;
        self
    }

    /// Successful absence of state is distinct from transport loss.
    pub fn with_missing(mut self, on_missing: Box<dyn FnMut() + Send>) -> Self {
        self.on_missing = Some(on_missing);
        self
    }

    pub fn start(self, cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.poll_loop(cancel).await;
        })
    }

    async fn poll_loop(mut self, cancel: CancellationToken) {
        let mut saw_state = self.initial_state_seen;
        loop {
            let should_stop = tokio::select! {
                _ = cancel.cancelled() => break,
                result = self.poll_once(&mut saw_state) => result,
            };

            if should_stop {
                // Preserve the final refresh: terminal API jobs get their
                // last state, while a disappearing run route leaves the
                // last terminal snapshot frozen in the TUI.
                let _ = tokio::select! {
                    _ = cancel.cancelled() => None,
                    result = self.fetch_and_publish(&mut saw_state) => result,
                };
                break;
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(REMOTE_WORKFLOW_POLL_INTERVAL) => {}
            }
        }
    }

    /// Returns true when polling should stop after one final refresh.
    async fn poll_once(&mut self, saw_state: &mut bool) -> bool {
        let terminal = self.source.is_terminal().await;
        match self.fetch_and_publish(saw_state).await {
            // A failed state fetch always keeps polling, even if a separate
            // status route happened to report terminal in the same cycle.
            None => false,
            Some(disappeared_after_state) => {
                terminal || (self.stop_on_disappearance && disappeared_after_state)
            }
        }
    }

    /// Fetch and publish one snapshot. `Some(true)` means a source that
    /// previously yielded state now reports no state; `None` means the fetch
    /// failed. Errors freeze the view and never request termination.
    async fn fetch_and_publish(&mut self, saw_state: &mut bool) -> Option<bool> {
        match self.source.fetch_workflow_state().await {
            Err(_) => {
                self.reachable.store(false, Ordering::Relaxed);
                None
            }
            Ok(None) => {
                self.reachable.store(true, Ordering::Relaxed);
                if let Some(on_missing) = self.on_missing.as_mut() {
                    on_missing();
                }
                Some(*saw_state)
            }
            Ok(Some(state)) => {
                self.reachable.store(true, Ordering::Relaxed);
                *saw_state = true;
                (self.on_state)(&state);
                Some(false)
            }
        }
    }
}
