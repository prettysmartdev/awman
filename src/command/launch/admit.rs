//! Stage 1: admission. Every refusal a launch can meet happens here, before a
//! worktree, output directory, lease, profile, image, credential or container
//! exists. The only interactions are the trust review and the mount-scope
//! question, which decide what may be mounted at all.

use std::path::PathBuf;
use std::sync::Arc;

use super::{SessionLaunch, SessionLaunchFrontend};
use crate::command::commands::agent_trust::ensure_agent_trusted;
use crate::command::commands::launch_policy::{
    AgentPolicyOutcome, AgentPolicyRequest, LaunchModeDecision, LaunchPolicy,
};
use crate::command::commands::mount_scope::MountScope;
use crate::command::commands::workspace_access;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::config::overlays::CollectedOverlays;
use crate::data::config::LaunchMode;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::project::ResolvedProjectWorkspace;
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::registry::ResolvedAgent;
use crate::engine::agent::AgentEngine;

/// Everything admission decided. Nothing here owns a resource.
pub(crate) struct Admitted {
    pub agent: AgentName,
    pub definition: ResolvedAgent,
    pub launch: LaunchModeDecision,
    pub policy: AgentPolicyOutcome,
    pub workspace_access: WorkspaceAccess,
    /// The agent engine that enforces `workspace_access`.
    pub launch_engine: Arc<AgentEngine>,
    pub collected: CollectedOverlays,
    /// A named project's launch plan as admitted (no worktree checkouts yet).
    pub plan: Option<Arc<ResolvedProjectWorkspace>>,
    /// The mount-scope answer "current directory only" for a Default session.
    pub scoped_dir: Option<PathBuf>,
    /// Interactive automation delivers the task after readiness, not in argv.
    pub withhold_task: bool,
}

impl Admitted {
    pub fn launch_mode(&self) -> LaunchMode {
        if self.launch == LaunchModeDecision::Acp {
            LaunchMode::Acp
        } else {
            LaunchMode::Stdio
        }
    }
}

pub(crate) fn admit(
    engines: &Engines,
    invoker: &Session,
    intent: &SessionLaunch,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Admitted, CommandError> {
    let runtime = engines.runtime.as_ref();
    let caps = runtime.capabilities();

    // Read-only workspace (WI 0070/0152), with a read-only lease engine's.
    let requested_access =
        workspace_access::effective_access(intent.workspace_access, &engines.agent_engine);
    workspace_access::preflight_workspace_access(
        requested_access,
        intent.allow_docker,
        runtime,
    )?;
    crate::command::automation::launch::validate_request(
        intent.command,
        intent.automation,
        &intent.profile,
        intent.non_interactive,
    )?;

    // Agent, then its trust review before anything resolves its definition.
    let policy_for = LaunchPolicy::for_session(invoker);
    let agent = policy_for.resolve_agent(&intent.agent)?;
    ensure_agent_trusted(invoker, &agent, frontend)?;

    if invoker.project_membership().is_some() && !caps.project_workspace() {
        return Err(CommandError::ProjectRuntimeUnsupported {
            runtime: runtime.display_name().into(),
        });
    }
    if intent.admitted_project.is_some() && intent.worktree.is_some() {
        return Err(CommandError::Other(
            "project job worktrees must be prepared before target admission".into(),
        ));
    }
    // A Default worktree needs its repository's Git directory mounted too.
    if intent.worktree.is_some()
        && invoker.project_membership().is_none()
        && !caps.arbitrary_host_mounts
    {
        return Err(CommandError::Other(format!(
            "{}: the {} runtime cannot mount a linked worktree's Git directory",
            intent.label,
            runtime.display_name()
        )));
    }

    // Transport, then the native start mode and mount access.
    let launch = policy_for.single_agent_launch_mode(
        &agent,
        &intent.agent,
        &intent.model,
        intent.launch_mode,
    )?;
    if launch == LaunchModeDecision::StdioWithFallbackWarning {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: LaunchPolicy::acp_fallback_warning(&agent),
        });
    }
    let policy = policy_for.resolve_agent_policy(
        AgentPolicyRequest {
            agent: &agent,
            plan: intent.plan,
            yolo: intent.yolo,
            auto: intent.auto,
            requested_access,
            launch,
            allow_docker: intent.allow_docker,
            non_interactive: intent.non_interactive,
            model_requested: intent.model.is_some(),
        },
        &engines.agent_engine,
    )?;
    let mut policy = policy;
    let access = crate::command::commands::chat::project_launch::access_for(
        invoker,
        intent.plan,
        policy.policy.workspace_access,
    );
    policy.policy.workspace_access = access;
    workspace_access::preflight_workspace_access(access, intent.allow_docker, runtime)?;
    let launch_engine = workspace_access::agent_engine_for(access, &engines.agent_engine);

    // Overlays and context scopes.
    let collected = invoker.effective_config().collected_overlays(
        LaunchPolicy::parse_overlay_flags(&intent.overlays)?,
        None,
        None,
    )?;
    policy_for.require_context_scopes(&collected.context_overlays)?;

    let mode = if launch == LaunchModeDecision::Acp {
        LaunchMode::Acp
    } else {
        LaunchMode::Stdio
    };
    // A named project's plan: a queued job re-verifies its admitted plan;
    // otherwise the plan is resolved and the agent checked against it.
    let plan = match &intent.admitted_project {
        Some(job) => {
            crate::command::project::launch_plan::reverify_launch_plan(
                job.snapshot.plan(),
                runtime,
                &engines.git_engine,
            )?;
            if job.snapshot.plan().access() != access {
                return Err(CommandError::Other(
                    "project job access differs from the admitted invocation".into(),
                ));
            }
            Some(Arc::new(job.snapshot.plan().clone()))
        }
        None => crate::command::project::launch_plan::resolve_launch_plan(
            invoker,
            runtime,
            &engines.git_engine,
            crate::command::project::launch_plan::LaunchPlanRequest {
                access,
                agent: Some(&agent),
                other_guest_paths: guest_paths(&collected),
                checkouts: &[],
            },
        )?,
    };
    if let Some(plan) = &plan {
        crate::command::project::launch_plan::preflight_project_agent(
            plan,
            &launch_engine,
            invoker,
            &agent,
            mode,
        )?;
    }

    let definition = launch_engine.resolve_definition(invoker, &agent)?;
    if intent.automation.is_some() {
        crate::command::automation::launch::require_adapter(intent.command, &definition)?;
        if launch == LaunchModeDecision::Acp {
            return Err(CommandError::NativeCapabilityUnavailable(format!(
                "{} --automation uses the native terminal route, not ACP",
                intent.command.join(" ")
            )));
        }
    }

    // Mount scope: a Default session started below its Git root asks which
    // to mount, and the answer is what the launch mounts.
    let scoped_dir = if intent.worktree.is_none() && invoker.project_membership().is_none() {
        let chosen = MountScope::resolve(invoker.working_dir(), invoker.git_root(), frontend)?;
        let root = invoker
            .git_root()
            .canonicalize()
            .unwrap_or_else(|_| invoker.git_root().to_path_buf());
        (chosen != root).then_some(chosen)
    } else {
        None
    };

    for notice in &policy.notices {
        frontend.write_message(notice.clone());
    }
    if let Some(note) = LaunchPolicy::deprecation_warning(&agent) {
        frontend.write_message(note);
    }
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("{}: using agent '{}'", intent.label, agent.as_str()),
    });

    Ok(Admitted {
        withhold_task: intent.automation.is_some() && !intent.non_interactive,
        agent,
        definition,
        launch,
        policy,
        workspace_access: access,
        launch_engine,
        collected,
        plan,
        scoped_dir,
    })
}

pub(super) fn guest_paths(collected: &CollectedOverlays) -> Vec<PathBuf> {
    collected
        .directories
        .iter()
        .map(|d| PathBuf::from(&d.container))
        .collect()
}
