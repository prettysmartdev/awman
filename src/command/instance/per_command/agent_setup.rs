//! `AgentSetupFrontend` and `HasAgentFrontend` impls for the TUI.

use crate::command::commands::agent_setup::{
    AgentLaunchFrontend, AgentSetupDecision, AgentSetupFrontend, HasAgentFrontend,
};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::dialog::{AgentSetupState, DialogRequest, DialogResponse};
use crate::data::message::UserMessageSink;
use crate::data::session::AgentName;
use crate::engine::agent_runtime::frontend::AgentFrontend;

impl AgentSetupFrontend for InstanceCommandFrontend {
    fn ask_agent_setup(
        &mut self,
        requested: &AgentName,
        default: &AgentName,
        default_available: bool,
        image_only: bool,
    ) -> Result<AgentSetupDecision, CommandError> {
        if let Some(defaults) = self.cli_defaults() {
            return Ok(defaults.agent_setup(default_available));
        }
        let has_fallback = default_available && default.as_str() != requested.as_str();
        let response = self.ask_dialog(DialogRequest::AgentSetup(AgentSetupState {
            agent_name: requested.as_str().to_string(),
            image_only,
            has_fallback,
            fallback_name: if has_fallback {
                Some(default.as_str().to_string())
            } else {
                None
            },
        }))?;
        Ok(match response {
            DialogResponse::Char('y') | DialogResponse::Yes => AgentSetupDecision::Setup,
            DialogResponse::Char('f') if default_available => AgentSetupDecision::FallbackToDefault,
            _ => AgentSetupDecision::Abort,
        })
    }

    fn record_fallback(&mut self, _requested: &AgentName, fallback: &AgentName) {
        self.messages
            .info(format!("Falling back to agent {}", fallback.as_str()));
    }
}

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
            let inner = Box::new(super::InstanceContainerProxy::with_io(
                self.status_log.clone(),
                io,
                (!self.parallel_group_active).then(|| self.container.clone()),
            ));
            crate::command::worker::events::recording_frontend(inner, self.worker_events.clone())
        })();
        crate::engine::agent_runtime::frontend::with_stuck_timeout(inner, self.agent_stuck_timeout)
    }

    fn report_launch(&mut self, facts: crate::data::launch_metadata::LaunchFacts) {
        self.publish_launch(facts);
    }
}

/// One `AgentImageFrontend` for the TUI: `ReadyFrontend` and `InitFrontend`
/// both extend it (F-33), and both reported image-setup steps identically
/// before the merge.
impl crate::engine::agent::AgentImageFrontend for InstanceCommandFrontend {
    fn audit_frontend(
        &mut self,
        facts: crate::data::launch_metadata::LaunchFacts,
        interactive: bool,
    ) -> Box<dyn AgentFrontend> {
        if interactive && !self.is_headless_cli() {
            self.report_launch(facts);
        }
        self.begin_agent_session()
    }

    fn audit_started(
        &mut self,
        execution: &crate::engine::agent_runtime::execution::AgentExecution,
    ) {
        self.set_stuck_sender(execution.stuck_sender());
    }

    fn audit_finished(&mut self, exit_code: i32) {
        self.finish_agent_session(exit_code);
    }

    fn drain_audit_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.wait_output_drained()
    }

    fn audit_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        Some(self.command_cancel.clone())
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
