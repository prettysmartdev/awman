//! `AgentSetupFrontend` — Layer 2 lifecycle decision: download / build the
//! requested agent, fall back to default, or abort.

use crate::command::error::CommandError;
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::session::AgentName;
use crate::data::step_status::StepStatus;
use crate::engine::agent_runtime::frontend::AgentFrontend;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSetupDecision {
    Setup,
    FallbackToDefault,
    Abort,
}

pub trait AgentSetupFrontend: UserMessageSink + Send + Sync {
    fn ask_agent_setup(
        &mut self,
        requested: &AgentName,
        default: &AgentName,
        default_available: bool,
        image_only: bool,
    ) -> Result<AgentSetupDecision, CommandError>;

    fn record_fallback(&mut self, requested: &AgentName, fallback: &AgentName);
}

/// Marker trait implemented by every per-command frontend that needs to
/// hand a `AgentFrontend` down to Layer-1 engines. Lets the
/// `AgentFrontendAdapter` below stay generic without each per-command frontend
/// trait having to be its own bound.
pub trait HasAgentFrontend: UserMessageSink + Send {
    fn container_frontend(&mut self) -> Box<dyn AgentFrontend>;

    /// Like `container_frontend`, but the returned frontend is allowed to
    /// surrender its byte-stream I/O channels to the engine for direct PTY
    /// bridging via `AgentFrontend::take_io`.
    ///
    /// Commands that intend to launch an *interactive* PTY container (chat,
    /// exec prompt) call this variant so the container's PTY is wired
    /// to the frontend's renderer instead of inheriting host stdio.
    /// Build/pull/probe paths keep using `container_frontend` so the io stays
    /// reserved for the actual interactive launch.
    ///
    /// Default impl falls back to `container_frontend` — appropriate for CLI
    /// frontends that already inherit a real host terminal.
    fn container_frontend_for_pty(&mut self) -> Box<dyn AgentFrontend> {
        self.container_frontend()
    }
}

/// Adapter that wraps any per-command frontend implementing
/// [`HasAgentFrontend`] and exposes the engine's `AgentFrontend` trait.
/// Used by `chat`, `exec prompt`, etc. to call `AgentEngine::ensure_available`
/// without each per-command frontend trait having to implement
/// `report_step_status` itself.
pub struct AgentFrontendAdapter<'a, F: ?Sized + HasAgentFrontend> {
    inner: &'a mut F,
}

impl<'a, F: ?Sized + HasAgentFrontend> AgentFrontendAdapter<'a, F> {
    pub fn new(inner: &'a mut F) -> Self {
        Self { inner }
    }
}

impl<F: ?Sized + HasAgentFrontend> UserMessageSink for AgentFrontendAdapter<'_, F> {
    fn write_message(&mut self, msg: UserMessage) {
        self.inner.write_message(msg);
    }
    fn replay_queued(&mut self) {
        self.inner.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.inner.report_image_stale(warning);
    }
}

impl<F: ?Sized + HasAgentFrontend> crate::engine::agent::AgentImageFrontend
    for AgentFrontendAdapter<'_, F>
{
    fn report_step_status(
        &mut self,
        step: &crate::data::setup_step::SetupStep,
        status: StepStatus,
    ) {
        let level = match &status {
            StepStatus::Failed(_) => crate::data::message::MessageLevel::Error,
            StepStatus::Warn(_) => crate::data::message::MessageLevel::Warning,
            _ => crate::data::message::MessageLevel::Info,
        };
        let text = match status {
            StepStatus::Failed(msg) => format!("{step}: failed — {msg}"),
            StepStatus::Warn(msg) => format!("{step}: {msg}"),
            StepStatus::Done => format!("{step}: done"),
            StepStatus::Running => format!("{step}: running"),
            StepStatus::Skipped => format!("{step}: skipped"),
            StepStatus::Pending => format!("{step}: pending"),
        };
        self.inner.write_message(UserMessage { level, text });
    }

    fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
        self.inner.container_frontend()
    }

    /// This adapter prepares a launch's image and never runs an audit; it
    /// holds no terminal, so one would stream like build output.
    fn audit_session(
        &mut self,
        _: crate::data::launch_metadata::LaunchFacts,
    ) -> crate::engine::agent::AuditSession<'_> {
        crate::engine::agent::AuditSession::detached(self.inner.container_frontend(), self)
    }
}

/// The surface every command that launches an agent needs from its frontend.
///
/// `chat`, `exec prompt`, `exec workflow` and `new spec` each declared the same
/// mount-scope / agent-setup / agent-auth / container-frontend bounds plus
/// their own copy of `set_pty_active` and `set_stuck_sender`. This trait is
/// that shared surface, declared once (F-35).
pub trait AgentLaunchFrontend:
    crate::command::commands::mount_scope::MountScopeFrontend
    + AgentSetupFrontend
    + crate::command::commands::agent_auth::AgentAuthFrontend
    + HasAgentFrontend
    + crate::command::commands::agent_trust::AgentTrustFrontend
{
    /// Inform the frontend that host stdio is now owned by a running
    /// container (`true`) or has been released (`false`).
    ///
    /// **Required, with no default.** The two frontends that previously took
    /// the no-op default — `NewSpecFrontend` and
    /// the `exec prompt` frontend — were the CLI and API, and both already
    /// had a real implementation through their `chat` / `exec workflow` impls;
    /// the default only ever hid the fact that the same type answered the same
    /// question two different ways depending on which command was running. A
    /// frontend that genuinely has nothing to gate writes an empty body and
    /// says so there, which is visible in review; a silent default is not.
    fn set_pty_active(&mut self, active: bool);

    /// Hand this launch's agent I/O to a single agent: the terminal for an
    /// interactive session, the frontend's headless pipes otherwise. Each
    /// frontend decides which inside `container_frontend_for_pty`, from the
    /// interaction it was built for; callers never choose a different I/O
    /// path. Refresh audits and prompted sessions use the same path.
    fn begin_agent_session(&mut self) -> Box<dyn AgentFrontend> {
        self.set_pty_active(true);
        self.container_frontend_for_pty()
    }

    /// Called after output has drained, including on launch or wait failure.
    fn finish_agent_session(&mut self, _exit_code: i32) {
        self.set_pty_active(false);
        self.replay_queued();
    }

    /// Where an automation execution launched through this frontend is
    /// hosted (WI 0070). Frontends that run commands in the invoking
    /// process keep the default, an intentional foreground run that records
    /// itself in the shared data-home store. A daemon-hosted frontend
    /// returns its command's shared host, or an error when that host cannot
    /// be bound; a storage failure is never reported as `Foreground`.
    fn automation_host(
        &self,
    ) -> Result<crate::command::automation::launch::AutomationHosting, CommandError> {
        Ok(crate::command::automation::launch::AutomationHosting::Foreground)
    }

    /// Wait for a relayed command's stdout and stderr readers before releasing
    /// the status text queued while the agent owned the terminal.
    fn wait_output_drained(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    /// Called after the agent container launches. The sender is the broadcast
    /// channel from the container's status detector, carrying both silence
    /// warnings and OSC 7501 reports. The instance frontend attaches it to the
    /// container feed so tabs and container windows can display agent status.
    /// Frontends without a status display may use the no-op default.
    fn set_stuck_sender(
        &mut self,
        _sender: std::sync::Arc<
            tokio::sync::broadcast::Sender<crate::engine::agent_runtime::StuckEvent>,
        >,
    ) {
    }
}

/// The one warning every cancellation path shows as it stops the agent.
pub(crate) fn cancelled_message(label: &str) -> UserMessage {
    UserMessage {
        level: crate::data::message::MessageLevel::Warning,
        text: format!("{label}: cancelled; stopping the agent"),
    }
}

/// The one warning every cancellation path shows when stopping failed.
pub(crate) fn stop_failed_message(
    label: &str,
    error: &crate::engine::error::EngineError,
) -> UserMessage {
    UserMessage {
        level: crate::data::message::MessageLevel::Warning,
        text: format!("{label}: stopping the cancelled agent failed: {error}"),
    }
}

/// Adapt the command frontend to the engine's shared stdio lifecycle. The
/// start hook lets commands retain worktrees only after an actual launch.
pub(crate) struct LaunchSessionFrontend<'a, F: ?Sized, Started> {
    pub frontend: &'a mut F,
    pub label: &'a str,
    pub on_started: Started,
}

impl<F, Started> crate::engine::agent_runtime::session::SessionFrontend
    for LaunchSessionFrontend<'_, F, Started>
where
    F: AgentLaunchFrontend + ?Sized,
    Started: FnMut() + Send,
{
    fn started(&mut self, execution: &crate::engine::agent_runtime::AgentExecution) {
        (self.on_started)();
        self.frontend.set_stuck_sender(execution.stuck_sender());
    }

    fn cancelled(&mut self) {
        self.frontend.write_message(cancelled_message(self.label));
    }

    fn stop_failed(&mut self, error: &crate::engine::error::EngineError) {
        self.frontend
            .write_message(stop_failed_message(self.label, error));
    }

    fn drain_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.frontend.wait_output_drained()
    }

    fn finished(&mut self, exit_code: i32) {
        self.frontend.finish_agent_session(exit_code);
    }
}

/// An audit that takes the frontend's agent terminal like every stdio launch,
/// through the same session lifecycle.
pub(crate) fn terminal_audit_session<F: AgentLaunchFrontend + Send>(
    frontend: &mut F,
) -> crate::engine::agent::AuditSession<'_> {
    crate::engine::agent::AuditSession {
        io: frontend.begin_agent_session(),
        lifecycle: Box::new(LaunchSessionFrontend {
            frontend,
            label: "audit",
            on_started: || {},
        }),
    }
}

/// An agent frontend that binds no I/O and reports nothing.
///
/// For frontends that satisfy [`AgentLaunchFrontend`] only to be dispatchable
/// and never actually launch a container — the `new`/`edit` test fakes, for
/// instance. Anything that really runs an agent must hand back a real sink.
pub struct NullAgentFrontend;

impl UserMessageSink for NullAgentFrontend {
    fn write_message(&mut self, _msg: UserMessage) {}
    fn replay_queued(&mut self) {}
}

#[async_trait::async_trait]
impl AgentFrontend for NullAgentFrontend {
    fn report_status(&mut self, _status: crate::engine::agent_runtime::frontend::AgentStatus) {}
    fn report_progress(
        &mut self,
        _progress: crate::engine::agent_runtime::frontend::AgentProgress,
    ) {
    }
    fn take_io(&mut self) -> crate::engine::agent_runtime::frontend::AgentIo {
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        crate::engine::agent_runtime::frontend::AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        }
    }
}
