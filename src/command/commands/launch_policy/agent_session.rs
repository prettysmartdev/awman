//! Shared container-agent launch and wait services for creation and editing.

use tokio_util::sync::CancellationToken;

use super::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::LaunchReportFrontend;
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
    pub credentials: Option<AgentCredentials>,
}

#[derive(Debug)]
pub enum AgentSessionError {
    /// Nothing ran; callers can discard unused drafts.
    Launch(CommandError),
    /// The agent ran; callers must still validate and save edits.
    Wait(EngineError),
}

pub fn build_instance(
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
    } = request;
    // Helper commands launch real executions too: retain the same source
    // identity guard, session environment and credential delivery as chat,
    // workflow steps and audits. Preview option bags do not carry that guard.
    let empty_credentials = AgentCredentials::default();
    let built = engines.agent_engine.resolve_agent_options(
        session,
        agent,
        run_opts,
        credentials.as_ref().unwrap_or(&empty_credentials),
    );
    let options = match built {
        Ok(o) => o,
        Err(e) => {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: failed to build agent options: {e}"),
            });
            return Err(CommandError::from(e));
        }
    };
    // The build step every launch shares: notices, the read-only report, the
    // build, then the facts of what was built.
    crate::command::launch::build_agent(
        engines,
        crate::command::launch::BuildRequest {
            agent,
            run_opts,
            resolved: options,
            policy: None,
            access: run_opts
                .workspace_plan
                .as_ref()
                .map_or(crate::data::workspace::WorkspaceAccess::ReadWrite, |plan| {
                    plan.access()
                }),
            step: None,
            facts: crate::data::launch_metadata::LaunchFacts::agent(
                (*agent).clone(),
                run_opts.model.clone(),
            )
            .on_runtime(engines.runtime.runtime_kind())
            .via(run_opts.launch_mode),
            squad: None,
        },
        frontend,
    )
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

pub fn resolve_credentials(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
    label: &str,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<AgentCredentials, CommandError> {
    // The credentials step every launch shares (refreshed near expiry).
    let resolved = crate::command::launch::credentials::launch_credentials(
        engines,
        &engines.agent_engine,
        session,
        None,
        agent,
    )
    .map_err(|e| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: failed to resolve agent auth: {e}"),
        });
        CommandError::from(e)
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
    if let Err(error) = engines.require_container_runtime() {
        return Err(launch_failed(frontend, error.into()));
    }
    if let Err(error) =
        crate::command::launch::ensure_image(engines, session, request.agent, frontend).await
    {
        return Err(launch_failed(frontend, error));
    }
    let instance =
        build_instance(engines, session, &request, frontend).map_err(AgentSessionError::Launch)?;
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
    outcome
        .exit
        .map(|mut exit| {
            if outcome.cancelled && exit.exit_code == 0 {
                exit.exit_code = crate::data::command_status::CANCELLED_EXIT_CODE;
            }
            exit
        })
        .map_err(AgentSessionError::Wait)
}
