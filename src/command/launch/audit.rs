//! The audit launcher the init and ready engines run their Dockerfile audits
//! with: the same policy, credentials and build steps as every other launch.

use super::{credentials, BuildRequest, LaunchReports};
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
        // The audit agent's definition, resolved once off the executor: its
        // policy, capability check, image and options all come from it.
        let definition = engines
            .agent_engine
            .resolve_definition_off_executor(session, agent)
            .await?;
        // An audit must edit its Dockerfile: it asks for the agent's `auto`
        // mode (a default, so an agent without one runs at its own level and
        // the user is told). It never runs yolo.
        let outcome = LaunchPolicy::resolve_agent_policy_for(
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
                allow_docker: options.allow_docker,
            },
            &definition,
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
        crate::command::commands::aw_manifest_trust::unattended(
            &launch_engine,
            session,
            agent,
            &mut options,
        )?;
        let credentials =
            credentials::resolve(engines, &launch_engine, session, agent, &definition).await?;
        let recovery_authority =
            super::RecoveryAuthority::for_session(session, options.non_interactive);
        // The audit frontend pairs the returned facts with the terminal at
        // audit_session, so defer publication until that handover.
        let (instance, facts) = super::build::build_unreported::<EngineError, _>(
            engines,
            BuildRequest {
                agent: agent.clone(),
                definition,
                run_opts: options,
                session: session.clone(),
                launch_engine,
                credentials,
                policy: outcome.policy,
                step: None,
                window_step: None,
                identity: None,
                host_settings: Default::default(),
                recovery: super::RecoveryContext {
                    command: &[],
                    named_agent: false,
                    authority: recovery_authority,
                },
            },
            |_, _| Ok(()),
            None,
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
