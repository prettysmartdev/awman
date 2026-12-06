//! The audit launcher the init and ready engines run their Dockerfile audits
//! with: the same policy, credentials and build steps as every other launch.

use super::{build_agent, credentials, BuildRequest, LaunchReports};
use crate::command::commands::launch_policy::{
    AgentPolicyRequest, LaunchModeDecision, LaunchPolicy, ModeRequest,
};
use crate::command::commands::workspace_access::agent_engine_for;
use crate::command::dispatch::Engines;
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::audit::{AuditLauncher, BuiltAudit};
use crate::engine::agent::{AgentImageFrontend, AgentRunOptions};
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
        let access = crate::command::commands::workspace_access::admit_workspace_access(
            options
                .workspace_plan
                .as_ref()
                .map_or(WorkspaceAccess::ReadWrite, |plan| plan.access()),
            options.allow_docker,
            &engines.agent_engine,
        )?;
        // An audit must edit its Dockerfile: it asks for the agent's `auto`
        // mode (a default, so an agent without one runs at its own level and
        // the user is told). It never runs yolo.
        let outcome = LaunchPolicy::for_session(session).resolve_agent_policy(
            AgentPolicyRequest {
                agent,
                plan: false,
                yolo: ModeRequest::default(),
                auto: ModeRequest {
                    value: true,
                    explicit: false,
                },
                workspace_access: access,
                launch: LaunchModeDecision::Stdio,
                non_interactive: options.non_interactive,
                model_requested: options.model.is_some(),
            },
            &engines.agent_engine,
        )?;
        let mut options = options.clone();
        outcome.apply_modes(&mut options);
        let mut reports = frontend;
        for notice in outcome.notices {
            reports.write_message(notice);
        }
        // The engine that enforces the decided access resolves the
        // credentials and builds, as for every launch.
        let launch_engine =
            agent_engine_for(outcome.policy.workspace_access, &engines.agent_engine);
        let credentials = credentials::resolve(engines, &launch_engine, session, agent).await?;
        let facts = super::launch_facts(engines, agent, &options);
        let instance = build_agent(
            engines,
            BuildRequest {
                agent: agent.clone(),
                run_opts: options,
                session: session.clone(),
                launch_engine,
                credentials,
                policy: outcome.policy,
                step: None,
                facts: facts.clone(),
                squad: None,
            },
            &mut reports,
        )
        .await?;
        Ok(BuiltAudit { instance, facts })
    }
}

/// The audit frontend reports messages only. Its facts reach the frontend
/// through `AgentImageFrontend::audit_session`, which pairs them with the
/// agent's terminal once the build succeeded.
impl LaunchReports for &mut dyn AgentImageFrontend {}
