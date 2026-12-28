//! The one agent launch pipeline for prompted sessions (design.md "Agent
//! launch pipeline", WI 0165).
//!
//! `chat` and `exec prompt` describe *what* they want as a [`SessionLaunch`];
//! this module owns *how*, in fixed stages:
//!
//! 1. [`admit`] — every refusal, before any side effect (the only exceptions
//!    are the trust and mount-scope questions it may ask), including a queued
//!    project job's whole re-verification.
//! 2. [`prepare`] — side effects in a fixed order: outputs, worktrees, the
//!    launch plan and leases, settings profile, image, credentials, context
//!    and the complete run options. Each is owned by the [`tail`] or a guard.
//!    A cancel stops it between steps and inside image readiness and
//!    credential resolution.
//! 3. [`start`](self::start) — check for cancellation, resolve paradigm
//!    options (a queued job's mount union is checked against them) and
//!    build, then report what was built.
//! 4. [`run`] — one transport (stdio, ACP or native automation); the agent's
//!    I/O is always released through `finish_agent_session`.
//! 5. [`tail`] — settle worktrees, native identity and the profile. The first
//!    error wins; later cleanup failures become warnings.
//!
//! Git and filesystem reads in admission and preparation (launch plans, a
//! job's re-verification, context directories, credentials) run off the
//! executor through [`off_executor`].
//!
//! Credentials ([`credentials`]) are only ever resolved by a launch. The one
//! host refresh, `security.md` trigger (c), belongs to workflow steps alone
//! ([`credentials::workflow_step_guard`]).

mod admit;
pub(crate) mod audit;
mod build;
#[cfg(test)]
pub(crate) use build::launch_facts;
pub(crate) mod credentials;
mod flags;
pub mod host_settings_recovery;
mod prepare;
mod run;
mod tail;

pub(crate) use build::{
    build_agent, build_agent_checked, build_agent_gated, build_workflow_agent,
    BufferedLaunchReports, BuildRequest,
};
pub use build::{ContainerIdentity, LaunchReportFrontend, LaunchReports};
pub use flags::SessionLaunchFlags;
pub use host_settings_recovery::{HostSettingsDecisions, RecoveryAuthority, RecoveryContext};
pub(crate) use prepare::ensure_image;
pub(crate) use tail::{NativeTurn, RunEnd};

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::worker::project::AdmittedProjectJob;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::Session;

/// What a frontend presents for a prompted-session launch. One
/// implementation per surface serves both `chat` and `exec prompt`, so the
/// two commands present identically everywhere.
pub trait SessionLaunchFrontend:
    LaunchReportFrontend
    + crate::command::commands::workflow_prerequisites::NamingReviewFrontend
    + crate::engine::acp::AcpFrontend
    + Send
    + Sync
{
    /// The linked worktree the launch runs in.
    fn report_session_worktree(&mut self, _path: &std::path::Path, _branch: Option<&str>) {}
}

/// A prompted-session launch as its command describes it. Everything here is
/// what genuinely differs between callers; the pipeline derives the rest.
pub struct SessionLaunch {
    /// The command path named in messages, automation records and refusals.
    pub command: &'static [&'static str],
    pub flags: SessionLaunchFlags,
    /// The task, for a launch that starts with one (`exec prompt`). Chat
    /// starts a blank conversation.
    pub task: Option<String>,
    /// The host directory mounted read-write at `/awman/output`.
    pub output_dir: Option<PathBuf>,
    /// Prerequisite grants (the fixed Git identity) for this invocation.
    pub prerequisites: crate::data::config::flags::PrerequisiteFlags,
    /// A queued project job's admission, re-verified instead of resolved.
    pub admitted_project: Option<Arc<AdmittedProjectJob>>,
}

impl SessionLaunch {
    /// A launch without a task, output directory or prerequisites.
    pub fn new(command: &'static [&'static str], flags: SessionLaunchFlags) -> Self {
        Self {
            command,
            flags,
            task: None,
            output_dir: None,
            prerequisites: Default::default(),
            admitted_project: None,
        }
    }

    /// Message prefix (`chat`, `exec prompt`).
    pub fn label(&self) -> String {
        self.command.join(" ")
    }
}

/// How a launch ended: the outcome of both `chat` and `exec prompt`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionLaunchOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation: Option<crate::data::automation_records::CommandAutomationResult>,
    /// The last accepted turn's native-confirmed answer (automation only).
    #[serde(skip)]
    pub automation_final_message: Option<String>,
    pub agent: String,
    pub exit_code: i32,
}

/// Run one prompted-session launch through every stage.
pub async fn launch_session(
    engines: &Engines,
    invoker: Session,
    intent: SessionLaunch,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<SessionLaunchOutcome, CommandError> {
    let cancel = intent.flags.cancel.clone();
    // Admission can now inspect host settings. A cancelled invocation must
    // report its cancellation before any preflight reader gets a turn.
    check_cancelled(&cancel, &intent.label(), frontend)?;
    let admitted = admit::admit(engines, &invoker, &intent, frontend)
        .await
        .inspect_err(|e| report(frontend, &intent.label(), e))?;
    let mut tail = tail::LaunchTail::new(&intent, &admitted.agent);
    let outcome = async {
        let prepared = prepare::prepare(
            engines, &invoker, &intent, &admitted, &mut tail, &cancel, frontend,
        )
        .await?;
        let started = start(
            engines, &intent, &admitted, prepared, &mut tail, &cancel, frontend,
        )
        .await?;
        run::run(
            engines, &intent, &admitted, started, &mut tail, &cancel, frontend,
        )
        .await
    }
    .await
    .inspect_err(|e| report(frontend, &intent.label(), e));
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

/// A launch cancelled before its agent started: the one cancellation
/// warning, then [`CommandError::Aborted`] for the tail to undo what was
/// prepared.
pub(crate) fn cancelled(label: &str, frontend: &mut dyn SessionLaunchFrontend) -> CommandError {
    frontend.write_message(crate::command::commands::agent_setup::cancelled_message(
        label,
    ));
    CommandError::Aborted
}

/// [`cancelled`] when `cancel` has fired.
pub(crate) fn check_cancelled(
    cancel: &CancellationToken,
    label: &str,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<(), CommandError> {
    if cancel.is_cancelled() {
        return Err(cancelled(label, frontend));
    }
    Ok(())
}

/// Run blocking Git and filesystem work on the blocking pool, so a slow disk
/// or a hung `git` never stalls the executor.
pub(crate) async fn off_executor<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CommandError> + Send + 'static,
) -> Result<T, CommandError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| CommandError::Other(format!("launch preparation failed: {e}")))?
}

/// What the start gate decided for a built, not yet started instance.
pub(crate) enum StartGate {
    /// Not cancelled: hand the instance to its transport now.
    Start(Box<dyn crate::engine::agent_runtime::AgentInstance>),
    /// Cancelled after the build: nothing started. The instance was disposed
    /// through its own lifecycle; `cleanup` says why its disposal could not
    /// be confirmed, if it could not.
    Cancelled { cleanup: Option<String> },
}

/// The start boundary every launcher shares (WI 0142 §2): stdio, ACP and
/// both automation routes ([`start`] and `run`), audits, authoring
/// sessions, workflow steps and the dynamic and squad leaders.
///
/// A build is never raced against cancellation: it runs to completion on the
/// blocking pool and its caller keeps ownership of the result until it
/// settles. Only then does this gate check `cancel`. A cancelled launch
/// starts nothing: the unstarted instance is disposed through its existing
/// lifecycle (dropping it releases staged files and runtime reservations),
/// on the blocking pool since that may touch the runtime, and the caller
/// ends cancelled (130). Prelaunch worktrees are marked used only when a
/// transport actually starts the agent, so the tail removes unused ones.
pub(crate) async fn start_gate(
    instance: Box<dyn crate::engine::agent_runtime::AgentInstance>,
    cancel: &CancellationToken,
) -> StartGate {
    if !cancel.is_cancelled() {
        return StartGate::Start(instance);
    }
    let cleanup = tokio::task::spawn_blocking(move || drop(instance))
        .await
        .err()
        .map(|error| format!("disposing the unstarted agent failed: {error}"));
    StartGate::Cancelled { cleanup }
}

/// [`start_gate`] for a prompted-session launch: a cancel shows the one
/// cancellation warning, any unconfirmed disposal as a warning that does not
/// claim the resources were removed, and ends [`CommandError::Aborted`].
pub(crate) async fn start_or_cancel(
    instance: Box<dyn crate::engine::agent_runtime::AgentInstance>,
    cancel: &CancellationToken,
    label: &str,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Box<dyn crate::engine::agent_runtime::AgentInstance>, CommandError> {
    gated(start_gate(instance, cancel).await, label, frontend)
}

/// A prompted-session launch's reading of a [`StartGate`].
fn gated(
    gate: StartGate,
    label: &str,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Box<dyn crate::engine::agent_runtime::AgentInstance>, CommandError> {
    match gate {
        StartGate::Start(instance) => Ok(instance),
        StartGate::Cancelled { cleanup } => {
            let error = cancelled(label, frontend);
            if let Some(cleanup) = cleanup {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!("{label}: {cleanup}; its prepared resources may remain"),
                });
            }
            Err(error)
        }
    }
}

/// The one message every launch shows as its agent starts.
pub(crate) fn launching_message(engines: &Engines) -> UserMessage {
    UserMessage {
        level: MessageLevel::Info,
        text: format!("Launching agent ({})…", engines.runtime.display_name()),
    }
}

/// An agent built on the runtime, not yet started.
pub(crate) struct Started {
    instance: Box<dyn crate::engine::agent_runtime::AgentInstance>,
    run_opts: crate::engine::agent::AgentRunOptions,
    acp: crate::command::project::agent_launch::AcpPaths,
    /// The project context an out-of-band first prompt must lead with
    /// (`AgentEngine::project_first_prompt_context`); `None` when the
    /// option builder delivers the context itself.
    first_prompt_context: Option<String>,
    /// The workspace session the agent runs in (worktree or scoped root).
    session: Session,
}

/// Stage 3: check for cancellation, then [`build_agent_checked`]: resolve
/// the paradigm options from the admitted definition, check a queued job's
/// mount union against them, build, then pass the [`start_gate`]. The job's
/// admission itself was re-verified by [`admit`].
async fn start(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &admit::Admitted,
    prepared: prepare::Prepared,
    tail: &mut tail::LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Started, CommandError> {
    let prepare::Prepared {
        session,
        run_opts,
        credentials,
        acp,
    } = prepared;
    // Cancelled while preparing: start nothing, so unused worktrees go.
    check_cancelled(cancel, &intent.label(), frontend)?;
    // A transport that sends the first prompt itself (ACP, interactive
    // automation) leads it with the project context of a definition that
    // has no system-prompt delivery: the same text, from the same view, the
    // option builder puts in front of an argv/stdin prompt.
    let first_prompt_context = if run_opts.first_prompt_out_of_band {
        admitted.launch_engine.project_first_prompt_context(
            &session,
            &admitted.agent,
            &admitted.definition,
            &run_opts,
        )?
    } else {
        None
    };
    let job = intent.admitted_project.clone();
    let gate = build_agent_checked(
        engines,
        BuildRequest {
            agent: admitted.agent.clone(),
            definition: admitted.definition.clone(),
            run_opts: run_opts.clone(),
            session: session.clone(),
            launch_engine: admitted.launch_engine.clone(),
            credentials,
            policy: admitted.policy.policy,
            step: None,
            window_step: None,
            identity: None,
            host_settings: admitted.host_settings.clone(),
            recovery: admitted.recovery,
        },
        // A queued project job never mounts more than it was admitted with.
        move |_, resolved| match &job {
            Some(job) => job.validate_mount_union(resolved),
            None => Ok(()),
        },
        cancel,
        frontend,
    )
    .await
    // A cancel that stopped the host-settings copy is the launch's one
    // cancellation, like any other cancel before the agent started.
    .map_err(|error| match error {
        CommandError::Engine(crate::engine::error::EngineError::HostSettingsCopyCancelled) => {
            cancelled(&intent.label(), frontend)
        }
        error => error,
    })?;
    // Cancelled while the build ran: the build was not interrupted (its
    // result was owned here until it settled); nothing starts.
    let instance = gated(gate, &intent.label(), frontend)?;
    tail.bind_instance(instance.as_ref(), engines, &session, &run_opts.grant_env)?;
    frontend.write_message(launching_message(engines));
    Ok(Started {
        instance,
        run_opts,
        acp,
        first_prompt_context,
        session,
    })
}
