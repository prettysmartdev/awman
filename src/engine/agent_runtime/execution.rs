//! Runtime-independent execution types — `AgentInstance` trait +
//! `AgentExecution` type, plus the unified handle/exit/stats shapes shared by
//! every backend.

use crate::data::terminal::TerminalOwnerInfo;
use crate::engine::terminal_hub::{
    TerminalHandle, TerminalHub, TerminalInput, TerminalRegistration,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use awman_time::{DateTime, Utc};
use serde::Serialize;

use crate::data::program_status::EffectiveStatus;
use crate::engine::agent_runtime::frontend::AgentFrontend;
use crate::engine::agent_runtime::output_tail::OutputTail;
use crate::engine::agent_runtime::program_status::SharedProgramStatusTracker;
use crate::engine::agent_runtime::StopRequest;
use crate::engine::error::EngineError;

pub use crate::data::session::AgentHandle;

/// Registration metadata carried to the actual PTY bridge by a launch wrapper.
#[derive(Clone)]
pub struct TerminalLaunch {
    pub hub: Arc<TerminalHub>,
    pub owner: TerminalOwnerInfo,
    pub agent: String,
    pub model: Option<String>,
    /// The backend the agent runs in (recorded on the terminal).
    pub runtime: Option<crate::data::config::runtime::RuntimeKind>,
    pub(crate) handle: Arc<Mutex<Option<TerminalHandle>>>,
    pub(crate) drain: Arc<crate::engine::agent_runtime::output_tail::OutputTail>,
    /// Automation ownership for this terminal (WI 0070): the initial
    /// snapshot registered atomically with the terminal, and the controller
    /// callback told the registered id before any producer runs.
    pub automation: Option<TerminalAutomationBinding>,
}

/// Told the registered terminal id before any producer runs.
pub type TerminalRegisteredHook =
    Arc<dyn Fn(&crate::data::ids::TerminalId, &Arc<TerminalHub>) + Send + Sync>;

/// How an automation launch binds its terminal at registration.
#[derive(Clone)]
pub struct TerminalAutomationBinding {
    pub snapshot: crate::data::automation_records::AutomationSnapshot,
    pub on_registered: TerminalRegisteredHook,
}

impl std::fmt::Debug for TerminalLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalLaunch")
            .field("owner", &self.owner)
            .field("agent", &self.agent)
            .field("model", &self.model)
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

impl TerminalLaunch {
    pub(crate) fn register_pty(
        &self,
        cols: u16,
        rows: u16,
        master: &Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>,
    ) -> (TerminalHandle, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        let (stdin, receiver) = crate::engine::terminal_hub::input_channel();
        let master = Arc::downgrade(master);
        let resize = Arc::new(move |cols, rows| {
            if let Some(master) = master.upgrade() {
                if let Ok(master) = master.lock() {
                    let _ = master.resize(portable_pty::PtySize {
                        cols,
                        rows,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
        });
        (
            self.register(
                cols,
                rows,
                TerminalInput {
                    stdin,
                    resize: Some(resize),
                },
            ),
            receiver,
        )
    }
    pub fn register(&self, cols: u16, rows: u16, input: TerminalInput) -> TerminalHandle {
        let handle = self.hub.register(
            TerminalRegistration {
                automation: self.automation.as_ref().map(|a| a.snapshot.clone()),
                owner: self.owner.clone(),
                agent: self.agent.clone(),
                model: self.model.clone(),
                runtime: self.runtime,
                cols,
                rows,
            },
            input,
        );
        *self.handle.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle.clone());
        if let Some(binding) = &self.automation {
            (binding.on_registered)(handle.id(), &self.hub);
        }
        handle
    }
}

/// Receive remote input directly in a runtime writer, retaining its byte bound.
pub(crate) async fn next_terminal_input(
    receiver: &mut Option<tokio::sync::mpsc::Receiver<Vec<u8>>>,
) -> Vec<u8> {
    if let Some(rx) = receiver {
        if let Some(bytes) = rx.recv().await {
            return bytes;
        }
    }
    std::future::pending().await
}

/// Stats returned by the runtime for a single running agent.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStats {
    pub name: String,
    pub cpu_percent: f64,
    pub memory_mb: f64,
}

/// The process that launched an agent, when the runtime records one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentOwner {
    pub pid: u32,
    /// Whether the OS still reports `pid` alive at inspection time.
    pub alive: bool,
}

/// Everything a runtime can say about one agent. Common fields are typed;
/// runtime-specific facts go in `runtime_extras` as display-ready
/// `key → value` pairs so Layer 2 never matches on the runtime type.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentDetail {
    pub id: String,
    pub name: String,
    pub image: String,
    pub started_at: DateTime<Utc>,
    pub running: bool,
    /// `None` when the agent is not running or the stats call failed: an
    /// unmeasured value is "not reported", never zero.
    pub cpu_percent: Option<f64>,
    pub memory_mb: Option<f64>,
    /// `None` on runtimes that record no launching process.
    pub owner: Option<AgentOwner>,
    /// Ordered, display-ready extras.
    pub runtime_extras: BTreeMap<String, String>,
}

/// Build an [`AgentDetail`] from a handle and a stats result. Shared by the
/// `AgentRuntimeEngine::inspect` and `ContainerBackend::inspect` defaults.
/// Stats are dropped when the call failed (stopped agent, failed probe): an
/// unmeasured value is "not reported", never zero.
pub fn default_detail(handle: &AgentHandle, stats: Result<AgentStats, EngineError>) -> AgentDetail {
    let stats = stats.ok();
    AgentDetail {
        id: handle.id.clone(),
        name: handle.name.clone(),
        image: handle.image_tag.clone(),
        started_at: handle.started_at,
        running: true,
        cpu_percent: stats.as_ref().map(|s| s.cpu_percent),
        memory_mb: stats.map(|s| s.memory_mb),
        owner: None,
        runtime_extras: BTreeMap::new(),
    }
}

/// Exit information returned when an agent's execution finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentExitInfo {
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
}

/// Identity preview for a configured-but-not-running agent: name + image,
/// no started-at (the agent hasn't started yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandlePreview {
    pub id: String,
    pub name: String,
    pub image: String,
}

/// Attention event published by the engine's detector task.
///
/// Lifecycle: the detector first runs in *grace* mode — it watches for the
/// agent's first byte of output. If grace expires before that byte
/// arrives, `StartupGraceExpired` is published once and the detector
/// kills the agent via its cancel callback, exiting. After the first
/// byte arrives, grace is discarded and the detector switches to the
/// regular `Stuck`/`Unstuck` loop driven by `stuck_timeout`.
/// Accepted OSC 7501 reports supersede silence while records remain. Clearing
/// all records resumes silence detection from the clear; RIS keeps the reporting
/// latch. The latch lasts until execution end or a new step/container. Sandbox
/// emits only reports, without silence/grace events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StuckEvent {
    Stuck,
    Unstuck,
    /// The agent never produced output before its grace window
    /// elapsed. The detector has invoked the cancel callback; subscribers
    /// should treat the step / prompt as failed.
    StartupGraceExpired,
    /// Effective OSC 7501 status changed. State/kind transitions are deduplicated
    /// and limited to one per 250 ms; display updates to one per second.
    /// `None` means all records were cleared.
    Reported(Option<EffectiveStatus>),
}

/// Fully-built but not-yet-running agent handle. Trait so `Box<dyn>` keeps
/// the runtime's concrete type opaque to callers outside Layer 1.
///
/// This is the first half of the two-step build/run pattern: a runtime's
/// `build()` configures an instance without spawning; the caller can run
/// preparatory side-effects (image checks, overlay validation) and then
/// spawn with the appropriate frontend via `run_with_frontend`.
pub trait AgentInstance: Send + Sync {
    /// Identity preview (name + image) before the agent has started.
    fn handle_preview(&self) -> AgentHandlePreview;

    /// Run the agent with the supplied frontend bound to its I/O. Consumes
    /// `self` and produces an `AgentExecution` that the caller awaits.
    /// A runtime MUST release the frontend by the time `wait()` resolves,
    /// its future is dropped, or the execution is dropped.
    fn run_with_frontend(
        self: Box<Self>,
        frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError>;

    /// The launch's shared output redaction set (every registered
    /// credential and env grant), for side channels that read guest-written
    /// data outside the frontend's output path (the automation lifecycle
    /// channel). Wrappers forward it; a runtime without one returns empty.
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        crate::engine::auth::redaction::RedactionSet::default()
    }
}

/// Carry a launch's structured stdout protocol through a runtime-neutral
/// instance. Announce it before the backend can report Running or take I/O.
pub fn with_output_format(
    instance: Box<dyn AgentInstance>,
    format: crate::data::agent_output_format::AgentOutputFormat,
) -> Box<dyn AgentInstance> {
    if !format.is_structured() {
        return instance;
    }
    Box::new(OutputFormatInstance { instance, format })
}

struct OutputFormatInstance {
    instance: Box<dyn AgentInstance>,
    format: crate::data::agent_output_format::AgentOutputFormat,
}

/// Carry resolved bridge configuration through an existing runtime launch plan.
pub(crate) fn with_program_status_config(
    instance: Box<dyn AgentInstance>,
    config: crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig,
) -> Box<dyn AgentInstance> {
    Box::new(ProgramStatusInstance { instance, config })
}

struct ProgramStatusInstance {
    instance: Box<dyn AgentInstance>,
    config: crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig,
}

impl AgentInstance for ProgramStatusInstance {
    fn handle_preview(&self) -> AgentHandlePreview {
        self.instance.handle_preview()
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.instance.output_redaction()
    }
    fn run_with_frontend(
        self: Box<Self>,
        frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        self.instance
            .run_with_frontend(with_program_status_frontend(frontend, self.config))
    }
}

pub(crate) fn with_program_status_frontend(
    frontend: Box<dyn AgentFrontend>,
    config: crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig,
) -> Box<dyn AgentFrontend> {
    let redaction = frontend.output_redaction();
    Box::new(ProgramStatusFrontend {
        redaction,
        frontend,
        config,
        terminal: None,
    })
}

struct ProgramStatusFrontend {
    redaction: crate::engine::auth::redaction::RedactionSet,
    frontend: Box<dyn AgentFrontend>,
    config: crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig,
    terminal: Option<crate::engine::agent_runtime::execution::TerminalLaunch>,
}

impl crate::data::message::UserMessageSink for ProgramStatusFrontend {
    fn write_message(&mut self, message: crate::data::message::UserMessage) {
        self.frontend.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.frontend.replay_queued();
    }
}

#[async_trait::async_trait]
impl AgentFrontend for ProgramStatusFrontend {
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.redaction.clone()
    }
    fn terminal_launch(&self) -> Option<crate::engine::agent_runtime::execution::TerminalLaunch> {
        let mut launch = self
            .terminal
            .clone()
            .or_else(|| self.frontend.terminal_launch())?;
        if let Some(mut source) = self.frontend.terminal_source() {
            if source.container.is_none() {
                source.container = launch
                    .owner
                    .source
                    .as_ref()
                    .and_then(|s| s.container.clone());
            }
            launch.owner.source = Some(source);
        }
        Some(launch)
    }
    fn terminal_source(&self) -> Option<crate::data::execution_event::EventSource> {
        self.frontend.terminal_source()
    }
    fn program_status_config(
        &self,
    ) -> crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig {
        self.config
    }
    fn report_status(&mut self, status: crate::engine::agent_runtime::frontend::AgentStatus) {
        self.frontend.report_status(status);
    }
    fn report_progress(&mut self, progress: crate::engine::agent_runtime::frontend::AgentProgress) {
        self.frontend.report_progress(progress);
    }
    fn take_io(&mut self) -> crate::engine::agent_runtime::frontend::AgentIo {
        self.frontend.take_io()
    }
    fn acp_io_gates(&self) -> Option<crate::engine::agent_runtime::frontend::AcpIoGates> {
        self.frontend.acp_io_gates()
    }
    fn set_agent_output_format(
        &mut self,
        format: crate::data::agent_output_format::AgentOutputFormat,
    ) {
        self.frontend.set_agent_output_format(format);
    }
    fn grace_timeout(&self) -> std::time::Duration {
        self.frontend.grace_timeout()
    }
    fn startup_timing(&self) -> crate::data::automation::StartupTiming {
        self.frontend.startup_timing()
    }
    fn stuck_timeout(&self) -> std::time::Duration {
        self.frontend.stuck_timeout()
    }
}

impl AgentInstance for OutputFormatInstance {
    fn handle_preview(&self) -> AgentHandlePreview {
        self.instance.handle_preview()
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.instance.output_redaction()
    }

    fn run_with_frontend(
        self: Box<Self>,
        mut frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        frontend.set_agent_output_format(self.format);
        self.instance.run_with_frontend(frontend)
    }
}

/// "Fully prepared, ready-to-run agent handle" — the type passed by
/// Layer 2 to `WorkflowEngine` without leaking backend or frontend details.
pub struct AgentExecution {
    terminal: Option<crate::engine::agent_runtime::execution::TerminalLaunch>,
    handle: AgentHandle,
    inner: ExecutionState,
    stuck_tx: Arc<tokio::sync::broadcast::Sender<StuckEvent>>,
    /// Rolling buffer of the container's recent combined stdout/stderr, fed by
    /// the I/O bridge. `None` for the inert/test constructor. The workflow
    /// engine reads this after `wait()` to persist a failure log when a
    /// container exits unexpectedly.
    output_tail: Option<Arc<OutputTail>>,
    program_status: Option<SharedProgramStatusTracker>,
}

enum ExecutionState {
    Running(Box<dyn ExecutionBackend>),
    Finished(AgentExitInfo),
    Detached,
}

/// Exit code recorded when the engine kills a container without waiting
/// for its real exit status (128 + SIGKILL, the code `docker kill` yields).
pub const KILLED_EXIT_CODE: i32 = 137;

type CancelFn = dyn Fn(&StopRequest) -> Result<(), EngineError> + Send + Sync;

/// Standalone cancel handle — extracted before `wait()` moves the backend,
/// so the engine can cancel an agent mid-step while the wait future is
/// in flight. Backends produce these via `ExecutionBackend::cancel_handle`.
pub struct CancelHandle {
    cancel: Box<CancelFn>,
    stops_agent: bool,
}

impl CancelHandle {
    /// A handle that may only end the local client; the runtime resource is
    /// stopped separately.
    pub fn new(f: impl Fn() -> Result<(), EngineError> + Send + Sync + 'static) -> Self {
        Self {
            cancel: Box::new(move |_| f()),
            stops_agent: false,
        }
    }
    /// A handle whose `Ok` means the runtime resource is stopped and removed,
    /// within the deadline of the request it is given.
    pub fn stopping(
        f: impl Fn(&StopRequest) -> Result<(), EngineError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            cancel: Box::new(f),
            stops_agent: true,
        }
    }
    pub fn cancel(&self) -> Result<(), EngineError> {
        self.cancel_by(&StopRequest::graceful())
    }
    /// [`Self::cancel`], where a handle that [stops the agent](Self::stopping)
    /// follows `request`.
    pub fn cancel_by(&self, request: &StopRequest) -> Result<(), EngineError> {
        (self.cancel)(request)
    }
    /// See [`Self::stopping`].
    pub fn stops_agent(&self) -> bool {
        self.stops_agent
    }
}

/// Internal trait — the concrete execution wrapper that backends produce.
/// Not pub outside the engine crate.
pub(crate) trait ExecutionBackend: Send {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError>;
    fn cancel(&self) -> Result<(), EngineError>;

    fn frontend_for_wait(&mut self) -> Option<FrontendWaitGuard> {
        None
    }

    /// Return a standalone cancel handle that works after `wait()` moves the
    /// backend into a blocking task. Every backend must provide one so a
    /// dropped wait future can stop the child and release its frontend.
    fn cancel_handle(&self) -> CancelHandle;

    /// Whether dropping the owning `AgentExecution` should cancel the child.
    /// Reattachable runtimes override this because process shutdown must not
    /// turn ownership release into container removal.
    fn cancel_on_execution_drop(&self) -> bool {
        true
    }

    /// Best-effort: push raw bytes into the running agent's stdin.
    ///
    /// Used by `WorkflowEngine` for the `ContinueInCurrentContainer` advance
    /// — the next step's prompt is written into the still-running PTY rather
    /// than spawning a fresh agent. Returns `Ok(false)` when the backend
    /// cannot inject (e.g. inherit-stdio with no PTY bridge), in which case
    /// the engine falls back to a fresh launch.
    fn prepare_workflow_reuse(&self) -> Result<bool, EngineError> {
        Ok(false)
    }

    /// Identity of the workspace exclusion plans this agent was created
    /// with (`data::workspace::workspace_exclusion_identity`); `None` when
    /// it has none. Backends that enforce exclusions override this.
    fn workspace_exclusion_identity(&self) -> Option<String> {
        None
    }

    fn try_inject_stdin(&self, _bytes: &[u8]) -> Result<bool, EngineError> {
        Ok(false)
    }
}

/// Holds a backend's frontend for the length of a wait and runs the
/// backend's cleanup when the wait ends.
pub(crate) struct FrontendWaitGuard {
    /// Held, never read: the frontend stays alive until the wait ends.
    _frontend: Arc<std::sync::Mutex<Box<dyn AgentFrontend>>>,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl FrontendWaitGuard {
    pub(crate) fn from_shared(
        frontend: Arc<std::sync::Mutex<Box<dyn AgentFrontend>>>,
        cleanup: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            _frontend: frontend,
            cleanup: Some(Box::new(cleanup)),
        }
    }
}

impl Drop for FrontendWaitGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

impl AgentExecution {
    pub(crate) fn new(
        handle: AgentHandle,
        backend: Box<dyn ExecutionBackend>,
        stuck_tx: Arc<tokio::sync::broadcast::Sender<StuckEvent>>,
        output_tail: Option<Arc<OutputTail>>,
    ) -> Self {
        Self {
            handle,
            inner: ExecutionState::Running(backend),
            stuck_tx,
            output_tail,
            program_status: None,
            terminal: None,
        }
    }

    /// Shared handle to this execution's rolling output tail, if the runtime
    /// captures one. Cloneable and readable after `wait()` resolves.
    pub fn output_tail(&self) -> Option<Arc<OutputTail>> {
        self.output_tail.clone()
    }

    pub fn handle(&self) -> &AgentHandle {
        &self.handle
    }

    /// Bind the per-execution tracker supplied by a byte-stream bridge.
    pub(crate) fn with_program_status(mut self, tracker: SharedProgramStatusTracker) -> Self {
        self.program_status = Some(tracker);
        self
    }

    /// Snapshot of the agent's effective OSC 7501 report.
    pub fn program_status(&self) -> Option<EffectiveStatus> {
        self.program_status.as_ref()?.lock().ok()?.effective()
    }

    /// The execution's shared tracker, so a consumer that moves the
    /// execution into a wait task can still read its final status.
    pub(crate) fn program_status_tracker(&self) -> Option<SharedProgramStatusTracker> {
        self.program_status.clone()
    }

    /// Whether an accepted report (including clear) arrived this execution.
    pub fn reports_program_status(&self) -> bool {
        self.program_status
            .as_ref()
            .and_then(|t| t.lock().ok())
            .is_some_and(|t| t.reporting())
    }

    /// Relearn protocol support when reusing this container for a new step.
    pub fn reset_program_status(&self) {
        if let Some(tracker) = &self.program_status {
            if let Ok(mut tracker) = tracker.lock() {
                tracker.reset();
            }
        }
    }

    /// Subscribe to stuck/unstuck transitions for this agent's output.
    /// Multiple subscribers are supported (broadcast semantics).
    pub fn subscribe_stuck(&self) -> tokio::sync::broadcast::Receiver<StuckEvent> {
        self.stuck_tx.subscribe()
    }

    /// Return the stuck broadcast sender so external parties (e.g. TUI) can
    /// subscribe independently.
    pub fn stuck_sender(&self) -> Arc<tokio::sync::broadcast::Sender<StuckEvent>> {
        self.stuck_tx.clone()
    }

    /// Block until the agent exits. A runtime MUST release its frontend no
    /// later than when this resolves, when this future is dropped, or when
    /// the execution is dropped. Dropping an in-flight wait requests backend
    /// cancellation on a background thread so blocking host commands cannot
    /// stall a Tokio worker. Dropping an unwaited execution requests
    /// cancellation only from backends that opt in; Docker opts out to keep
    /// its reattach-after-owner-exit behavior when no wait is active. Call
    /// [`Self::detach`] before handing off work that may outlive this owner.
    pub async fn wait(&mut self) -> Result<AgentExitInfo, EngineError> {
        let _status_guard = ProgramStatusEndGuard(self.program_status.clone());
        // Temporarily replace with Detached while we run the future so that the
        // execution is in a safe state if the task is dropped mid-await.
        match std::mem::replace(&mut self.inner, ExecutionState::Detached) {
            ExecutionState::Running(mut backend) => {
                let _frontend_guard = backend.frontend_for_wait();
                let mut cancellation = WaitCancellation(Some(backend.cancel_handle()));
                let terminal = self.terminal.clone();
                let output_tail = self.output_tail.clone();
                let info = tokio::task::spawn_blocking(move || {
                    let info = backend.wait_blocking();
                    // Child exit can precede the bridge's final read even
                    // without a mirrored terminal. Failure classification
                    // must see those bytes, including authentication errors.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    let output_drained = output_tail.is_none_or(|tail| {
                        tail.wait_for_writers(
                            deadline.saturating_duration_since(std::time::Instant::now()),
                        )
                    });
                    if let Some(launch) = terminal {
                        // The child can exit before its last PTY read. Preserve
                        // final output/status before closing the mirror.
                        launch.drain.wait_for_writers(
                            deadline.saturating_duration_since(std::time::Instant::now()),
                        );
                        if let Some(terminal) = launch
                            .handle
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                        {
                            terminal.exit(info.as_ref().map_or(-1, |info| info.exit_code));
                        }
                    }
                    if info.is_ok() && !output_drained {
                        return Err(EngineError::Other(
                            "agent exited but its final output did not drain within two seconds"
                                .into(),
                        ));
                    }
                    info
                })
                .await
                .map_err(|e| EngineError::Other(format!("execution join error: {e}")))?;
                cancellation.0 = None;
                let info = info?;
                self.inner = ExecutionState::Finished(info.clone());
                Ok(info)
            }
            ExecutionState::Finished(info) => {
                self.inner = ExecutionState::Finished(info.clone());
                Ok(info)
            }
            ExecutionState::Detached => Err(EngineError::Other(
                "cannot wait on a detached execution".into(),
            )),
        }
    }

    /// Best-effort cancel the running agent. No-op when already finished
    /// or detached.
    pub fn cancel(&self) -> Result<(), EngineError> {
        match &self.inner {
            ExecutionState::Running(b) => b.cancel(),
            _ => Ok(()),
        }
    }

    /// Extract a standalone cancel handle. Must be called before `wait()`
    /// which moves the backend into a blocking task. Returns `None` when the
    /// execution is not in Running state.
    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        match &self.inner {
            ExecutionState::Running(b) => Some(b.cancel_handle()),
            _ => None,
        }
    }

    /// Attempt to push raw bytes into the running agent's stdin.
    ///
    /// `WorkflowEngine` calls this for `ContinueInCurrentContainer` to inject
    /// the next step's prompt without spawning a new agent. Returns
    /// `Ok(false)` when the backend can't inject (no PTY bridge, already
    /// finished/detached) — the engine will then fall back to launching a
    /// fresh agent.
    /// Injection starts a new workflow step: discard its predecessor's reports
    /// and relearn support before delivering the next prompt. Ordinary input
    /// (including ACP traffic and query replies) uses the bridge's stdin sender.
    /// Validate the container identity before a workflow warning or prompt
    /// is delivered. Unsupported transports fall back without a warning.
    pub fn prepare_workflow_reuse(&self) -> Result<bool, EngineError> {
        match &self.inner {
            ExecutionState::Running(backend) => {
                // Without the next step's plans nothing shows they still
                // match, so an agent that enforces exclusions is not reused.
                if backend.workspace_exclusion_identity().is_some() {
                    return Ok(false);
                }
                backend.prepare_workflow_reuse()
            }
            _ => Ok(false),
        }
    }

    /// [`Self::prepare_workflow_reuse`] for a next step whose resolved
    /// workspace exclusion plans are `incoming` (empty when no rule
    /// applies). The running agent is reused only when it was created with
    /// exactly these plans, the empty set included in either direction, and
    /// its excluded host paths are unchanged. Otherwise this is `Ok(false)`
    /// and the caller launches a fresh agent, so an old container never
    /// outlives a changed rule.
    pub fn prepare_workflow_reuse_with_exclusions(
        &self,
        incoming: &[crate::data::workspace::WorkspaceExclusionPlan],
    ) -> Result<bool, EngineError> {
        match &self.inner {
            ExecutionState::Running(backend) => {
                if backend.workspace_exclusion_identity()
                    != crate::data::workspace::workspace_exclusion_identity(incoming)
                {
                    return Ok(false);
                }
                backend.prepare_workflow_reuse()
            }
            _ => Ok(false),
        }
    }

    /// Identity of the workspace exclusion plans the running agent enforces.
    pub fn workspace_exclusion_identity(&self) -> Option<String> {
        match &self.inner {
            ExecutionState::Running(backend) => backend.workspace_exclusion_identity(),
            _ => None,
        }
    }

    pub fn try_inject_stdin(&self, bytes: &[u8]) -> Result<bool, EngineError> {
        match &self.inner {
            ExecutionState::Running(b) => {
                self.reset_program_status();
                b.try_inject_stdin(bytes)
            }
            _ => Ok(false),
        }
    }

    /// Hand ownership of the running agent back to the caller without
    /// joining. Useful for API background mode.
    ///
    /// The runtime keeps any mounted prompt files until the agent ends, because
    /// the backend owns them rather than this handle.
    pub fn detach(mut self) -> AgentHandle {
        self.inner = ExecutionState::Detached;
        self.handle.clone()
    }
}

/// Report publisher for runtimes without silence/grace detection. This adds
/// no silence policy; the supersede rule stays exclusively in StuckDetector.
pub fn spawn_reported_publisher(
    tracker: SharedProgramStatusTracker,
) -> Arc<tokio::sync::broadcast::Sender<crate::engine::agent_runtime::execution::StuckEvent>> {
    let (tx, _) = tokio::sync::broadcast::channel(16);
    let tx = Arc::new(tx);
    let weak = Arc::downgrade(&tx);
    tokio::spawn(async move {
        let mut gate = crate::engine::agent_runtime::program_status::ReportedGate::new();
        let mut generation = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let Some(tx) = weak.upgrade() else {
                break;
            };
            let (reporting, effective, ended, tracker_generation) = tracker
                .lock()
                .ok()
                .map(|tracker| {
                    (
                        tracker.reporting(),
                        tracker.effective(),
                        tracker.is_ended(),
                        tracker.generation(),
                    )
                })
                .unwrap_or((false, None, false, 0));
            if ended {
                break;
            }
            if generation != tracker_generation {
                generation = tracker_generation;
                gate = crate::engine::agent_runtime::program_status::ReportedGate::new();
            }
            if !reporting {
                gate = crate::engine::agent_runtime::program_status::ReportedGate::new();
                continue;
            }
            if let Some(status) = gate.next(std::time::Instant::now(), effective.as_ref()) {
                let _ =
                    tx.send(crate::engine::agent_runtime::execution::StuckEvent::Reported(status));
            }
        }
    });
    tx
}

struct WaitCancellation(Option<CancelHandle>);

struct ProgramStatusEndGuard(Option<SharedProgramStatusTracker>);

impl Drop for ProgramStatusEndGuard {
    fn drop(&mut self) {
        if let Some(tracker) = &self.0 {
            if let Ok(mut tracker) = tracker.lock() {
                tracker.end_execution();
            }
        }
    }
}

impl Drop for WaitCancellation {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            // Backend cancellation may synchronously invoke a host CLI. Drop
            // can run on a Tokio worker, so never execute it on this thread.
            std::thread::spawn(move || {
                let _ = cancel.cancel();
            });
        }
    }
}

impl Drop for AgentExecution {
    fn drop(&mut self) {
        drop(ProgramStatusEndGuard(self.program_status.clone()));
        if let ExecutionState::Running(backend) = &self.inner {
            if backend.cancel_on_execution_drop() {
                let cancel = backend.cancel_handle();
                std::thread::spawn(move || {
                    let _ = cancel.cancel();
                });
            }
        }
    }
}

/// Carry daemon ownership through a runtime's existing launch plan.
pub(crate) fn with_terminal_launch(
    instance: Box<dyn AgentInstance>,
    launch: crate::engine::agent_runtime::execution::TerminalLaunch,
) -> Box<dyn AgentInstance> {
    Box::new(TerminalInstance { instance, launch })
}
struct TerminalInstance {
    instance: Box<dyn AgentInstance>,
    launch: crate::engine::agent_runtime::execution::TerminalLaunch,
}
impl AgentInstance for TerminalInstance {
    fn handle_preview(&self) -> AgentHandlePreview {
        self.instance.handle_preview()
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.instance.output_redaction()
    }
    fn run_with_frontend(
        self: Box<Self>,
        frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        // Nested command runtimes must share one launch handle. Otherwise the
        // outer wait closes a handle that was never registered, losing exit
        // frames and the outer lease's input grant.
        if frontend
            .terminal_launch()
            .is_some_and(|launch| launch.owner.owner == self.launch.owner.owner)
        {
            return self.instance.run_with_frontend(frontend);
        }
        let config = frontend.program_status_config();
        let mut launch = self.launch;
        launch.automation = frontend.terminal_automation();
        let mut source = frontend
            .terminal_source()
            .or_else(|| launch.owner.source.clone())
            .unwrap_or_else(|| {
                crate::data::execution_event::EventSource::phase(
                    crate::data::execution_event::EventSourcePhase::Main,
                )
                .with_step_attempt(1)
            });
        source.container = Some(self.instance.handle_preview().name);
        launch.owner.source = Some(source);
        let retained_launch = launch.clone();
        let redaction = frontend.output_redaction();
        let mut execution = self
            .instance
            .run_with_frontend(Box::new(ProgramStatusFrontend {
                frontend,
                config,
                terminal: Some(launch),
                redaction,
            }))?;
        execution.terminal = Some(retained_launch);
        Ok(execution)
    }
}

pub(crate) fn with_output_redaction(
    instance: Box<dyn AgentInstance>,
    redaction: crate::engine::auth::redaction::RedactionSet,
) -> Box<dyn AgentInstance> {
    Box::new(RedactedInstance {
        instance,
        redaction,
    })
}
struct RedactedInstance {
    instance: Box<dyn AgentInstance>,
    redaction: crate::engine::auth::redaction::RedactionSet,
}
impl AgentInstance for RedactedInstance {
    fn handle_preview(&self) -> AgentHandlePreview {
        self.instance.handle_preview()
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.redaction.clone()
    }
    fn run_with_frontend(
        self: Box<Self>,
        frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        let config = frontend.program_status_config();
        self.instance
            .run_with_frontend(Box::new(ProgramStatusFrontend {
                frontend,
                config,
                terminal: None,
                redaction: self.redaction,
            }))
    }
}

#[cfg(test)]
mod output_redaction_tests {
    use super::*;

    struct ExitedBeforeOutput(tokio::sync::oneshot::Sender<()>);

    impl ExecutionBackend for ExitedBeforeOutput {
        fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
            let _ = self.0.send(());
            Ok(AgentExitInfo {
                exit_code: 1,
                signal: None,
                started_at: Utc::now(),
                ended_at: Utc::now(),
            })
        }

        fn cancel(&self) -> Result<(), EngineError> {
            Ok(())
        }

        fn cancel_handle(&self) -> CancelHandle {
            CancelHandle::new(|| Ok(()))
        }
    }

    #[tokio::test]
    async fn wait_keeps_the_final_output_before_reporting_a_nonterminal_exit() {
        let tail = Arc::new(OutputTail::with_default_capacity());
        // A registered reader still owns bytes after the child is reaped.
        // Keep it held until the test has observed that wait is pending.
        let writer = tail.writer();
        let (exited, child_exited) = tokio::sync::oneshot::channel();
        let (events, _) = tokio::sync::broadcast::channel(1);
        let mut execution = AgentExecution::new(
            AgentHandle {
                id: "output-before-exit".into(),
                name: "output-before-exit".into(),
                image_tag: "fixture".into(),
                started_at: Utc::now(),
            },
            Box::new(ExitedBeforeOutput(exited)),
            Arc::new(events),
            Some(tail.clone()),
        );
        assert!(execution.terminal.is_none());
        let mut wait = Box::pin(execution.wait());
        tokio::select! {
            result = &mut wait => panic!("exit preceded the held output reader: {result:?}"),
            result = child_exited => result.unwrap(),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut wait)
                .await
                .is_err(),
            "a reaped child must not outrun its registered output reader"
        );
        writer.push_bytes("Not logged in · Please run /login\n".as_bytes());
        drop(writer);
        let info = tokio::time::timeout(std::time::Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.exit_code, 1);
        assert_eq!(tail.snapshot_text(), "Not logged in · Please run /login\n");
    }

    struct Stub;
    impl AgentInstance for Stub {
        fn handle_preview(&self) -> AgentHandlePreview {
            AgentHandlePreview {
                id: "stub".into(),
                name: "stub".into(),
                image: "stub".into(),
            }
        }
        fn run_with_frontend(
            self: Box<Self>,
            _frontend: Box<dyn AgentFrontend>,
        ) -> Result<AgentExecution, EngineError> {
            Err(EngineError::Other("stub".into()))
        }
    }

    /// WI 0070 automation finding 1: side channels (the automation lifecycle
    /// reader) obtain the launch's own redaction set through every wrapper,
    /// not a frontend's empty default.
    #[test]
    fn the_launch_redaction_set_is_reachable_through_instance_wrappers() {
        let set = crate::engine::auth::redaction::RedactionSet::new();
        set.add(crate::data::secret::SecretString::new(
            "launch-secret-value",
        ));
        let instance = with_output_redaction(Box::new(Stub), set);
        let instance = with_output_format(
            instance,
            crate::data::agent_output_format::AgentOutputFormat::ClaudeStreamJson,
        );
        assert_eq!(
            instance
                .output_redaction()
                .redact("x launch-secret-value y"),
            "x *** y"
        );
        assert!(Stub.output_redaction().is_empty());
    }
}
