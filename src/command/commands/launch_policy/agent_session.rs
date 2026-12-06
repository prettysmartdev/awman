//! Shared container-agent launch and wait services for creation and editing.

use tokio_util::sync::CancellationToken;

use super::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::LaunchReportFrontend;
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::{AgentName, Session};
use crate::engine::agent::AgentRunOptions;
use crate::engine::agent_runtime::{AgentExitInfo, AgentInstance};
use crate::engine::auth::AgentCredentials;
use crate::engine::error::EngineError;

pub struct AgentSessionRequest<'a> {
    pub label: &'a str,
    pub agent: &'a AgentName,
    /// The caller supplies the prompt, overlays and mode flags.
    pub run_opts: AgentRunOptions,
    pub credentials: AgentCredentials,
    /// The policy step's decision (`PreparedAuthoring::policy`).
    pub policy: ResolvedAgentPolicy,
}

#[derive(Debug)]
pub enum AgentSessionError {
    /// Nothing ran; callers can discard unused drafts.
    Launch(CommandError),
    /// The agent ran; callers must still validate and save edits.
    Wait(EngineError),
}

pub async fn build_instance(
    engines: &Engines,
    session: &Session,
    request: &AgentSessionRequest<'_>,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<Box<dyn AgentInstance>, CommandError> {
    let AgentSessionRequest {
        label,
        agent,
        run_opts,
        credentials,
        policy,
    } = request;
    // The build step every launch shares (the same source identity guard,
    // session environment and credential delivery as chat, workflow steps
    // and audits): notices, the read-only report, the build, then the facts
    // of what was built.
    crate::command::launch::build_agent(
        engines,
        crate::command::launch::BuildRequest {
            agent: (*agent).clone(),
            run_opts: run_opts.clone(),
            session: session.clone(),
            // The engine that enforces the access the policy step decided.
            launch_engine: crate::command::commands::workspace_access::agent_engine_for(
                policy.workspace_access,
                &engines.agent_engine,
            ),
            credentials: credentials.clone(),
            policy: *policy,
            step: None,
            facts: crate::command::launch::launch_facts(engines, agent, run_opts),
            squad: None,
        },
        frontend,
    )
    .await
    .map_err(|e| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: failed to build container instance: {e}"),
        });
        CommandError::from(e)
    })
}

pub fn resolve_agent(
    session: &Session,
    flag: &Option<String>,
    label: &str,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<AgentName, CommandError> {
    LaunchPolicy::for_session(session)
        .resolve_agent(flag)
        .inspect_err(|e| {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: failed to resolve agent: {e}"),
            });
        })
}

pub async fn resolve_credentials(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
    label: &str,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<AgentCredentials, CommandError> {
    // The credentials step every launch shares (refreshed near expiry).
    let resolved = crate::command::launch::credentials::launch_credentials_async(
        engines,
        &engines.agent_engine,
        session,
        None,
        agent,
    )
    .await
    .inspect_err(|e| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: failed to resolve agent auth: {e}"),
        });
    })?;
    if let Some(warning) = resolved.warning {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: format!("{label}: {warning}"),
        });
    }
    Ok(resolved.credentials)
}

/// Launch an agent, own its selected I/O until waiting and draining complete,
/// and propagate cancellation through the shared session lifecycle. A wait
/// error is distinct from a launch failure. The image is made ready first,
/// exactly as for chat (design.md "Agent launch pipeline").
pub async fn run_agent_session(
    engines: &Engines,
    session: &Session,
    request: AgentSessionRequest<'_>,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<AgentExitInfo, AgentSessionError> {
    let label = request.label;
    let launch_failed = |frontend: &mut dyn LaunchReportFrontend, error: CommandError| {
        if !matches!(error, CommandError::Aborted) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: failed to launch the agent: {error}"),
            });
        }
        AgentSessionError::Launch(error)
    };
    if cancel.is_cancelled() {
        return Err(AgentSessionError::Launch(CommandError::Aborted));
    }
    if let Err(error) =
        crate::command::launch::ensure_image(engines, session, request.agent, frontend).await
    {
        return Err(launch_failed(frontend, error));
    }
    let instance = build_instance(engines, session, &request, frontend)
        .await
        .map_err(AgentSessionError::Launch)?;
    if cancel.is_cancelled() {
        return Err(AgentSessionError::Launch(CommandError::Aborted));
    }
    frontend.write_message(crate::command::launch::launching_message(engines));
    let io = frontend.begin_agent_session();
    let outcome = crate::engine::agent_runtime::session::run(
        instance,
        engines.runtime.clone(),
        io,
        cancel.cancelled(),
        &mut crate::command::commands::agent_setup::LaunchSessionFrontend {
            frontend: &mut *frontend,
            label,
            on_started: || {},
        },
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => return Err(launch_failed(frontend, error.into())),
    };
    let exit_code =
        crate::engine::agent_runtime::session::session_exit_code(&outcome.exit, outcome.cancelled);
    outcome
        .exit
        .map(|exit| AgentExitInfo { exit_code, ..exit })
        .map_err(AgentSessionError::Wait)
}
