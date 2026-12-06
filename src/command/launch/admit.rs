//! Stage 1: admission. Every refusal a launch can meet happens here, before a
//! worktree, output directory, lease, profile, image, credential or container
//! exists. The only interactions are the trust review and the mount-scope
//! question, which decide what may be mounted at all.

use std::path::PathBuf;
use std::sync::Arc;

use super::{SessionLaunch, SessionLaunchFrontend};
use crate::command::commands::agent_trust::ensure_agent_trusted;
use crate::command::commands::launch_policy::{
    overlay_guest_paths, settings_profile, AgentPolicyOutcome, AgentPolicyRequest,
    LaunchModeDecision, LaunchPolicy,
};
use crate::command::commands::mount_scope::MountScope;
use crate::command::commands::workspace_access;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::project::launch_plan::{admit_launch_plan, LaunchPlanRequest};
use crate::data::automation::AutomationMode;
use crate::data::config::overlays::CollectedOverlays;
use crate::data::config::LaunchMode;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::project::{RepoCheckout, ResolvedProjectWorkspace};
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::registry::ResolvedAgent;
use crate::engine::agent::{AgentEngine, AgentRunOptions};

/// How the launched agent is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Stdio,
    Acp,
    /// Native automation in the agent's terminal: the task is delivered once,
    /// guarded, after readiness, never in argv.
    InteractiveAutomation(AutomationMode),
    /// Native automation of one headless turn.
    HeadlessAutomation(AutomationMode),
}

impl Transport {
    pub fn withholds_task(self) -> bool {
        matches!(self, Self::InteractiveAutomation(_))
    }
}

/// Everything admission decided. Nothing here owns a resource.
pub(crate) struct Admitted {
    pub agent: AgentName,
    pub definition: ResolvedAgent,
    pub transport: Transport,
    pub policy: AgentPolicyOutcome,
    /// The agent engine that enforces the policy's workspace access.
    pub launch_engine: Arc<AgentEngine>,
    pub collected: CollectedOverlays,
    /// A named project's launch plan as admitted (no worktree checkouts yet).
    pub plan: Option<Arc<ResolvedProjectWorkspace>>,
    /// The mount-scope answer "current directory only" for a Default session.
    pub scoped_dir: Option<PathBuf>,
    /// A queued project job's immutable image for this agent.
    pub job_image_tag: Option<String>,
}

impl Admitted {
    pub fn launch_mode(&self) -> LaunchMode {
        self.policy.policy.launch_mode
    }

    pub fn workspace_access(&self) -> WorkspaceAccess {
        self.policy.policy.workspace_access
    }

    /// A named project's plan for `session`, checked against this agent.
    /// It reads sources and Git, so it runs off the executor.
    pub async fn resolve_plan(
        &self,
        engines: &Engines,
        session: &Session,
        checkouts: Vec<RepoCheckout>,
    ) -> Result<Option<Arc<ResolvedProjectWorkspace>>, CommandError> {
        let session = session.clone();
        let engine = self.launch_engine.clone();
        let git = engines.git_engine.clone();
        let agent = self.agent.clone();
        let access = self.workspace_access();
        let other_guest_paths = overlay_guest_paths(&self.collected);
        let launch_mode = self.launch_mode();
        super::off_executor(move || {
            admit_launch_plan(
                &session,
                &engine,
                &git,
                LaunchPlanRequest {
                    access,
                    agent: Some(&agent),
                    other_guest_paths,
                    checkouts: &checkouts,
                },
                launch_mode,
            )
        })
        .await
    }
}

/// The run options every stage starts from: what the caller asked for, on
/// the admitted plan and transport. The settings profile is admitted and
/// entered against exactly these.
pub(super) fn base_run_options(
    intent: &SessionLaunch,
    plan: Option<Arc<ResolvedProjectWorkspace>>,
    launch_mode: LaunchMode,
) -> AgentRunOptions {
    AgentRunOptions {
        workspace_plan: plan,
        non_interactive: intent.flags.non_interactive,
        model: intent.flags.model.clone(),
        agent_flags: intent.flags.agent_flags.clone(),
        launch_mode,
        initial_prompt: intent.task.clone(),
        ..Default::default()
    }
}

pub(crate) async fn admit(
    engines: &Engines,
    invoker: &Session,
    intent: &SessionLaunch,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Admitted, CommandError> {
    let runtime = engines.runtime.as_ref();

    // Read-only workspace (WI 0070/0152): `--read-only-workspace`, and
    // `--plan` in a named project. The policy step decides it (adding a
    // read-only lease engine); an impossible mount is refused here already,
    // before the trust question.
    let requested_access = crate::command::project::agent_launch::access_for(
        invoker,
        intent.flags.plan,
        intent.flags.workspace_access,
    );
    workspace_access::preflight_workspace_access(
        workspace_access::effective_access(requested_access, &engines.agent_engine),
        intent.flags.allow_docker,
        runtime,
    )?;
    crate::command::automation::launch::validate_request(
        intent.command,
        intent.flags.automation,
        &intent.flags.profile,
        intent.flags.non_interactive,
    )?;

    // Refusals that do not depend on the agent come before its trust review,
    // so nobody is asked to trust an agent for a launch that cannot run.
    workspace_access::require_runtime_hosts(
        invoker,
        intent.flags.session_worktree.is_some(),
        runtime,
    )?;

    // Agent, then its trust review before anything resolves its definition.
    let policy_for = LaunchPolicy::for_session(invoker);
    let agent = policy_for.resolve_agent(&intent.flags.agent)?;
    ensure_agent_trusted(invoker, &agent, frontend)?;

    // Transport, then the native start mode and mount access.
    let launch = policy_for.single_agent_launch_mode(
        &agent,
        &intent.flags.agent,
        &intent.flags.model,
        intent.flags.launch_mode,
    )?;
    if launch == LaunchModeDecision::StdioWithFallbackWarning {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: LaunchPolicy::acp_fallback_warning(&agent),
        });
    }
    let definition = engines.agent_engine.resolve_definition(invoker, &agent)?;
    let policy = LaunchPolicy::resolve_agent_policy_for(
        AgentPolicyRequest {
            agent: &agent,
            plan: intent.flags.plan,
            yolo: intent.flags.yolo,
            auto: intent.flags.auto,
            requested_access,
            launch,
            allow_docker: intent.flags.allow_docker,
            non_interactive: intent.flags.non_interactive,
            model_requested: intent.flags.model.is_some(),
        },
        &definition,
        &engines.agent_engine,
    )?;
    let access = policy.policy.workspace_access;
    let launch_engine = workspace_access::agent_engine_for(access, &engines.agent_engine);
    if intent.flags.automation.is_some() {
        crate::command::automation::launch::require_adapter(intent.command, &definition)?;
    }
    let transport = match intent.flags.automation {
        Some(_) if launch == LaunchModeDecision::Acp => {
            return Err(CommandError::NativeCapabilityUnavailable(format!(
                "{} --automation uses the native terminal route, not ACP",
                intent.command.join(" ")
            )));
        }
        Some(mode) if intent.flags.non_interactive => Transport::HeadlessAutomation(mode),
        Some(mode) => Transport::InteractiveAutomation(mode),
        None if launch == LaunchModeDecision::Acp => Transport::Acp,
        None => Transport::Stdio,
    };

    // Overlays and context scopes.
    let collected = invoker.effective_config().collected_overlays(
        LaunchPolicy::parse_overlay_flags(&intent.flags.overlay)?,
        None,
        None,
    )?;
    policy_for.require_context_scopes(&collected.context_overlays)?;

    // A named project's plan: a queued job re-verifies its whole admission
    // (project, sources and worktrees, definition, immutable image) once,
    // here, before any side effect; otherwise the plan is resolved and the
    // agent checked against it.
    let mut admitted = Admitted {
        agent,
        definition,
        transport,
        policy,
        launch_engine,
        collected,
        plan: None,
        scoped_dir: None,
        job_image_tag: None,
    };
    match &intent.admitted_project {
        Some(job) => {
            if job.snapshot.plan().access() != access {
                return Err(crate::command::project::admission::refusal(
                    crate::data::project::admission::AdmissionRefusal::JobMismatch,
                ));
            }
            let (checked, engines_for, agent) =
                (job.clone(), engines.clone(), admitted.agent.clone());
            super::off_executor(move || checked.recheck_launch(&engines_for, &agent)).await?;
            admitted.plan = Some(Arc::new(job.snapshot.plan().clone()));
            admitted.job_image_tag = Some(job.image_tag(&admitted.agent)?);
        }
        None => admitted.plan = admitted.resolve_plan(engines, invoker, Vec::new()).await?,
    }

    // The settings profile's refusals that need nothing on disk.
    settings_profile::admit(
        invoker,
        &admitted.agent,
        &intent.flags.profile,
        &base_run_options(intent, admitted.plan.clone(), admitted.launch_mode()),
        &admitted.definition,
        runtime,
    )?;

    // Mount scope: a Default session started below its Git root asks which
    // to mount, and the answer is what the launch mounts.
    if intent.flags.session_worktree.is_none() && invoker.project_membership().is_none() {
        let chosen = MountScope::resolve(invoker.working_dir(), invoker.git_root(), frontend)?;
        let root = invoker
            .git_root()
            .canonicalize()
            .unwrap_or_else(|_| invoker.git_root().to_path_buf());
        admitted.scoped_dir = (chosen != root).then_some(chosen);
    }

    for notice in &admitted.policy.notices {
        frontend.write_message(notice.clone());
    }
    if let Some(note) = LaunchPolicy::deprecation_warning(&admitted.agent) {
        frontend.write_message(note);
    }
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!(
            "{}: using agent '{}'",
            intent.label(),
            admitted.agent.as_str()
        ),
    });
    Ok(admitted)
}
