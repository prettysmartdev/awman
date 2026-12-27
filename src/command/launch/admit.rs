//! Stage 1: admission. Every refusal a launch can meet happens here, before a
//! worktree, output directory, lease, profile, image, credential or container
//! exists. The only interactions are the mount-scope question and the trust
//! review, which decide what may be mounted at all; every refusal that does
//! not depend on the agent (and the mount-scope question) comes before the
//! trust review.

use std::path::PathBuf;
use std::sync::Arc;

use super::{SessionLaunch, SessionLaunchFrontend};
use crate::command::commands::agent_trust::check_agent_trust;
use crate::command::commands::launch_policy::{
    overlay_guest_paths, settings_profile, AgentPolicyOutcome, AgentPolicyRequest,
    LaunchModeDecision, LaunchPolicy,
};
use crate::command::commands::mount_scope::MountScope;
use crate::command::commands::session_worktree::SessionCheckoutPlan;
use crate::command::commands::workspace_access;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::project::launch_plan::{admit_launch_plan_for, LaunchPlanRequest};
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
    pub checkout: Option<SessionCheckoutPlan>,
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
    /// The invocation's host-settings decisions (WI 0165): custom-agent
    /// preflight and the build resolve the copy policy through the same one.
    pub host_settings: super::HostSettingsDecisions,
    /// Exact policy accepted by a successful preflight retry, if any.
    pub retry_policy: Option<Arc<crate::data::config::host_settings::HostCopyPolicy>>,
    /// Who may be asked and may save when a copy exceeds its budget.
    pub recovery: super::RecoveryContext,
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
        let definition = self.definition.clone();
        let access = self.workspace_access();
        let has_exclusions = !self
            .launch_engine
            .workspace_exclusion_session(&session)
            .workspace_exclusion_declarations()
            .map_err(crate::data::error::DataError::from)?
            .is_empty();
        let other_guest_paths = if has_exclusions {
            Vec::new()
        } else {
            overlay_guest_paths(&session, &self.collected)?
        };
        let defer_targets = self.checkout.is_some() && checkouts.is_empty();
        let collected = self.collected.clone();
        let launch_mode = self.launch_mode();
        super::off_executor(move || {
            let plan = admit_launch_plan_for(
                &session,
                &engine,
                &git,
                LaunchPlanRequest {
                    access,
                    agent: Some(&agent),
                    other_guest_paths,
                    checkouts: &checkouts,
                },
                Some(&definition),
                launch_mode,
            )?;
            if has_exclusions && !defer_targets {
                if let Some(plan) = &plan {
                    let resolution = engine.resolve_workspace_exclusions(
                        &session,
                        &plan.exclusion_mounts(),
                        &collected.declarations,
                    )?;
                    let paths = resolution
                        .directories()
                        .iter()
                        .filter(|mapping| {
                            !resolution
                                .warnings()
                                .iter()
                                .any(|warning| warning.overlay() == *mapping)
                        })
                        .map(|d| d.guest().to_path_buf())
                        .collect::<Vec<_>>();
                    plan.validate_layout(&paths)
                        .map_err(|e| CommandError::Other(e.to_string()))?;
                }
            }
            Ok(plan)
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

    // Refusals and questions that do not depend on the agent come before
    // its trust review, so nobody is asked to trust an agent for a launch
    // that cannot run.
    //
    // Mount access (WI 0070/0152): `--read-only-workspace`, and `--plan` in
    // a named project, made read-only by a read-only lease engine. Decided
    // once, here; the policy step reports it.
    let collected = invoker.collected_overlays(
        LaunchPolicy::parse_overlay_flags(&intent.flags.overlay)?,
        None,
        None,
    )?;
    let docker_grant = collected.docker.effective();
    crate::command::commands::launch_policy::report_docker_requests(&collected.docker, frontend);
    let access = workspace_access::admit_workspace_access(
        crate::command::project::agent_launch::access_for(
            invoker,
            intent.flags.plan,
            intent.flags.workspace_access,
        ),
        docker_grant,
        &engines.agent_engine,
    )?;
    crate::command::automation::launch::validate_request(
        intent.command,
        intent.flags.automation,
        &intent.flags.profile,
        intent.flags.non_interactive,
    )?;
    workspace_access::require_runtime_hosts(invoker, access, runtime)?;
    let policy_for = LaunchPolicy::for_session(invoker);
    policy_for.require_context_scopes(&collected.context_overlays)?;
    // Mount scope: a Default session started below its Git root asks which
    // to mount, and the answer is what the launch mounts.
    let scoped_dir = if intent.flags.session_worktree.is_none()
        && invoker.project_membership().is_none()
    {
        MountScope::resolve(invoker.working_dir(), invoker.git_root(), frontend)?.current_dir_only()
    } else {
        None
    };

    // Even granting trust can write a file. Resolve the selector and review
    // all generated names first, without fetching, adopting or taking leases.
    let checkout = match &intent.flags.session_worktree {
        Some(target) => Some(
            SessionCheckoutPlan::review(target, invoker, engines.git_engine.clone(), frontend)
                .await?,
        ),
        None => None,
    };

    // Agent, then its trust review before anything resolves its definition.
    // Definitions and trust records are read off the executor; the review
    // itself is asked here, through the frontend.
    let agent = policy_for.resolve_agent(&intent.flags.agent)?;
    let (session_for, agent_for) = (invoker.clone(), agent.clone());
    super::off_executor(move || check_agent_trust(&session_for, &agent_for))
        .await?
        .ask(frontend)?;
    let (session_for, agent_for, agent_engine) =
        (invoker.clone(), agent.clone(), engines.agent_engine.clone());
    let definition =
        super::off_executor(move || Ok(agent_engine.resolve_definition(&session_for, &agent_for)?))
            .await?;

    // Transport, then the native start mode.
    let launch = policy_for.single_agent_launch_mode(
        &agent,
        definition.supports_acp,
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
    let policy = LaunchPolicy::resolve_agent_policy_for(
        AgentPolicyRequest {
            agent: &agent,
            plan: intent.flags.plan,
            yolo: intent.flags.yolo,
            auto: intent.flags.auto,
            workspace_access: access,
            launch,
            non_interactive: intent.flags.non_interactive,
            model_requested: intent.flags.model.is_some(),
            allow_docker: docker_grant,
        },
        &definition,
    )?;
    let launch_engine = Arc::new(
        (*workspace_access::agent_engine_for(access, &engines.agent_engine))
            .clone()
            .with_workspace_exclusion_session(invoker.clone()),
    );
    if let Some(mode) = intent.flags.automation {
        crate::command::automation::launch::require_adapter(intent.command, &definition)?;
        crate::command::automation::launch::require_route(
            intent.command,
            &definition,
            mode,
            intent.flags.non_interactive,
        )?;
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

    // A named project's plan: a queued job re-verifies its whole admission
    // (project, sources and worktrees, definition, immutable image) once,
    // here, before any side effect; otherwise the plan is resolved and the
    // agent checked against it.
    let mut admitted = Admitted {
        checkout,
        agent,
        definition,
        transport,
        policy,
        launch_engine,
        collected,
        plan: None,
        scoped_dir,
        job_image_tag: None,
        host_settings: super::HostSettingsDecisions::default(),
        retry_policy: None,
        recovery: super::RecoveryContext {
            command: intent.command,
            named_agent: intent.flags.agent.is_some(),
            // A queued job never asks and never writes the owner's config.
            authority: if intent.admitted_project.is_some() {
                super::RecoveryAuthority::UNATTENDED
            } else {
                super::RecoveryAuthority::for_session(invoker, intent.flags.non_interactive)
            },
        },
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
            {
                let guard =
                    super::host_settings_recovery::CancelFlag::linked(Some(&intent.flags.cancel));
                let cancelled = guard.flag.clone();
                super::off_executor(move || {
                    checked.recheck_launch(&engines_for, &agent, &cancelled)
                })
                .await?;
            }
            // The definition this launch admitted (and will build from) must
            // be the one the job froze: a definition changed after the job
            // was admitted is refused, never combined with its old policy.
            if job
                .snapshot
                .definition_for(admitted.agent.as_str())
                .is_none_or(|frozen| {
                    frozen.bytes != format!("{:?}", admitted.definition.definition()).as_bytes()
                })
            {
                return Err(crate::command::project::admission::refusal(
                    crate::data::project::admission::AdmissionRefusal::ConfigChanged,
                ));
            }
            admitted.plan = Some(Arc::new(job.snapshot.plan().clone()));
            admitted.job_image_tag = Some(job.image_tag(&admitted.agent)?);
        }
        None => admitted.plan = admitted.resolve_plan(engines, invoker, Vec::new()).await?,
    }

    if admitted.checkout.is_none() {
        let session = match &admitted.scoped_dir {
            Some(dir) => invoker.scoped_to_directory(dir)?,
            None => invoker.clone(),
        };
        let mut run = base_run_options(intent, admitted.plan.clone(), admitted.launch_mode());
        crate::command::commands::launch_policy::apply_collected_overlays(
            admitted.collected.clone(),
            &mut run,
        );
        let engine = admitted.launch_engine.clone();
        let agent = admitted.agent.clone();
        let resolution = super::off_executor(move || {
            Ok(engine.agent_workspace_exclusions(&session, &agent, &run)?)
        })
        .await?;
        if let Err(error) = admitted
            .launch_engine
            .require_workspace_exclusions(&resolution)
        {
            resolution.report_warnings(frontend);
            return Err(error.into());
        }
    }

    let (session, agent, definition, collected) = (
        invoker.clone(),
        admitted.agent.clone(),
        admitted.definition.clone(),
        admitted.collected.clone(),
    );
    super::off_executor(move || {
        crate::command::project::skills::preflight_delivery(
            &session,
            &agent,
            &definition,
            collected.include_all_skills,
            &collected.named_skills,
        )
    })
    .await?;
    // A custom agent's host settings are validated here, before anything
    // exists, under the policy the build will use; a budget failure gets the
    // same recovery as the build's, and its decision carries into the build.
    if intent.flags.profile.name.is_none()
        || admitted
            .definition
            .definition()
            .profile_state
            .as_ref()
            .is_some_and(|s| s.fresh_settings())
    {
        preflight_host_settings(
            engines,
            invoker,
            &mut admitted,
            &intent.flags.cancel,
            frontend,
        )
        .await?;
    }

    // The settings profile's refusals that need nothing on disk.
    settings_profile::admit(
        invoker,
        &admitted.agent,
        &intent.flags.profile,
        &base_run_options(intent, admitted.plan.clone(), admitted.launch_mode()),
        &admitted.definition,
    )?;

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

/// Custom-agent host-settings preflight (validate-only, nothing staged),
/// repeated after a recovery decision until it passes or is refused.
async fn preflight_host_settings(
    engines: &Engines,
    invoker: &Session,
    admitted: &mut Admitted,
    cancel: &tokio_util::sync::CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<(), CommandError> {
    let definition = admitted.definition.definition();
    let mut policy =
        admitted
            .host_settings
            .policy_for(engines, invoker, &admitted.agent, &definition)?;
    let mut recovery = super::host_settings_recovery::HostSettingsRecovery {
        engines,
        session: invoker,
        agent: &admitted.agent,
        definition,
        decisions: &admitted.host_settings,
        context: admitted.recovery,
        cancel: Some(cancel),
        after_retry: false,
    };
    while let Some(report) = recovery.preflight(policy.clone()).await? {
        policy = Box::pin(recovery.resolve(*report, frontend)).await?;
        recovery.after_retry = true;
    }
    admitted.retry_policy = recovery.after_retry.then_some(policy);
    Ok(())
}
