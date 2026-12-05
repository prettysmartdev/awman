//! The one agent launch pipeline for prompted sessions (design.md "Agent
//! launch pipeline", WI 0165).
//!
//! `chat` and `exec prompt` describe *what* they want as a [`SessionLaunch`];
//! this module owns *how*, in fixed stages:
//!
//! 1. [`admit`] — every refusal, before any side effect (the only exceptions
//!    are the trust and mount-scope questions it may ask).
//! 2. [`prepare`] — side effects in a fixed order: outputs, worktrees, the
//!    launch plan and leases, settings profile, image, credentials, context
//!    and the complete run options. Each is owned by the [`tail`] or a guard.
//! 3. [`start`](self::start) — resolve paradigm options and build, then
//!    report what was built.
//! 4. [`run`] — one transport (stdio, ACP or native automation); the agent's
//!    I/O is always released through `finish_agent_session`.
//! 5. [`tail`] — settle worktrees, native identity and the profile. The first
//!    error wins; later cleanup failures become warnings.

mod admit;
mod prepare;
mod run;
mod tail;

pub(crate) use prepare::ensure_image;

use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

use crate::command::commands::launch_policy::settings_profile::ProfileRequest;
use crate::command::commands::launch_policy::ModeRequest;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::worker::project::AdmittedProjectJob;
use crate::data::config::LaunchMode;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::command::dispatch::catalogue::SessionWorktreeTarget;
use crate::data::workspace::WorkspaceAccess;

/// What a frontend presents for a prompted-session launch. One
/// implementation per surface serves both `chat` and `exec prompt`, so the
/// two commands present identically everywhere.
pub trait SessionLaunchFrontend:
    UserMessageSink
    + crate::command::commands::agent_setup::AgentLaunchFrontend
    + crate::engine::acp::AcpFrontend
    + Send
    + Sync
{
    /// The linked worktree the launch runs in.
    fn report_session_worktree(&mut self, _path: &std::path::Path, _branch: Option<&str>) {}

    /// The launch's workspace is mounted read-only. Called once, only for a
    /// read-only launch, after the `Info` message the pipeline writes.
    fn report_workspace_access(&mut self, _access: WorkspaceAccess, _step: Option<&str>) {}

    /// The resolved native start mode, mount access and transport (WI 0070).
    /// Presentation only: the decision is already made.
    fn report_agent_policy(
        &mut self,
        _policy: crate::data::agent_policy::ResolvedAgentPolicy,
        _step: Option<&str>,
    ) {
    }
}

/// A prompted-session launch as its command describes it. Everything here is
/// what genuinely differs between callers; the pipeline derives the rest.
pub struct SessionLaunch {
    /// Message prefix (`chat`, `exec prompt`).
    pub label: &'static str,
    /// The command path named in automation records and refusals.
    pub command: &'static [&'static str],
    pub agent: Option<String>,
    pub model: Option<String>,
    /// `--agent-flag` values; `None` lets config `agentFlags` apply.
    pub agent_flags: Option<Vec<String>>,
    pub launch_mode: Option<LaunchMode>,
    pub plan: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    /// `--read-only-workspace`; a read-only lease engine adds to it.
    pub workspace_access: WorkspaceAccess,
    pub allow_docker: bool,
    pub non_interactive: bool,
    pub automation: Option<crate::data::automation::AutomationMode>,
    pub overlays: Vec<String>,
    pub worktree: Option<SessionWorktreeTarget>,
    pub profile: ProfileRequest,
    /// The task, for a launch that starts with one (`exec prompt`). Chat
    /// starts a blank conversation.
    pub task: Option<String>,
    /// The host directory mounted read-write at `/awman/output`.
    pub output_dir: Option<PathBuf>,
    /// Prerequisite grants (the fixed Git identity) for this invocation.
    pub prerequisites: crate::data::config::flags::PrerequisiteFlags,
    /// A queued project job's admission, re-verified instead of resolved.
    pub admitted_project: Option<Box<AdmittedProjectJob>>,
}

/// How a launch ended, shared by `chat` and `exec prompt` outcomes.
pub struct SessionLaunchOutcome {
    pub automation: Option<crate::data::automation_records::CommandAutomationResult>,
    pub automation_final_message: Option<String>,
    pub agent: Option<String>,
    pub exit_code: Option<i32>,
}

/// Run one prompted-session launch through every stage.
pub async fn launch_session(
    engines: &Engines,
    invoker: Session,
    intent: SessionLaunch,
    cancel: CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<SessionLaunchOutcome, CommandError> {
    let admitted = admit::admit(engines, &invoker, &intent, frontend)
        .inspect_err(|e| report(frontend, intent.label, e))?;
    let mut tail = tail::LaunchTail::new(&intent);
    let outcome = async {
        let prepared =
            prepare::prepare(engines, &invoker, &intent, &admitted, &mut tail, frontend).await?;
        let started = start(engines, &intent, &admitted, prepared, &mut tail, &cancel, frontend)?;
        run::run(engines, &intent, &admitted, started, &mut tail, &cancel, frontend).await
    }
    .await
    .inspect_err(|e| report(frontend, intent.label, e));
    tail.finish(outcome, engines, frontend).await
}

/// One error report per failed launch, with the command's prefix.
fn report(frontend: &mut dyn SessionLaunchFrontend, label: &str, error: &CommandError) {
    if !matches!(error, CommandError::Aborted) {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: {error}"),
        });
    }
}

/// An agent built on the runtime, not yet started.
pub(crate) struct Started {
    instance: Box<dyn crate::engine::agent_runtime::AgentInstance>,
    run_opts: crate::engine::agent::AgentRunOptions,
    acp: (PathBuf, Vec<String>),
    automation_channel: Option<crate::engine::agent::automation::observer::ChannelMount>,
    /// The workspace session the agent runs in (worktree or scoped root).
    session: Session,
}

/// Stage 3: resolve the paradigm options and report the resolved policy,
/// build on the admitted runtime, then report the facts of what was built.
fn start(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &admit::Admitted,
    prepared: prepare::Prepared,
    tail: &mut tail::LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Started, CommandError> {
    use crate::command::commands::launch_policy::LaunchPolicy;
    let prepare::Prepared {
        session,
        run_opts,
        credentials,
        acp,
        automation_channel,
    } = prepared;
    let resolved =
        admitted
            .launch_engine
            .resolve_agent_options(&session, &admitted.agent, &run_opts, &credentials)?;
    if let Some(job) = &intent.admitted_project {
        job.recheck_launch(engines, &admitted.agent)?;
        job.validate_mount_union(&resolved)?;
    }
    // Cancelled while preparing: start nothing, so unused worktrees go.
    if cancel.is_cancelled() {
        return Err(CommandError::Aborted);
    }

    for note in LaunchPolicy::launch_notices(&admitted.agent, &run_opts) {
        frontend.write_message(note);
    }
    if admitted.workspace_access.is_read_only() {
        frontend.write_message(
            crate::command::commands::workspace_access::read_only_message(None),
        );
        frontend.report_workspace_access(admitted.workspace_access, None);
    }
    if let Some(message) =
        LaunchPolicy::native_mode_message(&admitted.agent, &admitted.policy.policy, None)
    {
        frontend.write_message(message);
    }
    frontend.report_agent_policy(admitted.policy.policy.clone(), None);
    let instance = engines.runtime.build(resolved)?;
    // Facts describe the instance that was built, never only a request.
    frontend.report_launch(
        crate::data::launch_metadata::LaunchFacts::agent(
            admitted.agent.clone(),
            run_opts.model.clone(),
        )
        .on_runtime(engines.runtime.runtime_kind())
        .via(run_opts.launch_mode),
    );
    tail.bind_instance(instance.as_ref())?;
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Launching agent ({})…", engines.runtime.display_name()),
    });
    Ok(Started {
        instance,
        run_opts,
        acp,
        automation_channel,
        session,
    })
}
