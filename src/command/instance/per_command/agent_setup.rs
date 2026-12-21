//! `HasAgentFrontend` and `AgentLaunchFrontend` impls for the TUI.

use crate::command::commands::agent_setup::HasAgentFrontend;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::message::UserMessageSink;
use crate::engine::agent_runtime::frontend::AgentFrontend;

impl HasAgentFrontend for InstanceCommandFrontend {
    fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
        let inner = (|| {
            if self.is_cli() {
                let mut io = self.command_bytes.pipe(self.wake.clone());
                if self.parsed.args.flag_bool("json") == Some(true) {
                    io.stdout = io.stderr.clone();
                }
                return crate::command::worker::events::recording_frontend(
                    Box::new(super::InstanceContainerProxy::with_io(
                        self.status_log.clone(),
                        io,
                        None,
                    )),
                    self.worker_events.clone(),
                );
            }
            crate::command::worker::events::recording_frontend(
                Box::new(super::InstanceContainerProxy::new(self.status_log.clone())),
                self.worker_events.clone(),
            )
        })();
        crate::engine::agent_runtime::frontend::with_stuck_timeout(inner, self.agent_stuck_timeout)
    }

    fn container_frontend_for_pty(&mut self) -> Box<dyn AgentFrontend> {
        let inner = (|| {
            if self.is_headless_cli() {
                return HasAgentFrontend::container_frontend(self);
            }
            // Hand the PTY-bridge channels to the engine so the container's PTY
            // master is wired directly to the TUI's vt100 parser. After this the
            // engine drives all stdout/stdin/resize traffic; the InstanceCommandFrontend
            // continues to be used for status messages and dialog prompts.
            let io = self.take_launch_io();
            let mut inner = Box::new(super::InstanceContainerProxy::with_io(
                self.status_log.clone(),
                io,
                (!self.parallel_group_active).then(|| self.container.clone()),
            ));
            inner.output_log = self.logs.as_ref().map(|l| l.launch.clone());
            crate::command::worker::events::recording_frontend(inner, self.worker_events.clone())
        })();
        crate::engine::agent_runtime::frontend::with_stuck_timeout(inner, self.agent_stuck_timeout)
    }
}

/// One `AgentImageFrontend` for the TUI: `ReadyFrontend` and `InitFrontend`
/// both extend it (F-33), and both reported image-setup steps identically
/// before the merge.
impl crate::engine::agent::AgentImageFrontend for InstanceCommandFrontend {
    /// The audit is described in the container window and takes the tab's
    /// terminal like every stdio launch, through the same session lifecycle.
    fn audit_session(
        &mut self,
        facts: crate::data::launch_metadata::LaunchFacts,
    ) -> crate::engine::agent::AuditSession<'_> {
        if !self.is_headless_cli() {
            crate::command::launch::LaunchReports::report_launch(self, facts);
        }
        crate::command::commands::agent_setup::terminal_audit_session(self)
    }

    fn report_step_status(
        &mut self,
        step: &crate::data::setup_step::SetupStep,
        status: crate::data::step_status::StepStatus,
    ) {
        self.messages.info(format!("  {step}: {status:?}"));
    }

    fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
        if self.is_cli() {
            return HasAgentFrontend::container_frontend(self);
        }
        Box::new(super::InstanceContainerProxy::new(self.status_log.clone()))
    }
}

/// One `AgentLaunchFrontend` for the TUI: `chat`, `exec prompt`,
/// `exec workflow` and `new spec` all shared these two methods with identical
/// bodies before F-35.
impl crate::command::commands::agent_setup::AgentLaunchFrontend for InstanceCommandFrontend {
    /// An instance command runs in the engine process that serves its tab:
    /// an intentional foreground run, recorded in the shared data-home store.
    fn automation_host(
        &self,
    ) -> Result<
        crate::command::automation::launch::AutomationHosting,
        crate::command::error::CommandError,
    > {
        Ok(crate::command::automation::launch::AutomationHosting::Foreground)
    }

    fn finish_agent_session(&mut self, exit_code: i32) {
        self.set_pty_active(false);
        self.container.exited(exit_code);
        self.replay_queued();
    }

    fn set_pty_active(&mut self, active: bool) {
        self.pty_active = active;
        if self.is_cli() {
            if active {
                self.command_bytes.started();
            } else {
                self.command_bytes.ended();
            }
        }
    }

    fn wait_output_drained(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.command_bytes.wait_drained())
    }

    fn set_stuck_sender(
        &mut self,
        sender: std::sync::Arc<
            tokio::sync::broadcast::Sender<crate::engine::agent_runtime::StuckEvent>,
        >,
    ) {
        self.container
            .attach_engine(crate::engine::workflow::frontend::EngineHandles::stuck(
                sender,
            ));
    }
}
