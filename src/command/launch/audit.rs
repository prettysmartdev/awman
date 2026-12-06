//! The audit launcher the init and ready engines run their Dockerfile audits
//! with: the same policy, credentials and build steps as every other launch.

use super::{build_agent, credentials, BuildRequest, LaunchReports};
use crate::command::commands::launch_policy::{
    AgentPolicyRequest, LaunchModeDecision, LaunchPolicy, ModeRequest,
};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::launch_metadata::LaunchFacts;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::audit::{AuditLauncher, BuiltAudit};
use crate::engine::agent::{AgentImageFrontend, AgentRunOptions};
use crate::engine::container::options::{AutoMode, YoloMode};
use crate::engine::error::EngineError;

/// [`AuditLauncher`] over the invocation's engines.
pub(crate) struct CommandAuditLauncher {
    engines: Engines,
}

impl CommandAuditLauncher {
    pub(crate) fn shared(engines: Engines) -> std::sync::Arc<dyn AuditLauncher> {
        std::sync::Arc::new(Self { engines })
    }
}

#[async_trait::async_trait]
impl AuditLauncher for CommandAuditLauncher {
    async fn build(
        &self,
        session: &Session,
        agent: &AgentName,
        options: &AgentRunOptions,
        frontend: &mut dyn AgentImageFrontend,
    ) -> Result<BuiltAudit, EngineError> {
        let engines = &self.engines;
        let access = options
            .workspace_plan
            .as_ref()
            .map_or(WorkspaceAccess::ReadWrite, |plan| plan.access());
        // An audit must edit its Dockerfile: it asks for the agent's `auto`
        // mode (a default, so an agent without one runs at its own level and
        // the user is told). It never runs yolo.
        let outcome = LaunchPolicy::for_session(session)
            .resolve_agent_policy(
                AgentPolicyRequest {
                    agent,
                    plan: false,
                    yolo: ModeRequest::default(),
                    auto: ModeRequest {
                        value: true,
                        explicit: false,
                    },
                    requested_access: access,
                    launch: LaunchModeDecision::Stdio,
                    allow_docker: options.allow_docker,
                    non_interactive: options.non_interactive,
                    model_requested: options.model.is_some(),
                },
                &engines.agent_engine,
            )
            .map_err(|error| match error {
                CommandError::Engine(error) => error,
                other => EngineError::Other(other.to_string()),
            })?;
        let mut reports = Reports(frontend);
        for notice in outcome.notices {
            reports.write_message(notice);
        }
        let mut options = options.clone();
        options.yolo = outcome.yolo.then_some(YoloMode::Enabled);
        options.auto = outcome.auto.then_some(AutoMode::Enabled);
        // Resolving may refresh a near-expiry credential on the host: a
        // blocking step, kept off the async executor.
        let resolved_credentials = {
            let (engines, session, plan, agent) = (
                engines.clone(),
                session.clone(),
                options.workspace_plan.clone(),
                agent.clone(),
            );
            tokio::task::spawn_blocking(move || {
                credentials::launch_credentials(
                    &engines,
                    &engines.agent_engine,
                    &session,
                    plan.as_deref(),
                    &agent,
                )
            })
            .await
            .map_err(|error| EngineError::Other(format!("the credential task failed: {error}")))??
        };
        if let Some(warning) = resolved_credentials.warning {
            reports.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("audit: {warning}"),
            });
        }
        let facts = LaunchFacts::agent(agent.clone(), options.model.clone())
            .on_runtime(engines.runtime.runtime_kind())
            .via(options.launch_mode);
        let instance = build_agent(
            engines,
            BuildRequest {
                agent,
                run_opts: &options,
                session,
                launch_engine: &engines.agent_engine,
                credentials: &resolved_credentials.credentials,
                policy: Some(&outcome.policy),
                access,
                step: None,
                facts: facts.clone(),
                squad: None,
            },
            &mut reports,
        )?;
        Ok(BuiltAudit { instance, facts })
    }
}

/// The audit frontend's message sink. Its facts reach the frontend through
/// `AgentImageFrontend::audit_frontend`, which pairs them with the agent's
/// terminal once the build succeeded.
struct Reports<'a>(&'a mut dyn AgentImageFrontend);

impl UserMessageSink for Reports<'_> {
    fn write_message(&mut self, message: UserMessage) {
        self.0.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.0.replay_queued();
    }
}

impl LaunchReports for Reports<'_> {}

/// Run `work` (an init or setup run that may launch an audit), cancelling
/// `cancel` on Ctrl-C and then still waiting for `work`, which stops and
/// removes its audit agent before it returns.
pub(crate) async fn cancel_on_ctrl_c<F: std::future::Future>(
    cancel: &tokio_util::sync::CancellationToken,
    work: F,
) -> F::Output {
    tokio::pin!(work);
    tokio::select! {
        output = &mut work => output,
        _ = tokio::signal::ctrl_c() => {
            cancel.cancel();
            work.await
        }
    }
}
