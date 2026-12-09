//! `AgentImageFrontend` trait — defined by Layer 1, implemented by Layer 3.
//!
//! Not to be confused with the cross-paradigm runtime frontend trait
//! `crate::engine::agent_runtime::frontend::AgentFrontend` (referenced here
//! by qualified path): this trait reports agent *image setup* progress and
//! hands the engine a runtime frontend, while the runtime frontend binds a
//! running agent's I/O.
//!
//! `ReadyFrontend` and `InitFrontend` extend this trait, so a frontend that
//! drives `awman ready` or `awman init` declares these two methods once.

use crate::data::launch_metadata::LaunchFacts;
use crate::data::message::UserMessageSink;
use crate::data::setup_step::SetupStep;
use crate::data::step_status::StepStatus;
use crate::engine::agent_runtime::frontend::AgentFrontend;
use crate::engine::agent_runtime::session::SessionFrontend;

/// Frontend trait the engine uses to report agent setup progress.
pub trait AgentImageFrontend: UserMessageSink + Send {
    /// Report a step's status.
    ///
    /// `step` was a free-form `&str` key until WI 0114 F-45; it is now the
    /// closed [`SetupStep`] set, whose `Display` reproduces those exact
    /// strings. A frontend that only wants the label writes
    /// `step.to_string()`.
    fn report_step_status(&mut self, step: &SetupStep, status: StepStatus);

    /// The engine is about to build/run a container. Returns the runtime
    /// frontend for streaming build output.
    fn container_frontend(&mut self) -> Box<dyn AgentFrontend>;

    /// Bind an audit agent's I/O and lifecycle, as an ordinary agent session
    /// binds them: the frontend decides terminal versus piped I/O from the
    /// interaction it was built for, as `begin_agent_session` does, and
    /// returns the lifecycle that releases it. Build progress never takes the
    /// terminal. No default: a wrapper must forward it, and a frontend with
    /// no terminal says so with [`AuditSession::detached`].
    fn audit_session(&mut self, facts: LaunchFacts) -> AuditSession<'_>;
}

/// An audit agent's I/O and the lifecycle the shared session runner drives
/// around it (`agent_runtime::session::run`): start, cancellation, output
/// drain and finish, exactly as for every other stdio launch.
pub struct AuditSession<'a> {
    pub io: Box<dyn AgentFrontend>,
    pub lifecycle: Box<dyn SessionFrontend + 'a>,
}

impl<'a> AuditSession<'a> {
    /// An audit with no terminal to take or give back: its output streams
    /// into `io` (build-output style) and the only lifecycle report is a
    /// failed stop, written to `messages`.
    pub fn detached(
        io: Box<dyn AgentFrontend>,
        messages: &'a mut (dyn UserMessageSink + Send),
    ) -> Self {
        Self {
            io,
            lifecycle: Box::new(Detached(messages)),
        }
    }
}

struct Detached<'a>(&'a mut (dyn UserMessageSink + Send));

impl SessionFrontend for Detached<'_> {
    fn started(&mut self, _: &crate::engine::agent_runtime::AgentExecution) {}

    fn stop_failed(&mut self, error: &crate::engine::error::EngineError) {
        self.0.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Warning,
            text: format!("audit: stopping the cancelled agent failed: {error}"),
        });
    }

    fn drain_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    fn finished(&mut self, _: i32) {}
}
