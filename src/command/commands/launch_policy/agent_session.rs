//! Shared container-agent launch and wait services for creation and editing.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::LaunchReportFrontend;
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::config::overlays::ContextOverlaySpec;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::AgentRunOptions;
use crate::engine::agent_runtime::{AgentExitInfo, AgentInstance};
use crate::engine::auth::AgentCredentials;
use crate::engine::error::EngineError;
use crate::engine::overlay::ContextOverlay;

pub struct AgentSessionRequest<'a> {
    pub label: &'a str,
    pub agent: &'a AgentName,
    /// The caller supplies the prompt, overlays, mode flags and (in a named
    /// project) the admitted plan.
    pub run_opts: AgentRunOptions,
    /// The policy step's decision (`PreparedAuthoring::policy`).
    pub policy: ResolvedAgentPolicy,
    /// The definition the policy step judged (`PreparedAuthoring::definition`):
    /// the image and the build come from it, never a second resolution.
    pub definition: crate::engine::agent::ResolvedAgent,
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
    credentials: AgentCredentials,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<Box<dyn AgentInstance>, CommandError> {
    // The build step every launch shares (the same source identity guard,
    // session environment and credential delivery as chat, workflow steps
    // and audits): notices, the read-only report, the build, then the facts
    // of what was built.
    crate::command::launch::build_agent(
        engines,
        build_request(engines, session, request, credentials),
        frontend,
    )
    .await
    .map_err(|e| build_failed(request.label, e, frontend))
}

/// [`build_instance`] through the shared start gate: a `cancel` that fired
/// while the build ran starts nothing and disposes the built instance.
async fn build_gated(
    engines: &Engines,
    session: &Session,
    request: &AgentSessionRequest<'_>,
    credentials: AgentCredentials,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<crate::command::launch::StartGate, CommandError> {
    crate::command::launch::build_agent_gated(
        engines,
        build_request(engines, session, request, credentials),
        cancel,
        frontend,
    )
    .await
    .map_err(|e| build_failed(request.label, e, frontend))
}

fn build_request(
    engines: &Engines,
    session: &Session,
    request: &AgentSessionRequest<'_>,
    credentials: AgentCredentials,
) -> crate::command::launch::BuildRequest {
    let AgentSessionRequest {
        agent,
        run_opts,
        policy,
        definition,
        ..
    } = request;
    crate::command::launch::BuildRequest {
        agent: (*agent).clone(),
        definition: definition.clone(),
        run_opts: run_opts.clone(),
        session: session.clone(),
        launch_engine: launch_engine(engines, policy),
        credentials,
        policy: *policy,
        step: None,
        window_step: None,
        identity: None,
        host_settings: Default::default(),
        recovery: crate::command::launch::RecoveryContext {
            command: &[],
            named_agent: false,
            authority: crate::command::launch::RecoveryAuthority::for_session(
                session,
                run_opts.non_interactive,
            ),
        },
    }
}

fn build_failed(
    label: &str,
    e: EngineError,
    frontend: &mut dyn LaunchReportFrontend,
) -> CommandError {
    frontend.write_message(UserMessage {
        level: MessageLevel::Error,
        text: format!("{label}: failed to build container instance: {e}"),
    });
    CommandError::from(e)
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

/// The engine that enforces the access the policy step decided. It both
/// resolves the credentials and builds, as in `chat`.
fn launch_engine(
    engines: &Engines,
    policy: &ResolvedAgentPolicy,
) -> Arc<crate::engine::agent::AgentEngine> {
    crate::command::commands::workspace_access::agent_engine_for(
        policy.workspace_access,
        &engines.agent_engine,
    )
}

/// The credentials step every launch shares, run after the image is ready.
/// An authoring launch never refreshes on the host (only a workflow step
/// runs the pre-step guard).
pub async fn resolve_credentials(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
    definition: &crate::engine::agent::ResolvedAgent,
    policy: &ResolvedAgentPolicy,
    label: &str,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<AgentCredentials, CommandError> {
    crate::command::launch::credentials::resolve(
        engines,
        &launch_engine(engines, policy),
        session,
        agent,
        definition,
    )
    .await
    .inspect_err(|e| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: failed to resolve agent auth: {e}"),
        });
    })
}

/// An authoring launch's context overlays and system prompt. Resolution
/// reads Git and creates directories, so it runs off the executor (as in
/// `chat`) and its messages are replayed after.
pub async fn resolve_context(
    engines: &Engines,
    session: &Session,
    specs: &[ContextOverlaySpec],
    agent: &AgentName,
    definition: &crate::engine::agent::ResolvedAgent,
    access: Option<WorkspaceAccess>,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<(Vec<ContextOverlay>, Option<String>), CommandError> {
    let definition = definition.clone();
    let (session, git, specs, agent) = (
        session.clone(),
        engines.git_engine.clone(),
        specs.to_vec(),
        agent.clone(),
    );
    let (resolved, messages) = crate::command::launch::off_executor(move || {
        let policy = LaunchPolicy::for_session(&session)
            .with_git(&git)
            .with_definition(&definition);
        let policy = match access {
            Some(access) => policy.with_workspace_access(access),
            None => policy,
        };
        let mut messages = crate::command::launch::BufferedLaunchReports::default();
        let resolved = policy.resolve_context_overlays(&specs, &agent, None, None, &mut messages);
        Ok((resolved, messages))
    })
    .await?;
    messages.replay(frontend);
    resolved
}

/// Launch an agent, own its selected I/O until waiting and draining complete,
/// and propagate cancellation through the shared session lifecycle. A wait
/// error is distinct from a launch failure. The image is made ready, then the
/// credentials are resolved, exactly as for chat (design.md "Agent launch
/// pipeline").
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
    let mut request = request;
    crate::command::commands::aw_manifest_trust::check(
        &launch_engine(engines, &request.policy),
        session,
        request.agent,
        &mut request.run_opts,
        frontend,
    )
    .await
    .map_err(AgentSessionError::Launch)?;
    if let Err(error) = crate::command::launch::ensure_image(
        engines,
        session,
        request.agent,
        &request.definition,
        cancel,
        frontend,
    )
    .await
    {
        return Err(launch_failed(frontend, error));
    }
    crate::command::commands::aw_manifest_trust::recheck_home(
        &launch_engine(engines, &request.policy),
        session,
        request.agent,
        &mut request.run_opts,
        frontend,
    )
    .await
    .map_err(AgentSessionError::Launch)?;
    let credentials = resolve_credentials(
        engines,
        session,
        request.agent,
        &request.definition,
        &request.policy,
        label,
        frontend,
    )
    .await
    .map_err(AgentSessionError::Launch)?;
    // The build settles before the shared start gate decides; a cancel
    // during it starts nothing.
    let instance = match build_gated(engines, session, &request, credentials, cancel, frontend)
        .await
        .map_err(AgentSessionError::Launch)?
    {
        crate::command::launch::StartGate::Start(instance) => instance,
        crate::command::launch::StartGate::Cancelled { cleanup } => {
            if let Some(cleanup) = cleanup {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!("{label}: {cleanup}; its prepared resources may remain"),
                });
            }
            return Err(AgentSessionError::Launch(CommandError::Aborted));
        }
    };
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
    crate::command::commands::aw_manifest_trust::keep_forks(
        request.run_opts.aw_manifest.as_deref(),
        None,
        frontend,
    );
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
