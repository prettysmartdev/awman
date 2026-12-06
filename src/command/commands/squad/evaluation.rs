//! `LocalTaskEvaluator` — the Layer-2 half of task evaluation.
//!
//! The scheduler (Layer 1) decides *when* a task is evaluated and owns its
//! run row. This module decides *what happens* when one is: resolve the leader
//! agent and model, assemble the leader prompt, launch the leader in a
//! container through [`SquadAgentLauncher`], drive the shared WI-0092
//! [`WorkflowRepairLoop`], and — when the task triggered — execute the
//! generated workflow through the same `ExecWorkflowCommand` path
//! `awman exec workflow` uses, with worktree isolation forced on.
//!
//! It lives at Layer 2 because every one of those steps is a Layer-2 concern
//! (config precedence, workflow validation, command execution). Layer 1 only
//! ever calls the [`TaskEvaluator`] trait.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::command::commands::dynamic_repair::{RepairDecision, WorkflowRepairLoop};
use crate::command::commands::exec_workflow::{
    parse_leader_flag, ExecWorkflowCommand, ExecWorkflowCommandFlags, ExecWorkflowCommandFrontend,
};
// Decision Q13 (WI 0114 F-51): the shared preflight helpers are their own
// module, so the evaluator no longer reaches into `exec_workflow` for them.
use crate::command::commands::mount_scope::MountScopeDecision;
use crate::command::commands::squad::overlay_summary::overlay_inventory;
use crate::command::commands::squad::runtime_guard::require_container_tier;
use crate::command::commands::workflow_preflight::{
    build_effective_agents_to_models, ensure_agent_image_with_build_output,
    format_agents_with_models, format_available_agents, refresh_stale_workflow_images,
    validate_generated_workflow, BuildOutputTarget, MissingDockerfilePolicy,
};
use crate::command::commands::workflow_prerequisites::TaskPrerequisitePlan;
use crate::command::commands::{parse_overlay_list_with_env, CollectedOverlays, Command};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::interaction::{resolve_interaction, InteractionDecision, InteractionSlot};
use crate::data::config::daemon::DaemonSettings;
use crate::data::config::env::EnvSnapshot;
use crate::data::dynamic_workflow_assets::{build_squad_leader_prompt, ImageRecipePrompt};
use crate::data::fs::task_store::{MountScope, Task};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::WorkflowStateStore;
use crate::engine::agent::AgentRunOptions;
use crate::engine::agent_runtime::frontend::AgentFrontend;
use crate::engine::container::options::OverlayPermission;
use crate::engine::container::options::YoloMode;
use crate::engine::overlay::{ContextOverlay, ContextScope};
use crate::engine::squad::{
    read_verdict, EvaluationOutcome, EvaluationRequest, LeaderRunSpec, SquadAgentLauncher,
    TaskEvaluator, RUN_DIR_CONTAINER_PATH, VERDICT_FILE_NAME,
};

pub mod image_inputs;
use image_inputs::prepare_task_images;
pub use image_inputs::{
    image_source_for, ImageSource, PreparedImage, PreparedImages, PreparedOutcome,
};

/// Where the task directory is mounted inside the leader's container.
/// It is the `context(workflow)` mount point, so the leader sees exactly the
/// layout `exec workflow --dynamic`'s leader sees.
pub const TASK_DIR_CONTAINER_PATH: &str = "/awman/context/workflow";

/// The frontends an unattended squad run needs.
///
/// Frontends are Layer 3; the evaluator is Layer 2 and therefore accepts them
/// through this seam rather than constructing them. The daemon supplies an
/// implementation that never prompts and never blocks.
pub trait SquadRunFrontends: Send + Sync {
    /// A frontend for one leader/repair agent launch. `label` is the repair
    /// loop's attempt label (`leader`, `leader-repair-1`, …). `mount_scope`
    /// is the same scope `workflow_frontend` receives — the one captured when
    /// the task was created, which the frontend answers with and never widens.
    ///
    /// The parameter exists because the alternative is a frontend choosing it:
    /// `UnattendedFrontends` used to pass `MountGitRoot` from Layer 3, which
    /// meant which directory a squad *leader* mounts was decided by a frontend
    /// literal and was invisible to the headless-profile table (Q4: a decision
    ///
    /// `interaction` is the run's resolved interaction (WI 0141, slot
    /// `Squad`): the frontend sets `AgentIo::initial_size =
    /// interaction.pty_size` (a PTY of `daemon.terminal.{cols,rows}`) or pipes
    /// the agent when it is headless, and decides nothing else about it.
    /// left in `src/frontend/squad/` is wrong).
    fn leader_frontend(
        &self,
        task: &str,
        run_id: &crate::data::fs::RunId,
        run_log_dir: &Path,
        label: &str,
        mount_scope: MountScopeDecision,
        interaction: InteractionDecision,
    ) -> Result<Box<dyn AgentFrontend>, CommandError>;

    /// A frontend for executing the generated workflow. `mount_scope` is the
    /// scope captured when the task was created; the frontend must answer
    /// the mount-scope question with it and never widen it.
    fn workflow_frontend(
        &self,
        task: &str,
        run_id: &crate::data::fs::RunId,
        run_log_dir: &Path,
        mount_scope: MountScopeDecision,
        interaction: InteractionDecision,
    ) -> Result<Box<dyn ExecWorkflowCommandFrontend>, CommandError>;
}

/// The leader agent and model one evaluation will run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLeader {
    pub agent: String,
    pub model: Option<String>,
}

/// Every agent a directory-workspace task might launch a container for, in a
/// stable order: the task's own agent, the configured default leader, the
/// session default, and the whole configured agent pool.
///
/// The pool matters as much as the leader: the leader's *generated workflow*
/// picks its step agents from that listing, and every one of them needs a
/// Dockerfile in the task root to validate and to build.
pub fn directory_workspace_agents(
    task: &Task,
    default_leader: Option<&str>,
    agents_to_models: Option<&std::collections::HashMap<String, Vec<String>>>,
    session_default_agent: Option<&str>,
) -> Vec<String> {
    let mut agents: Vec<String> = Vec::new();
    let mut push = |candidate: Option<String>| {
        if let Some(value) = candidate {
            if !value.is_empty() && !agents.contains(&value) {
                agents.push(value);
            }
        }
    };
    push(task.agent.clone());
    push(default_leader.map(|spec| {
        spec.split_once("::")
            .map(|(agent, _)| agent)
            .unwrap_or(spec)
            .to_string()
    }));
    push(session_default_agent.map(str::to_string));
    if let Some(pool) = agents_to_models {
        let mut names: Vec<&String> = pool.keys().collect();
        names.sort();
        for name in names {
            push(Some(name.clone()));
        }
    }
    agents
}

/// What one run's leader verdict tells the evaluator to do.
///
/// The mapping is the load-bearing half of WI 0106 §6d: `workflow.toml`'s mere
/// presence is no longer evidence of anything, because the durable workspace
/// keeps one across runs and the leader may legitimately reuse it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictDecision {
    /// Validate whatever `workflow.toml` is now on disk — freshly written or
    /// reused from an earlier run — and execute it.
    RunGeneratedWorkflow { reason: Option<String> },
    /// The task's triggering condition was not met this run.
    NotTriggered { reason: Option<String> },
    /// The run did not follow the verdict protocol at all.
    Failed(String),
}

/// Map a run's verdict-file read to the evaluator's outcome.
///
/// * absent or unparseable → [`VerdictDecision::Failed`]. A missing verdict is
///   a broken run (the leader ignored the protocol, crashed, or was killed),
///   never evidence of a legitimately-unmet condition, so it backs off and
///   alerts like any other evaluation failure rather than going silent.
/// * `{"triggered": false}` → [`VerdictDecision::NotTriggered`], **even when a
///   `workflow.toml` from an earlier triggered run is still on disk**.
/// * `{"triggered": true}` → [`VerdictDecision::RunGeneratedWorkflow`].
pub fn decide_from_verdict(
    verdict: Result<crate::engine::squad::RunVerdict, crate::engine::squad::VerdictError>,
) -> VerdictDecision {
    match verdict {
        Err(error) => VerdictDecision::Failed(error.to_string()),
        Ok(verdict) if verdict.triggered => VerdictDecision::RunGeneratedWorkflow {
            reason: verdict.reason,
        },
        Ok(verdict) => VerdictDecision::NotTriggered {
            reason: verdict.reason,
        },
    }
}

/// The error text for a leader that exited non-zero on its own, or `None`
/// when the exit is not a failure (WI 0112 Part 6).
///
/// The rule: a container that exits non-zero *on its own* fails the run; a
/// container the yolo countdown killed does not. `killed_by_countdown` is the
/// launcher's word on which of those a 137 was — the exit code alone cannot
/// tell them apart.
pub fn leader_exit_failure(
    exit_code: i32,
    killed_by_countdown: bool,
    log_path: &Path,
) -> Option<String> {
    if exit_code == 0 || killed_by_countdown {
        return None;
    }
    Some(format!(
        "leader agent exited with code {exit_code} (log: {})",
        log_path.display()
    ))
}

/// The reason recorded when the countdown killed a leader that never wrote a
/// verdict.
pub const LEADER_IDLE_KILL_REASON: &str =
    "leader idle: killed by the yolo countdown before writing a verdict";

/// Decide a first-attempt leader run from its exit *and* its verdict (WI
/// 0112 Part 6), in this order:
///
/// 1. non-zero exit that was not the countdown's kill → `Failed`, whatever
///    the verdict says — a crashing leader is a real error even after a
///    valid `triggered: true`;
/// 2. countdown kill with no verdict on disk → `NotTriggered` with
///    [`LEADER_IDLE_KILL_REASON`], no backoff — the leader went idle before
///    doing anything, which is not a failure;
/// 3. otherwise the verdict decides exactly as [`decide_from_verdict`], with
///    a protocol failure's message suffixed by the leader's log path.
pub fn decide_leader_outcome(
    exit_code: i32,
    killed_by_countdown: bool,
    verdict: Result<crate::engine::squad::RunVerdict, crate::engine::squad::VerdictError>,
    log_path: &Path,
) -> VerdictDecision {
    if let Some(error) = leader_exit_failure(exit_code, killed_by_countdown, log_path) {
        return VerdictDecision::Failed(error);
    }
    if killed_by_countdown && matches!(verdict, Err(crate::engine::squad::VerdictError::Missing(_)))
    {
        return VerdictDecision::NotTriggered {
            reason: Some(LEADER_IDLE_KILL_REASON.to_string()),
        };
    }
    match decide_from_verdict(verdict) {
        VerdictDecision::Failed(error) => {
            VerdictDecision::Failed(format!("{error} (log: {})", log_path.display()))
        }
        decision => decision,
    }
}

/// Give a failed run the reason from its verdict file, when the leader wrote
/// a readable one before the run failed.
///
/// Every failure path — a crashing leader, a workflow that never validated,
/// an execution error — funnels through here, so the reason is recorded no
/// matter where the run went wrong. A missing or unparseable verdict simply
/// leaves the reason empty; the failure's own error already says why.
pub fn with_verdict_reason_on_failure(
    outcome: EvaluationOutcome,
    run_log_dir: &Path,
) -> EvaluationOutcome {
    match outcome {
        EvaluationOutcome::Failed {
            error,
            reason: None,
        } => EvaluationOutcome::Failed {
            error,
            reason: read_verdict(run_log_dir)
                .ok()
                .and_then(|verdict| verdict.reason),
        },
        outcome => outcome,
    }
}

/// Resolve the leader agent/model for one task.
///
/// Precedence, highest first:
/// 1. the task's own `agent` / `model` columns;
/// 2. `squad.defaultLeader` (`agent::model`) and `squad.agentsToModels`;
/// 3. the session's resolved `default_agent` (flags → repo → global config).
///
/// `agentsToModels` is a default *pool*, not an allowlist: a task-level
/// agent that is absent from it still wins. When an agent is chosen without a
/// model, `agentsToModels` supplies that agent's first configured model.
pub fn resolve_leader(
    task: &Task,
    default_leader: Option<&str>,
    agents_to_models: Option<&std::collections::HashMap<String, Vec<String>>>,
    session_default_agent: Option<&str>,
) -> Result<ResolvedLeader, CommandError> {
    let fallback = default_leader.map(parse_leader_flag).transpose()?;

    let agent = task
        .agent
        .clone()
        .or_else(|| fallback.as_ref().map(|spec| spec.agent.clone()))
        .or_else(|| session_default_agent.map(str::to_string))
        .ok_or_else(|| {
            CommandError::Other(format!(
                "task {:?} has no agent: set the task's agent, \
                 squad.defaultLeader, or a global defaultAgent",
                task.name
            ))
        })?;

    // The model follows whichever level supplied it, then the configured pool
    // for the chosen agent.
    let model = task.model.clone().or_else(|| {
        fallback
            .as_ref()
            .filter(|spec| spec.agent == agent)
            .map(|spec| spec.model.clone())
            .or_else(|| {
                agents_to_models
                    .and_then(|map| map.get(&agent))
                    .and_then(|models| models.first().cloned())
            })
    });

    Ok(ResolvedLeader { agent, model })
}

/// Evaluates one task end to end.
#[derive(Clone)]
pub struct LocalTaskEvaluator {
    engines: Engines,
    env: EnvSnapshot,
    frontends: Arc<dyn SquadRunFrontends>,
    /// The daemon's live `daemon` settings, read at the start of each run
    /// (WI 0141). `None` reads `engines.global_config`.
    daemon_settings: Option<Arc<dyn Fn() -> DaemonSettings + Send + Sync>>,
}

impl LocalTaskEvaluator {
    pub fn new(engines: Engines, env: EnvSnapshot, frontends: Arc<dyn SquadRunFrontends>) -> Self {
        Self {
            engines,
            env,
            frontends,
            daemon_settings: None,
        }
    }

    /// Read `daemon.features.squad.interaction` and
    /// `daemon.terminal.{cols,rows}` live (the daemon passes its reloadable
    /// config), so a change applies to the next run's spawns.
    pub fn with_daemon_settings(
        mut self,
        source: Arc<dyn Fn() -> DaemonSettings + Send + Sync>,
    ) -> Self {
        self.daemon_settings = Some(source);
        self
    }

    fn daemon_settings(&self) -> DaemonSettings {
        match &self.daemon_settings {
            Some(source) => source(),
            None => DaemonSettings::from_merged(
                &self
                    .engines
                    .global_config
                    .daemon
                    .clone()
                    .unwrap_or_default(),
            ),
        }
    }

    /// The run's interaction (WI 0141): `daemon.features.squad.interaction`.
    /// A task carries no `exec.interaction` of its own today, so nothing
    /// requests an override and nothing can be refused; when one exists it
    /// is passed as `requested` and `allowOverride` applies.
    fn interaction(&self) -> InteractionDecision {
        let settings = self.daemon_settings();
        resolve_interaction(InteractionSlot::Squad, None, &settings)
            .expect("no override is requested, so none can be refused")
    }

    /// Open a session rooted at the task's captured mount scope. The scope
    /// is read from the stored task and never recomputed or widened.
    ///
    /// For a [`MountScope::Directory`] task the effective root is a plain
    /// directory, so there is no git root to resolve: the session is opened
    /// with the directory standing in as its own root — the same non-git
    /// fallback `Session::open_at_git_root` already serves elsewhere. For a
    /// repository-backed task the git root is resolved for real, so a
    /// repository that has been deleted, moved, or de-initialised since the
    /// task was created fails loudly here rather than silently degrading into
    /// a direct mount of a path that is no longer a repository.
    fn open_session(&self, task: &Task) -> Result<Session, CommandError> {
        if !task.repo_scope.is_dir() {
            return Err(CommandError::Other(format!(
                "task {:?} is bound to {}, which no longer exists or is not a directory",
                task.name,
                task.repo_scope.display()
            )));
        }
        let mut session = TaskPrerequisitePlan::for_task(task)
            .open_session(&self.engines, Some(self.env.clone()))?;
        // The task's own config file is a config layer for everything this
        // session runs; env and `--set` still sit above it.
        let task_file = crate::data::fs::SquadPaths::from_env(&self.env)
            .and_then(|paths| paths.task_config_file(&task.name))
            .and_then(|path| {
                crate::data::config::ConfigFile::load(&path, crate::data::config::FileKind::Task)
            })
            .map_err(CommandError::Data)?;
        session
            .set_task_config(task_file)
            .map_err(CommandError::Data)?;
        Ok(session)
    }

    /// Prepare a directory task's images for this run from its task-owned
    /// context, before its leader, and pin them on `session` (WI 0105).
    ///
    /// Brackets the work in [`ImagePreparationEvent`]s: `BuildStarted` per
    /// actual build, `Stale` per kept image, and one `PreparationFinished`
    /// whatever the result. Returns `None` on a runtime that runs no images.
    ///
    /// Public so the image-preparation journey is testable through the
    /// evaluator without launching a leader.
    pub async fn prepare_run_images(
        &self,
        request: &EvaluationRequest,
        session: &mut Session,
        context: &crate::data::fs::squad_paths::TaskImageContext,
        sink: &mut dyn UserMessageSink,
        build_logs: &mut SquadBuildLogs,
    ) -> Result<Option<PreparedImages>, CommandError> {
        let task = &request.task;
        // The folder the run mounts at `/awman/context/workflow` must be the
        // folder its images are built from.
        if std::fs::canonicalize(&request.task_dir).ok()
            != std::fs::canonicalize(context.root()).ok()
        {
            return Err(CommandError::Other(format!(
                "task {:?}: its workspace {} is not its image context {}",
                task.name,
                request.task_dir.display(),
                context.root().display()
            )));
        }
        let agents = directory_workspace_agents(
            task,
            request.default_leader.as_deref(),
            request.agents_to_models.as_ref(),
            session.default_agent().map(|a| a.as_str()),
        );
        let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
        let prepared = prepare_task_images(
            &self.engines,
            session,
            task,
            context,
            &agents,
            sink,
            Some(build_logs),
        )
        .await
        .map_err(|error| match build_logs.last_failure() {
            Some(path) => CommandError::Other(format!("{error} (build log: {})", path.display())),
            None => error,
        })?;
        if let Some(prepared) = &prepared {
            report_stale(&request.progress, &request.run_id, &prepared.warnings);
            for (name, image) in std::iter::once(("project", &prepared.project))
                .chain(prepared.agents.iter().map(|(a, i)| (a.as_str(), i)))
            {
                tracing::info!(
                    task = %task.name,
                    run_id = %request.run_id,
                    image = %image.tag,
                    role = name,
                    outcome = ?image.outcome,
                    "squad task image prepared"
                );
            }
            session.set_lease_images(prepared.binding());
        }
        Ok(prepared)
    }

    async fn evaluate_inner(
        &self,
        request: &EvaluationRequest,
    ) -> Result<EvaluationOutcome, CommandError> {
        // Defence in depth: the real refusal happens at daemon startup and at
        // task creation, so reaching here under a sandbox tier means
        // something is mis-wired.
        require_container_tier(&self.engines)?;

        let task = &request.task;
        let seed = self.open_session(task)?;
        let job = super::project::load(&self.env, &task.id)?;
        let admitted = job
            .as_ref()
            .map(|job| {
                crate::command::worker::project::resume_all(
                    &seed,
                    job,
                    &crate::command::project::session::BindingAuthorizer::LocalOwner,
                    &self.engines,
                )
            })
            .transpose()?;
        let mut session = admitted.as_ref().map(|a| a.session.clone()).unwrap_or(seed);
        let workspace_plan = admitted
            .as_ref()
            .map(|a| Arc::new(a.snapshot.plan().clone()));
        let workspace_access = workspace_plan
            .as_ref()
            .map(|p| p.access())
            .unwrap_or_default();
        let launch_engine = crate::command::commands::workspace_access::agent_engine_for(
            workspace_access,
            &self.engines.agent_engine,
        );
        let _project_leases = crate::command::project::agent_launch::leases(
            &session,
            workspace_plan.as_deref(),
            self.engines.runtime.as_ref(),
        )?;
        // One decision per run: every agent this run spawns (leader, repairs,
        // workflow steps) runs the same way, sized as configured now.
        let interaction = self.interaction();
        let git_root = session.git_root().to_path_buf();
        let trusted_git_source = session
            .is_git_repo()
            .then(|| {
                self.engines
                    .git_engine
                    .capture_workflow_git_source(&git_root)
            })
            .transpose()?;

        let mut sink = TracingSink::new(&task.name);
        // Raw container image build output goes to per-build files under
        // `<squad root>/builds/<task>/`, never into the daemon log; the daemon
        // log gets one lifecycle line per build naming the file instead.
        let mut build_logs = SquadBuildLogs::new(&self.env, &task.name, &request.run_id)?
            .with_progress(Arc::clone(&request.progress));

        // WI 0105: a directory task's images come from its task-owned image
        // context, never from a custom task's runtime workspace (a custom
        // non-Git task's) and never from a parent of either. Git-backed tasks
        // keep their repository. `git_root` keeps its other meanings
        // (session, worktree, workflow state).
        let image_source = if session.project().is_some() {
            ImageSource::Repository {
                git_root: session.setup_root().path().to_path_buf(),
            }
        } else {
            image_source_for(
                task,
                &crate::data::fs::SquadPaths::from_env(&self.env).map_err(CommandError::Data)?,
                &session,
            )?
        };
        let image_root = image_source.root().to_path_buf();
        let prepared = match image_source.task_context() {
            Some(context) => {
                self.prepare_run_images(request, &mut session, context, &mut sink, &mut build_logs)
                    .await?
            }
            None => None,
        };

        let dockerfiles = crate::data::RepoDockerfilePaths::new(&image_root);
        let (available_agents, warnings) = self
            .engines
            .agent_engine
            .filter_available_agents(&session, dockerfiles.discover_agent_dockerfiles());
        for warning in warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }

        // The agent listing the leader sees: the configured pool where one is
        // set (validated against the repo's Dockerfiles), else discovery.
        let agents_section = match request
            .agents_to_models
            .as_ref()
            .filter(|map| !map.is_empty())
        {
            Some(map) => {
                let mut warnings = Vec::new();
                let effective = build_effective_agents_to_models(
                    map,
                    &available_agents,
                    MissingDockerfilePolicy::Fail,
                    "squad.agentsToModels",
                    &mut warnings,
                )?;
                for warning in warnings {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: warning,
                    });
                }
                format_agents_with_models(&effective)
            }
            None => format_available_agents(&available_agents),
        };

        let leader = resolve_leader(
            task,
            request.default_leader.as_deref(),
            request.agents_to_models.as_ref(),
            session.default_agent().map(|a| a.as_str()),
        )?;
        let agent = AgentName::new(leader.agent.clone()).map_err(CommandError::Data)?;
        // The policy step every launch uses, before any image, overlay or
        // credential work. The leader runs under squad's implied yolo, which
        // never authorizes a strict-mode agent and is not in effect for an
        // agent with no yolo flags.
        let leader_policy = crate::command::commands::LaunchPolicy::for_session(&session)
            .resolve_agent_policy(
                crate::command::commands::launch_policy::AgentPolicyRequest {
                    agent: &agent,
                    plan: false,
                    yolo: crate::command::commands::launch_policy::ModeRequest {
                        value: true,
                        explicit: false,
                    },
                    auto: Default::default(),
                    requested_access: workspace_access,
                    launch: crate::command::commands::launch_policy::LaunchModeDecision::Stdio,
                    allow_docker: false,
                    non_interactive: interaction.is_headless(),
                    model_requested: leader.model.is_some(),
                },
                &self.engines.agent_engine,
            )
            .map_err(|e| {
                crate::command::commands::workflow_admission::name_refusal(e, "squad leader")
            })?;
        for notice in &leader_policy.notices {
            sink.write_message(notice.clone());
        }
        // Tell the scheduler which agent/model this run actually uses, so its
        // running-agent log reports the resolution rather than re-deriving it
        // (F-46).
        request.progress.leader_resolved(
            &task.name,
            leader.agent.as_str(),
            leader.model.as_deref(),
        );
        // WI 0110: build an image for every agent in the task's effective pool,
        // not just the leader's. The leader picks its generated workflow's step
        // agents from the listing it was shown, so an unbuilt pool agent would
        // otherwise cost a build in the middle of the run — or, for a pool
        // configured after the workspace was scaffolded, fail validation. The
        // leader's own image is built first so it starts as soon as it can.
        //
        // On a building runtime `ensure_agent_image*` is an `image_exists` fast
        // path. On an importing runtime (builtin) every pool agent goes through
        // provenance-checked acquisition, which for an installed image from an
        // unchanged source is a cache hit; an image from a different source is
        // re-acquired. It starts with `BuildPolicy::ImportOnly`; a missing
        // Apple Containers content blob can trigger one source-matched rebuild
        // when the builtin builder is enabled.
        let mut pool_agents = vec![agent.as_str().to_string()];
        if let Some(map) = request.agents_to_models.as_ref() {
            let mut names: Vec<&String> = map.keys().collect();
            names.sort();
            for name in names {
                if !pool_agents.contains(name) && available_agents.iter().any(|(a, _)| a == name) {
                    pool_agents.push(name.clone());
                }
            }
        }
        match &prepared {
            None if admitted.is_some() => {}
            // WI 0105: a directory task's whole set was prepared above, before
            // the leader; nothing is refreshed or built again in this run.
            Some(prepared) => {
                for pool_agent in &pool_agents {
                    prepared.require(pool_agent)?;
                }
            }
            None => {
                let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
                // WI 0163: rebuild the task workspace's stale (or unlabeled)
                // named images once for the whole pool; a failed rebuild keeps
                // the previous image and is logged as an `image_stale` warning.
                let refresh = refresh_stale_workflow_images(
                    &self.engines,
                    &session,
                    &pool_agents,
                    &mut sink,
                    Some(&mut build_logs),
                )
                .await?;
                report_stale(&request.progress, &request.run_id, &refresh.warnings);
                for pool_agent in &pool_agents {
                    ensure_agent_image_with_build_output(
                        &self.engines,
                        &image_root,
                        &dockerfiles,
                        pool_agent,
                        &session,
                        &mut sink,
                        Some(&mut build_logs),
                    )
                    .await?;
                }
            }
        }

        // The overlay set is collected once, here, and reused for the prompt
        // and for every launch below — so the inventory the leader is shown is
        // literally the set its container is started with, not a second
        // resolution that could drift from it (WI 0117).
        let collected = collect_task_overlays(&session, task)?;
        let policy = crate::command::commands::LaunchPolicy::for_session(&session)
            .with_git(&self.engines.git_engine)
            .with_workspace_access(workspace_access);
        policy.require_context_scopes(&collected.context_overlays)?;
        let (resolved_contexts, context_prompt) = if let Some(admitted) = &admitted {
            policy
                .with_context_identities(admitted.contexts.clone())
                .resolve_context_overlays(
                    &collected
                        .context_overlays
                        .iter()
                        .filter(|c| c.scope != ContextScope::Workflow)
                        .cloned()
                        .collect::<Vec<_>>(),
                    &agent,
                    None,
                    None,
                    &mut sink,
                )?
        } else {
            (Vec::new(), None)
        };
        if let Some(plan) = &workspace_plan {
            crate::command::project::launch_plan::preflight_project_agent(
                plan,
                &launch_engine,
                &session,
                &agent,
                crate::data::config::LaunchMode::Stdio,
            )?;
        }

        // WI 0105: a directory task is told where its task-owned recipes are
        // and that edits apply from the next run's preparation.
        let image_recipes = prepared.as_ref().map(|prepared| {
            let agents: Vec<String> = prepared.agents.keys().cloned().collect();
            let same_directory = std::fs::canonicalize(&task.repo_scope).ok()
                == std::fs::canonicalize(&prepared.image_root).ok();
            ImageRecipePrompt::at(TASK_DIR_CONTAINER_PATH, &agents, same_directory)
        });
        // `guidance` is additive and never overridden by a task, so it is
        // rendered into every leader prompt regardless of which level supplied
        // the agent and model.
        let prompt = build_squad_leader_prompt(
            &task.name,
            &task.description,
            workspace_plan
                .as_ref()
                .map(|p| p.primary_cwd().to_str().expect("validated guest path"))
                .unwrap_or(crate::data::workspace::WORKSPACE_GUEST_PATH),
            &agents_section,
            &overlay_inventory(&collected),
            &format!("{RUN_DIR_CONTAINER_PATH}/{VERDICT_FILE_NAME}"),
            request.guidance.as_deref(),
            image_recipes.as_ref(),
        );
        // Gaps in the task's workflow prerequisites reach the leader the same way
        // missing `env()` names do, so it does not design a step that will fail.
        let prompt = with_prerequisite_summary(prompt, &self.engines, &session, task);

        // The squad daemon resolves the same credentials a foreground launch
        // would. A daemon without access to them (for example, started where
        // the keychain is locked) fails the evaluation with that reason.
        // The credentials step every launch shares (refreshed near expiry).
        let credentials = {
            let (engines, launch_engine, session, plan, leader) = (
                self.engines.clone(),
                Arc::clone(&launch_engine),
                session.clone(),
                workspace_plan.clone(),
                agent.clone(),
            );
            tokio::task::spawn_blocking(move || {
                crate::command::launch::credentials::launch_credentials(
                    &engines,
                    &launch_engine,
                    &session,
                    plan.as_deref(),
                    &leader,
                )
            })
            .await
            .map_err(|e| CommandError::Other(format!("resolving credentials failed: {e}")))?
            .map_err(|e| {
                crate::engine::error::EngineError::Other(format!(
                    "squad leader '{}': cannot resolve agent credentials in the squad daemon: {e}",
                    agent.as_str()
                ))
            })?
        };
        if let Some(warning) = &credentials.warning {
            tracing::warn!(task = %task.name, "squad leader: {warning}");
        }
        let credentials = credentials.credentials;
        let identity = crate::engine::squad::launcher::SquadContainerIdentity::new(
            task.name.clone(),
            session.id().to_string(),
        );

        let generated_path = request.task_dir.join("workflow.toml");
        // Each generated workflow is admitted with the flags it will run
        // with, so the leader repairs every refusal before the run starts.
        let run_flags = squad_workflow_flags(&generated_path, task, interaction);
        let admission = crate::command::commands::workflow_admission::WorkflowAdmission::new(
            &session,
            &run_flags,
            &self.engines,
            None,
            workspace_access,
        )?;
        let mut repair = WorkflowRepairLoop::new(generated_path.clone(), prompt);

        // The first attempt's verdict reason, kept for the run row once the
        // workflow has run. Repair attempts never re-decide, so never replace it.
        let mut verdict_reason: Option<String> = None;
        let workflow = loop {
            let label = repair.label();
            tracing::info!(
                task = %task.name,
                run_id = %request.run_id,
                attempt = %label,
                agent = %agent.as_str(),
                model = ?leader.model,
                "squad evaluation container launching"
            );
            let mut run_options = self.leader_run_options(
                repair.prompt(),
                leader.model.as_deref(),
                &image_root,
                agent.as_str(),
                &request.task_dir,
                &request.run_log_dir,
                &collected,
            );
            // Headless squad runs (WI 0141) launch the leader in print mode,
            // piped, like a pushed headless command.
            run_options.non_interactive = interaction.is_headless();
            run_options.workspace_plan = workspace_plan.clone();
            run_options.system_prompt = context_prompt.clone();
            run_options
                .context_overlays
                .extend(resolved_contexts.clone());
            if let Some(admitted) = &admitted {
                run_options.image_tag_override = Some(
                    admitted
                        .snapshot
                        .image_for(agent.as_str())
                        .ok_or(CommandError::ProjectPlanMissing)?
                        .identity
                        .clone(),
                );
            }
            run_options.yolo = leader_policy.yolo.then_some(YoloMode::Enabled);
            run_options.auto = leader_policy
                .auto
                .then_some(crate::engine::container::options::AutoMode::Enabled);
            // The shared build step: notices, the identity stamp, the build,
            // then the facts of what was built.
            let instance = crate::command::launch::build_agent(
                &self.engines,
                crate::command::launch::BuildRequest {
                    agent: &agent,
                    run_opts: &run_options,
                    session: &session,
                    launch_engine: &launch_engine,
                    credentials: &credentials,
                    policy: Some(&leader_policy.policy),
                    access: workspace_access,
                    step: None,
                    facts: crate::data::launch_metadata::LaunchFacts::agent(
                        agent.clone(),
                        run_options.model.clone(),
                    )
                    .on_runtime(self.engines.runtime.runtime_kind())
                    .via(run_options.launch_mode),
                    squad: Some(&identity),
                },
                &mut sink,
            )?;
            let exit = SquadAgentLauncher::run_leader(
                LeaderRunSpec {
                    instance,
                    task_name: task.name.clone(),
                    task_dir: request.task_dir.clone(),
                },
                self.frontends.leader_frontend(
                    &task.name,
                    &request.run_id,
                    &request.run_log_dir,
                    &label,
                    mount_scope_decision(task.mount_scope),
                    interaction,
                )?,
            )
            .await
            .map_err(CommandError::from)?;
            // The leader precedes ExecWorkflowCommand's own preflight.
            // Reject redirected metadata before repair or workflow launches
            // can adopt it as their trusted baseline.
            if let Some(source) = &trusted_git_source {
                self.engines
                    .git_engine
                    .ensure_workflow_git_source_unchanged(source)?;
            }
            // The leader's own output lives here (the unattended frontend
            // opened it when the container started); every line about this
            // attempt names it so a failure can be debugged from the log.
            let log_path = request
                .run_log_dir
                .join(format!("{}.log", exit.container_name));
            tracing::info!(
                task = %task.name,
                run_id = %request.run_id,
                attempt = %label,
                exit_code = exit.exit.exit_code,
                log_path = %log_path.display(),
                "squad evaluation container finished"
            );
            if exit.killed_by_countdown {
                tracing::warn!(
                    task = %task.name,
                    run_id = %request.run_id,
                    attempt = %label,
                    log_path = %log_path.display(),
                    "squad evaluation leader was killed by the yolo countdown"
                );
            }

            // WI 0112 Part 6: a leader that exits non-zero on its own fails
            // the run on every attempt, repair attempts included. A countdown
            // kill is exempt — it is the engine's normal auto-advance.
            if let Some(error) =
                leader_exit_failure(exit.exit.exit_code, exit.killed_by_countdown, &log_path)
            {
                tracing::error!(
                    task = %task.name,
                    run_id = %request.run_id,
                    attempt = %label,
                    exit_code = exit.exit.exit_code,
                    log_path = %log_path.display(),
                    "squad evaluation leader failed: {error}"
                );
                return Ok(EvaluationOutcome::Failed {
                    error,
                    reason: None,
                });
            }

            // The leader's verdict for *this* run is the authority on whether
            // the task triggered. `workflow.toml`'s mere presence is not: the
            // task workspace is durable, so one may be left over from an
            // earlier triggered run, and the leader is explicitly allowed to
            // reuse it rather than rewrite it.
            //
            // Only the first attempt consults the verdict. A repair attempt is
            // by definition re-running a leader that already said "triggered",
            // so its job is to fix validation, not to re-decide.
            if repair.is_first_attempt() {
                match decide_leader_outcome(
                    exit.exit.exit_code,
                    exit.killed_by_countdown,
                    read_verdict(&request.run_log_dir),
                    &log_path,
                ) {
                    // A run that did not follow the protocol is an error, not a
                    // silent "not triggered": it backs off and alerts like any
                    // other evaluation failure rather than going quiet forever.
                    VerdictDecision::Failed(error) => {
                        tracing::error!(
                            task = %task.name,
                            run_id = %request.run_id,
                            log_path = %log_path.display(),
                            "squad evaluation produced no usable verdict: {error}"
                        );
                        return Ok(EvaluationOutcome::Failed {
                            error,
                            reason: None,
                        });
                    }
                    VerdictDecision::NotTriggered { reason } => {
                        tracing::info!(
                            task = %task.name,
                            run_id = %request.run_id,
                            reason = reason.as_deref().unwrap_or("(none given)"),
                            stale_workflow_present = generated_path.exists(),
                            "squad evaluation decided not triggered"
                        );
                        return Ok(EvaluationOutcome::NotTriggered { reason });
                    }
                    VerdictDecision::RunGeneratedWorkflow { reason } => {
                        tracing::info!(
                            task = %task.name,
                            run_id = %request.run_id,
                            reason = reason.as_deref().unwrap_or("(none given)"),
                            "squad evaluation decided triggered"
                        );
                        verdict_reason = reason;
                    }
                }
            }

            match repair.record(validate_generated_workflow(
                &generated_path,
                &session,
                &dockerfiles,
                &admission,
                &mut sink,
            )) {
                RepairDecision::Accepted(workflow) => break *workflow,
                RepairDecision::Exhausted(message) => {
                    return Ok(EvaluationOutcome::Failed {
                        error: message,
                        reason: None,
                    });
                }
                RepairDecision::Retry { attempt, error } => {
                    tracing::warn!(
                        task = %task.name,
                        attempt,
                        "squad: generated workflow failed validation: {error}"
                    );
                }
            }
        };

        tracing::info!(
            task = %task.name,
            run_id = %request.run_id,
            workflow_path = %generated_path.display(),
            "squad workflow generated and validated"
        );

        // Build any missing step-agent images before execution, exactly as the
        // dynamic path does (WI-0092 §9b) — the generated workflow may pick
        // agents other than the leader. Build output goes to the per-build log
        // files, not the daemon log.
        let workflow_agents =
            crate::command::commands::exec_workflow::resolve_and_validate_workflow_agents(
                &workflow,
                &session,
                admission.default_agent().as_deref(),
                &dockerfiles,
            )
            .map_err(CommandError::Other)?;
        match &prepared {
            // WI 0105: one generation per run. A step agent the leader picked
            // that was not prepared fails here; it is never built mid-run.
            Some(prepared) => {
                for step_agent in &workflow_agents {
                    prepared.require(step_agent)?;
                }
            }
            None => {
                let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
                // A step agent outside the leader's pool was not covered by the
                // refresh above. Refresh its stale image here, where the build
                // is reported against this run (WI 0105), instead of leaving it
                // to the workflow's own preflight, which reports nothing to it.
                let outside_pool: Vec<String> = workflow_agents
                    .iter()
                    .filter(|step_agent| !pool_agents.contains(step_agent))
                    .cloned()
                    .collect();
                if !outside_pool.is_empty() {
                    let refresh = refresh_stale_workflow_images(
                        &self.engines,
                        &session,
                        &outside_pool,
                        &mut sink,
                        Some(&mut build_logs),
                    )
                    .await?;
                    report_stale(&request.progress, &request.run_id, &refresh.warnings);
                }
                for step_agent in &workflow_agents {
                    ensure_agent_image_with_build_output(
                        &self.engines,
                        &image_root,
                        &dockerfiles,
                        step_agent,
                        &session,
                        &mut sink,
                        Some(&mut build_logs),
                    )
                    .await?;
                }
            }
        }

        if admitted.is_some() {
            return Err(CommandError::ProjectRemoteMissing {reason:"project squad workflow execution requires the shared admitted-snapshot workflow input".into()});
        }

        // Record the engine's own state file on the run row *before* the
        // workflow starts, so the daemon's workflow route can serve live state.
        let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
        let uses_worktree = task.uses_worktree();
        let state_path = self.workflow_state_path(
            &git_root,
            &workflow_name,
            uses_worktree,
            &request.run_log_dir,
        )?;
        request
            .progress
            .workflow_started(&request.run_id, &generated_path, &state_path);
        tracing::info!(
            task = %task.name,
            run_id = %request.run_id,
            workflow_path = %generated_path.display(),
            workflow_state_path = %state_path.display(),
            "squad workflow starting"
        );

        let outcome = self
            .execute_generated_workflow(request, session, &generated_path, interaction)
            .await?;

        tracing::info!(
            task = %task.name,
            run_id = %request.run_id,
            exit_code = ?outcome.exit_code,
            "squad workflow finished"
        );

        Ok(EvaluationOutcome::WorkflowExecuted {
            reason: verdict_reason,
            workflow_path: generated_path,
            workflow_state_path: Some(state_path),
            exit_code: outcome.exit_code,
        })
    }

    /// Execute the validated leader output through the ordinary workflow
    /// command, retaining the task's captured scope, policy and overlays.
    pub async fn execute_generated_workflow(
        &self,
        request: &EvaluationRequest,
        session: Session,
        generated_path: &Path,
        interaction: InteractionDecision,
    ) -> Result<crate::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError> {
        let session_has_prepared_images = session.lease_images().is_some();
        let task = &request.task;
        let uses_worktree = task.uses_worktree();
        // Stamp every generated-workflow step container with the same squad
        // identity the evaluation leader carries, so prefix discovery finds the
        // whole task's container set — not just the leader (BLOCKER-1).
        let squad_identity = crate::engine::squad::launcher::SquadContainerIdentity::new(
            task.name.clone(),
            session.id().to_string(),
        );
        if let Some(task_policy) = &task.prerequisites {
            let options = crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFlowOptions::for_session(
                &session, crate::command::dispatch::catalogue::FrontendKind::SQUAD_LOCAL, &Default::default(), None,
                crate::data::workflow_prerequisites::PrerequisiteOrigin::AssumedAll, None);
            crate::command::commands::workflow_prerequisites::check_task_widening(
                task_policy,
                &options.policy,
            )?;
        }
        let workflow_flags = squad_workflow_flags(generated_path, task, interaction);
        if session.project_membership().is_some() {
            return Err(CommandError::ProjectRemoteMissing {reason:"project squad workflow execution requires the shared admitted-snapshot workflow input".into()});
        }
        let mut command = ExecWorkflowCommand::new(workflow_flags, self.engines.clone(), session)
            .with_frontend_kind(crate::command::dispatch::catalogue::FrontendKind::SQUAD_LOCAL)
            .with_squad_identity(squad_identity)
            // Every step container also gets the durable task workspace at the
            // stable `context(workflow)` path, so a task's persistent data is
            // reachable from its workflow as well as from its leader.
            .with_task_workspace(request.task_dir.clone())
            // The task's captured scope decides which prerequisites the run
            // preflight and the generated workflow check (WI 0088).
            .with_prerequisite_scope(
                crate::command::commands::workflow_prerequisites::TaskPrerequisitePlan::for_task(
                    task,
                )
                .run_scope(),
            );
        if !uses_worktree {
            // No worktree means the engine's session is rooted at the task's
            // own mounted directory, which must survive every run untouched.
            // Keep awman's workflow-state bookkeeping — which is written,
            // rewritten and deleted every run — in this run's directory
            // instead. Must agree with `workflow_state_path` above, which is
            // what the run row records for the daemon's workflow route.
            command = command.with_workflow_state_root(request.run_log_dir.clone());
        }
        if task.mount_scope == MountScope::Directory && session_has_prepared_images {
            // WI 0105: setup/teardown containers use the project image
            // prepared from the task context, like the leader and the steps.
            // `prepare_run_images` checked that the context is `task_dir`.
            command = command.with_image_root(request.task_dir.clone());
        }
        let mut workflow_frontend = self.frontends.workflow_frontend(
            &task.name,
            &request.run_id,
            &request.run_log_dir,
            mount_scope_decision(task.mount_scope),
            interaction,
        )?;
        if task.prerequisites.is_none() && !TaskPrerequisitePlan::for_task(task).is_directory() {
            // A task created before workflow prerequisites existed (WI 0149):
            // "ask" resolves to deny here, and explicit step overlays still work.
            let notice = format!(
                "workflow prerequisite policy not set; run `awman squad edit {}` to configure",
                task.name
            );
            tracing::warn!(task = %task.name, "{notice}");
            workflow_frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: notice,
            });
        }
        command.run_with_frontend(workflow_frontend).await
    }

    /// The leader's run options: yolo (so an unattended agent never blocks on
    /// a permission prompt), interactive PTY mode (so attach reconnects to the
    /// real agent UI), the durable task workspace mounted read-write at the
    /// `context(workflow)` path, this run's directory mounted read-write so
    /// the leader can write its verdict, and the task's own overlays merged
    /// into the standing global/repo/`AWMAN_OVERLAYS` sources.
    ///
    /// The task workspace is mounted for *both* workspace modes: a
    /// custom-directory task gets its custom folder as the working tree and
    /// still gets `tasks/<name>/workspace/` at the same stable container path,
    /// so task-scoped persistent data survives across runs either way.
    #[allow(clippy::too_many_arguments)]
    fn leader_run_options(
        &self,
        prompt: &str,
        model: Option<&str>,
        image_git_root: &Path,
        agent: &str,
        task_dir: &Path,
        run_log_dir: &Path,
        collected: &CollectedOverlays,
    ) -> AgentRunOptions {
        // The run directory is a structural, always-on mount, not a
        // user-specified overlay: it is how the leader reports its verdict for
        // this run, and its container path is fixed and documented so the
        // prompt can name it outright.
        let run_mount = crate::engine::overlay::DirectorySpec {
            host: run_log_dir.to_string_lossy().into_owned(),
            container: RUN_DIR_CONTAINER_PATH.to_string(),
            permission: OverlayPermission::ReadWrite,
        };

        AgentRunOptions {
            yolo: Some(YoloMode::Enabled),
            yolo_authorized: false,
            non_interactive: false,
            initial_prompt: Some(prompt.to_string()),
            model: model.map(str::to_string),
            image_tag_override: Some(crate::data::image_tags::agent_image_tag(
                image_git_root,
                agent,
            )),
            env_passthrough: if collected.env_passthrough.is_empty() {
                None
            } else {
                Some(collected.env_passthrough.clone())
            },
            directory_overlays: collected.directories.clone(),
            ssh_directories: collected.ssh_directories.clone(),
            command_mounts: vec![run_mount],
            include_all_skills: collected.include_all_skills,
            named_skills: collected.named_skills.clone(),
            context_overlays: vec![ContextOverlay {
                scope: ContextScope::Workflow,
                host_path: task_dir.to_path_buf(),
                container_path: PathBuf::from(TASK_DIR_CONTAINER_PATH),
                permission: OverlayPermission::ReadWrite,
            }],
            ..Default::default()
        }
    }

    /// The engine's `WorkflowStateStore` file for the run that is about to
    /// start.
    ///
    /// A repository-backed task is worktree-isolated, so the engine's session —
    /// and therefore its state store — is rooted at the workflow's worktree,
    /// which is created and disposed of per run.
    ///
    /// A directory-workspace task has no worktree, and its mounted directory
    /// must survive every run untouched (WI 0106 §6a). The state store
    /// creates, rewrites and — because every scheduled run starts fresh —
    /// *deletes* its file, so it is rooted at this run's own
    /// `runs/<run-id>/` directory instead, which is new every run and
    /// therefore never carries state forward or erases anything the leader or
    /// its workflow wrote.
    fn workflow_state_path(
        &self,
        git_root: &Path,
        workflow_name: &str,
        uses_worktree: bool,
        run_log_dir: &Path,
    ) -> Result<PathBuf, CommandError> {
        if !uses_worktree {
            return Ok(directory_workspace_state_path(run_log_dir, workflow_name));
        }
        let lifecycle =
            crate::command::commands::worktree_lifecycle::WorktreeLifecycle::for_workflow(
                Arc::clone(&self.engines.git_engine),
                git_root.to_path_buf(),
                workflow_name,
            )?;
        let worktree = lifecycle.worktree_path().to_path_buf();
        // A linked worktree is its own git root; before it exists `resolve_root`
        // cannot say so, and the worktree path is the answer either way.
        let state_root = self
            .engines
            .git_engine
            .resolve_root(&worktree)
            .unwrap_or(worktree);
        Ok(WorkflowStateStore::at_git_root(state_root).state_path(None, workflow_name))
    }
}

#[async_trait]
impl TaskEvaluator for LocalTaskEvaluator {
    async fn evaluate(&self, request: EvaluationRequest) -> EvaluationOutcome {
        let mut evaluator = self.clone();
        evaluator.engines.runtime = Arc::new(
            crate::command::commands::api_server::owned_runtime::CommandOwnedRuntime::new(
                self.engines.runtime.clone(),
                "",
            )
            .with_owner(crate::data::terminal::TerminalOwnerInfo {
                owner: crate::data::terminal::TerminalOwner::Run(request.run_id.clone()),
                feature: crate::data::daemon_state::FeatureName::Squad,
                source: None,
                attempt: 1,
                allow_remote_input: false,
            }),
        );
        let outcome = match evaluator.evaluate_inner(&request).await {
            Ok(outcome) => outcome,
            // Never panic and never propagate: the scheduler records the error
            // and grows the task's backoff.
            Err(error) => EvaluationOutcome::Failed {
                error: error.to_string(),
                reason: None,
            },
        };
        with_verdict_reason_on_failure(outcome, &request.run_log_dir)
    }
}

/// Where a directory-workspace task's engine workflow-state file lives:
/// inside *this run's* `runs/<run-id>/` directory, never inside the durable
/// task workspace the run mounts.
///
/// The engine writes, rewrites and — since every scheduled squad run starts
/// fresh rather than resuming — deletes this file. Rooting it at the mounted
/// directory would put that create/delete cycle inside a directory WI 0106
/// §6a requires to survive every run untouched. A run-scoped directory is new
/// each run, so it can neither carry stale state forward nor erase anything
/// the leader or its workflow wrote.
fn directory_workspace_state_path(run_log_dir: &Path, workflow_name: &str) -> PathBuf {
    WorkflowStateStore::at_git_root(run_log_dir.to_path_buf()).state_path(None, workflow_name)
}

/// The task's fully-merged overlay set: its own `overlays` on top of the
/// standing global-config, repo-config and `AWMAN_OVERLAYS` sources.
///
/// Task overlays enter through the same slot `--overlay` uses, so they combine
/// under the existing precedence and collision rules rather than a second set
/// invented for squad. The result is used twice — to launch the leader, and to
/// tell the leader in its prompt what it actually has — and both must come from
/// this one resolution so they cannot disagree (WI 0117).
fn collect_task_overlays(
    session: &Session,
    task: &Task,
) -> Result<CollectedOverlays, CommandError> {
    let mut cli_typed = Vec::new();
    for spec in &task.overlays {
        cli_typed.extend(
            parse_overlay_list_with_env(spec, session.env()).map_err(|reason| {
                CommandError::InvalidOverlaySpec {
                    spec: spec.clone(),
                    reason,
                }
            })?,
        );
    }
    session
        .effective_config()
        .collected_overlays(cli_typed, None, None)
        .map_err(CommandError::from)
}

/// The flags a squad-generated workflow always run with: interactive PTY mode
/// (the daemon supplies a fixed terminal and attach reconnects to it), yolo
/// (never block on an approval prompt), the task's own overlays, and worktree
/// isolation for exactly the tasks that can have one.
///
/// `uses_worktree` comes from the task's captured scope, not from a per-run
/// filesystem probe. A repository-backed task is *always* worktree-isolated, so
/// two runs touching one repo cannot collide. A directory-workspace task never
/// is: there is no repository to branch a worktree from, so the workspace is
/// mounted directly — which takes the worktree lifecycle's existing
/// "no worktree requested" branch rather than a squad-specific bypass.
fn squad_workflow_flags(
    workflow_path: &Path,
    task: &Task,
    interaction: InteractionDecision,
) -> ExecWorkflowCommandFlags {
    let uses_worktree = task.uses_worktree();
    let overlays = &task.overlays;
    let prerequisites = task.prerequisites.clone().map(Box::new);
    ExecWorkflowCommandFlags {
        prerequisites: Default::default(),
        // The task's stored prerequisite decisions (WI 0149), layered under
        // flags and over the global `squad.workflows.prerequisites` block by
        // the one Layer 0 merge.
        squad_task_prerequisites: prerequisites,
        workflow: Some(workflow_path.to_path_buf()),
        work_item: None,
        non_interactive: interaction.is_headless(),
        plan: false,
        allow_docker: false,
        worktree: uses_worktree,
        yolo: true,
        yolo_authorized: false,
        auto: false,
        auto_explicit: false,
        agent: None,
        model: None,
        launch_mode: None,
        // The task's overlays enter through the same `--overlay` slot the CLI
        // uses, so every step container combines them with the standing
        // global/repo/env sources under the existing precedence rules.
        overlay: overlays.to_vec(),
        agent_flags: None,
        max_concurrent: None,
        dynamic: false,
        on_dirty_merge_target: None,
        on_merge_failure: None,
        on_existing_worktree: None,
        leader: None,
    }
}

/// Translate the stored mount scope into the answer the workflow frontend gives
/// when asked. The scope is captured at creation and is never widened here.
fn mount_scope_decision(scope: MountScope) -> MountScopeDecision {
    match scope {
        MountScope::GitRoot => MountScopeDecision::MountGitRoot,
        MountScope::Cwd => MountScopeDecision::MountCurrentDirOnly,
        // A directory workspace *is* the whole root: its working dir and its
        // "git root" are the same path, so the frontend is never actually
        // asked. Answering "mount the root" keeps the never-widen invariant
        // trivially true either way.
        MountScope::Directory => MountScopeDecision::MountGitRoot,
    }
}

/// Per-build log files for one run's container image builds, plus the
/// lifecycle lines the daemon log carries instead of the raw build stream.
///
/// Files live at `<squad root>/builds/<task>/<run-id>-<n>.log` — one file per
/// build that actually happens (`begin` is only called when an image is
/// missing, so an image-exists fast path never leaves an empty file behind).
pub struct SquadBuildLogs {
    task: String,
    paths: crate::data::fs::SquadPaths,
    run_id: String,
    seq: u32,
    current: Option<(std::path::PathBuf, std::fs::File)>,
    /// The log of the last build that failed, for the run's error.
    last_failure: Option<std::path::PathBuf>,
    /// Where an actual build start is reported (WI 0105).
    progress: Option<Arc<dyn crate::engine::squad::evaluator::RunProgress>>,
    run: crate::data::fs::RunId,
}

impl SquadBuildLogs {
    pub fn new(
        env: &EnvSnapshot,
        task: &str,
        run_id: &crate::data::fs::RunId,
    ) -> Result<Self, CommandError> {
        let paths = crate::data::fs::SquadPaths::from_env(env).map_err(CommandError::Data)?;
        Ok(Self {
            task: task.to_string(),
            paths,
            run_id: run_id.as_str().to_string(),
            seq: 0,
            current: None,
            last_failure: None,
            progress: None,
            run: run_id.clone(),
        })
    }

    /// Report every build that actually starts as
    /// [`ImagePreparationEvent::BuildStarted`]. `begin` is only called once a
    /// build is decided and its lease held, never for a reused image.
    pub fn with_progress(
        mut self,
        progress: Arc<dyn crate::engine::squad::evaluator::RunProgress>,
    ) -> Self {
        self.progress = Some(progress);
        self
    }

    /// The log file of the last build that failed in this run.
    pub fn last_failure(&self) -> Option<&Path> {
        self.last_failure.as_deref()
    }
}

impl BuildOutputTarget for SquadBuildLogs {
    fn begin(&mut self, image: &str) {
        self.seq += 1;
        if let Some(progress) = &self.progress {
            progress.image_preparation(
                &self.run,
                crate::engine::squad::evaluator::ImagePreparationEvent::BuildStarted {
                    image: image.to_string(),
                },
            );
        }
        // Layer 0 owns the directory, the filename and the create (F-47).
        match self.paths.build_log(&self.task, &self.run_id, self.seq) {
            Ok((path, file)) => {
                tracing::info!(
                    task = %self.task,
                    image,
                    log_path = %path.display(),
                    "squad container image build started"
                );
                self.current = Some((path, file));
            }
            Err(error) => {
                // The build still proceeds; its output is simply dropped
                // rather than rerouted into the daemon log.
                tracing::error!(
                    task = %self.task,
                    image,
                    error = %error,
                    "squad failed to open container image build log"
                );
            }
        }
    }

    fn line(&mut self, line: &str) {
        use std::io::Write;
        if let Some((_, file)) = self.current.as_mut() {
            let _ = writeln!(file, "{line}");
        }
    }

    fn finish(&mut self, image: &str, error: Option<&str>) {
        use std::io::Write;
        let path = self.current.take().map(|(path, mut file)| {
            let _ = file.flush();
            path
        });
        if error.is_some() {
            self.last_failure = path.clone();
        }
        let log_path = path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(no log file)".to_string());
        match error {
            None => tracing::info!(
                task = %self.task,
                image,
                log_path,
                "squad container image build finished"
            ),
            Some(error) => tracing::error!(
                task = %self.task,
                image,
                log_path,
                error,
                "squad container image build failed"
            ),
        }
    }
}

/// A `UserMessageSink` for the unattended path: messages go to the daemon log.
struct TracingSink {
    task: String,
}

impl TracingSink {
    fn new(task: &str) -> Self {
        Self {
            task: task.to_string(),
        }
    }
}

/// The squad daemon has no agent windows: launch reports are its log lines.
impl crate::command::launch::LaunchReports for TracingSink {}

impl UserMessageSink for TracingSink {
    fn write_message(&mut self, message: UserMessage) {
        match message.level {
            MessageLevel::Error => {
                tracing::error!(task = %self.task, "{}", message.text)
            }
            MessageLevel::Warning => {
                tracing::warn!(task = %self.task, "{}", message.text)
            }
            _ => tracing::info!(task = %self.task, "{}", message.text),
        }
    }
    fn replay_queued(&mut self) {}
    /// A failed refresh kept the previous image (the WI 0163 fallback). It
    /// is logged as stale — never as fresh or rebuilt. The run's progress gets
    /// the same warnings from the preparation result (`report_stale`).
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        tracing::warn!(
            task = %self.task,
            image = %warning.image,
            expected_inputs = %warning.expected_inputs,
            installed_inputs = ?warning.installed_inputs,
            reason = %warning.reason,
            "image is stale: {} failed; this run keeps the previously installed image",
            warning.build
        );
    }
}

/// Report each kept stale image to the run's progress (WI 0105), from the
/// preparation's own result so it never depends on which sink ran it.
fn report_stale(
    progress: &Arc<dyn crate::engine::squad::evaluator::RunProgress>,
    run_id: &crate::data::fs::RunId,
    warnings: &[crate::data::execution_event::ImageStaleWarning],
) {
    for warning in warnings {
        progress.image_preparation(
            run_id,
            crate::engine::squad::evaluator::ImagePreparationEvent::Stale {
                image: warning.image.clone(),
                reason: warning.reason.clone(),
            },
        );
    }
}

/// Sends [`ImagePreparationEvent::PreparationFinished`] exactly once when
/// dropped, so a failed or cancelled preparation still ends its phase.
struct PreparationGuard {
    progress: Arc<dyn crate::engine::squad::evaluator::RunProgress>,
    run_id: crate::data::fs::RunId,
}

impl PreparationGuard {
    fn new(
        progress: &Arc<dyn crate::engine::squad::evaluator::RunProgress>,
        run_id: &crate::data::fs::RunId,
    ) -> Self {
        Self {
            progress: Arc::clone(progress),
            run_id: run_id.clone(),
        }
    }
}

impl Drop for PreparationGuard {
    fn drop(&mut self) {
        self.progress.image_preparation(
            &self.run_id,
            crate::engine::squad::evaluator::ImagePreparationEvent::PreparationFinished,
        );
    }
}

/// Append the workflow prerequisite summary (WI 0149 §6) to a squad leader
/// prompt. The preflight assumes every teardown kind, uses the task's stored
/// policy and asks nothing; an empty summary leaves the prompt unchanged.
fn with_prerequisite_summary(
    prompt: String,
    engines: &crate::command::dispatch::Engines,
    session: &Session,
    task: &Task,
) -> String {
    // A directory task has no remote, branch or pull request: those checks
    // are omitted (not marked unavailable), so the leader is never told a
    // Git step is impossible merely because the task has no repository.
    let summary =
        crate::command::commands::workflow_prerequisites::TaskPrerequisitePlan::for_task(task)
            .leader_summary(engines, session, task.prerequisites.as_ref());
    if summary.trim().is_empty() {
        return prompt;
    }
    format!(
        "{prompt}\n\n## Workflow prerequisites\n\nWorkflow prerequisites for this run: {summary}\n\n\
         awman supplies credentials to teardown steps automatically. Do not add a teardown step \
         whose prerequisite is marked ✗; mention it in your verdict instead.\n"
    )
}
