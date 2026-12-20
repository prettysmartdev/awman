//! `LocalTaskEvaluator` — the Layer-2 half of task evaluation.
//!
//! The scheduler (Layer 1) decides *when* a task is evaluated and owns its
//! run row. This module decides *what happens* when one is: resolve the leader
//! agent and model, assemble the leader prompt, launch the leader in a
//! container through [`crate::engine::squad::launcher`], drive the shared WI-0092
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
    ExecWorkflowCommand, ExecWorkflowCommandFlags, ExecWorkflowCommandFrontend,
};
// Decision Q13 (WI 0114 F-51): the shared preflight helpers are their own
// module, so the evaluator no longer reaches into `exec_workflow` for them.
use crate::command::commands::mount_scope::MountScopeDecision;
use crate::command::commands::squad::overlay_summary::overlay_inventory;
use crate::command::commands::squad::runtime_guard::require_container_tier;
use crate::command::commands::workflow_preflight::{
    agents_section_for_leader, configured_default_leader, ensure_agent_image_with_build_output,
    refresh_stale_workflow_images, validate_generated_workflow, BuildOutputTarget, LeaderChoice,
    LeaderOrigin, LeaderScope,
};
use crate::command::commands::workflow_prerequisites::TaskPrerequisitePlan;
use crate::command::commands::{CollectedOverlays, Command};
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
    read_verdict, EvaluationOutcome, EvaluationRequest, TaskEvaluator, RUN_DIR_CONTAINER_PATH,
    VERDICT_FILE_NAME,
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

/// One run's agent pool, computed once ([`LocalTaskEvaluator::run_pool`]):
/// the leader, the `{{available_agents}}` section its prompt shows, and the
/// agents admitted and prepared for it (the leader first, then every agent
/// it is offered, lowercase as matched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPool {
    pub leader: ResolvedLeader,
    pub section: String,
    pub agents: Vec<String>,
    /// Where the leader came from, named on a refusal of a configured one.
    origin: LeaderOrigin,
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

/// Where a squad run's leader agent came from ([`resolve_leader`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderSource {
    /// The task's own `agent` column.
    Task,
    /// The effective `workflows.dynamic.defaultLeader`.
    DefaultLeader,
    /// The session's default agent (`agents.default`).
    SessionDefault,
}

/// Resolve the leader agent/model for one task, and where the agent came
/// from.
///
/// Precedence, highest first:
/// 1. the task's own `agent` / `model` columns;
/// 2. the effective `workflows.dynamic.defaultLeader` (`agent::model`,
///    already parsed by [`configured_default_leader`]) and
///    `workflows.dynamic.agentsToModels`;
/// 3. the session's resolved `default_agent`.
///
/// `agentsToModels` is a default *pool*, not an allowlist: a task-level
/// agent that is absent from it still wins. When an agent is chosen without a
/// model, `agentsToModels` supplies that agent's first configured model,
/// matched case-insensitively as the run's pool is. A task agent that is not
/// a valid agent name, or no agent at all, is a typed refusal naming the
/// command that fixes it.
///
/// [`configured_default_leader`]: crate::command::commands::workflow_preflight::configured_default_leader
pub(crate) fn resolve_leader(
    task: &Task,
    default_leader: Option<&LeaderChoice>,
    agents_to_models: Option<&std::collections::HashMap<String, Vec<String>>>,
    session_default_agent: Option<&AgentName>,
) -> Result<(ResolvedLeader, LeaderSource), CommandError> {
    let (agent, source) = match &task.agent {
        Some(agent) => (
            AgentName::new(agent.as_str()).map_err(|error| {
                CommandError::SquadTaskAgentInvalid {
                    task: task.name.clone(),
                    agent: agent.clone(),
                    reason: match error {
                        crate::data::error::DataError::InvalidAgentName { reason, .. } => reason,
                        error => error.to_string(),
                    },
                }
            })?,
            LeaderSource::Task,
        ),
        None => default_leader
            .map(|leader| (leader.agent.clone(), LeaderSource::DefaultLeader))
            .or_else(|| {
                session_default_agent.map(|agent| (agent.clone(), LeaderSource::SessionDefault))
            })
            .ok_or_else(|| CommandError::SquadLeaderMissing {
                task: task.name.clone(),
            })?,
    };

    // The model follows whichever level supplied it, then the configured pool
    // for the chosen agent.
    let model = task.model.clone().or_else(|| {
        default_leader
            .filter(|leader| leader.agent == agent)
            .and_then(|leader| leader.model.clone())
            .or_else(|| {
                agents_to_models
                    .and_then(|map| {
                        map.iter()
                            .find(|(name, _)| name.eq_ignore_ascii_case(agent.as_str()))
                    })
                    .and_then(|(_, models)| models.first().cloned())
            })
    });

    Ok((
        ResolvedLeader {
            agent: agent.as_str().to_owned(),
            model,
        },
        source,
    ))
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

    /// The run's agent pool, computed once before admission: the leader
    /// (task, then `workflows.dynamic.defaultLeader`, then the session
    /// default), and the agents it is offered, from
    /// `workflows.dynamic.agentsToModels` where one is set (matched
    /// case-insensitively), else every usable recipe in the image root.
    /// What the leader is shown, what is admitted and what is prepared are
    /// this one list.
    ///
    /// Both settings are read from `session`'s effective config (the task's
    /// own file over the repository's and the global one, under env), by the
    /// rules a dynamic run uses: one default-leader parse, and
    /// `agents_section_for_leader`'s missing-Dockerfile policy (a global
    /// map skips an agent with no recipe, any other fails).
    ///
    /// A Git-backed task's pool agents need their Dockerfile in the
    /// repository. A directory task's recipes are task-owned and written by
    /// image preparation ([`Self::prepare_run_images`]), so its configured
    /// agents (and, without a pool, the leader candidates) are checked by
    /// their definitions instead, and its first run is not refused for
    /// recipes it has not written yet.
    pub async fn run_pool(
        &self,
        request: &EvaluationRequest,
        session: &Session,
        image_source: &ImageSource,
        sink: &mut dyn UserMessageSink,
    ) -> Result<RunPool, CommandError> {
        let task = &request.task;
        let dynamic = session
            .effective_config()
            .dynamic_workflows()
            .map_err(CommandError::from)?;
        let configured = configured_default_leader(&dynamic, LeaderScope::SquadTask(&task.name))?;
        let pool = dynamic
            .agents_to_models
            .as_ref()
            .map(|pool| &pool.value)
            .filter(|pool| !pool.is_empty());
        let (leader, source) =
            resolve_leader(task, configured.as_ref(), pool, session.default_agent())?;
        let origin = match (source, &configured) {
            (LeaderSource::DefaultLeader, Some(configured)) => configured.origin.clone(),
            _ => LeaderOrigin::default(),
        };
        let dockerfiles = crate::data::RepoDockerfilePaths::new(image_source.root());
        // Discovery reads the recipe folder and every definition: on the
        // blocking pool.
        let (mut available, warnings) = {
            let (engine, session, dockerfiles) = (
                Arc::clone(&self.engines.agent_engine),
                session.clone(),
                dockerfiles.clone(),
            );
            crate::command::launch::off_executor(move || {
                Ok(engine
                    .filter_available_agents(&session, dockerfiles.discover_agent_dockerfiles()))
            })
            .await?
        };
        for warning in warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
        if image_source.task_context().is_some() {
            let mut candidates = vec![leader.agent.clone()];
            match pool {
                Some(pool) => candidates.extend(pool.keys().map(|k| k.to_ascii_lowercase())),
                None => candidates.extend(
                    configured
                        .as_ref()
                        .map(|leader| &leader.agent)
                        .into_iter()
                        .chain(session.default_agent())
                        .map(|agent| agent.as_str().to_owned()),
                ),
            }
            candidates.sort_by_key(|name| name.to_ascii_lowercase());
            candidates.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            for name in candidates {
                if available.iter().any(|(known, _)| *known == name) {
                    continue;
                }
                let agent = AgentName::new(name.as_str()).map_err(CommandError::Data)?;
                self.engines
                    .agent_engine
                    .resolve_definition_off_executor(session, &agent)
                    .await?;
                let recipe = dockerfiles.agent_dockerfile(&name);
                available.push((name, recipe));
            }
            available.sort();
        }
        let offered = agents_section_for_leader(&dynamic, &available)?;
        for warning in offered.warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
        let mut agents = vec![leader.agent.clone()];
        for name in offered.agents {
            if !agents.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
                agents.push(name);
            }
        }
        Ok(RunPool {
            leader,
            section: offered.section,
            agents,
            origin,
        })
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
        pool: &RunPool,
        sink: &mut dyn UserMessageSink,
        build_logs: &mut SquadBuildLogs,
    ) -> Result<Option<PreparedImages>, CommandError> {
        self.prepare_run_images_for(
            request,
            session,
            context,
            pool,
            sink,
            build_logs,
            &Default::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_run_images_for(
        &self,
        request: &EvaluationRequest,
        session: &mut Session,
        context: &crate::data::fs::squad_paths::TaskImageContext,
        pool: &RunPool,
        sink: &mut dyn UserMessageSink,
        build_logs: &mut SquadBuildLogs,
        definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
    ) -> Result<Option<PreparedImages>, CommandError> {
        let task = &request.task;
        // The folder the run mounts at `/awman/context/workflow` must be the
        // folder its images are built from.
        if !same_directory(&task.name, &request.task_dir, context.root()).await? {
            return Err(CommandError::SquadTaskContextMismatch {
                task: task.name.clone(),
                workspace: request.task_dir.clone(),
                context: context.root().to_path_buf(),
            });
        }
        let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
        let prepared = prepare_task_images(
            &self.engines,
            session,
            task,
            context,
            &pool.agents,
            sink,
            Some(build_logs),
            definitions,
        )
        .await
        .map_err(|error| match build_logs.last_failure() {
            // The failure keeps its type (a failed build, a cancelled or
            // unverifiable acquisition, an unavailable project image); the
            // wrapper only names the build's log.
            Some(path) => CommandError::SquadImagePreparationFailed {
                error: Box::new(error),
                build_log: path.to_path_buf(),
            },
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
        let dockerfiles = crate::data::RepoDockerfilePaths::new(&image_root);

        // The leader and the agents it is offered, once: the listing it sees
        // and the pool admitted and prepared below are the one list.
        let pool = self
            .run_pool(request, &session, &image_source, &mut sink)
            .await?;
        let agents_section = pool.section.clone();
        let leader = pool.leader.clone();
        let agent = AgentName::new(leader.agent.clone()).map_err(CommandError::Data)?;
        let generated_path = request.task_dir.join("workflow.toml");
        // WI 0110: every agent the leader is offered, the leader's first. The
        // leader picks its generated workflow's step agents from the listing
        // it was shown, so each is admitted and has its image before the
        // leader runs.
        let pool_agents = pool.agents.clone();

        // Lease images, set on the session by image preparation below,
        // change nothing admission or context resolution reads, so both use
        // a copy taken now.
        let admission_session = session.clone();
        let policy = crate::command::commands::LaunchPolicy::for_session(&admission_session)
            .with_git(&self.engines.git_engine)
            .with_workspace_access(workspace_access);

        // The command the generated workflow runs as, built now: the run's
        // one admission is its own ([`ExecWorkflowCommand::run_admission`]),
        // so the leader, its pool and the generated workflow are admitted
        // with exactly the flags (squad's implied yolo, which never
        // authorizes a strict-mode agent), profiles and access the command
        // runs with, and the command is handed the admitted workflow.
        let mut command = self
            .workflow_command(
                request,
                admission_session.clone(),
                &generated_path,
                interaction,
            )
            .with_workspace_access(workspace_access);

        // Admission, before any lease, image, credential or container: the
        // leader and every pool agent, by the same policy step as every
        // launch, and a named project's plan.
        let admission = command.run_admission()?;
        let access = admission.access().agent();
        let mut admit = vec![
            crate::command::commands::workflow_admission::WorkflowAgent::named(
                "squad leader",
                agent.clone(),
                access,
                leader.model.is_some(),
                None,
            ),
        ];
        for name in &pool_agents[1..] {
            admit.push(
                crate::command::commands::workflow_admission::WorkflowAgent::named(
                    format!("agent '{name}' offered to the squad leader"),
                    AgentName::new(name.as_str()).map_err(CommandError::Data)?,
                    access,
                    true,
                    None,
                ),
            );
        }
        // Admission also checks the context scopes of the task's overlays,
        // collected once there and reused for the prompt and for every launch
        // below, so the inventory the leader is shown is literally the set
        // its container is started with, not a second resolution that could
        // drift from it (WI 0117).
        // A refused leader that `workflows.dynamic.defaultLeader` chose is
        // attributed to it. Every definition is read off the executor, once.
        let mut definitions = admission
            .definitions(admit.iter().map(|agent| agent.agent.clone()))
            .await?;
        admission.check_dynamic(
            &admit[0],
            &admit[1..],
            &pool.origin,
            &mut definitions,
            &mut sink,
        )?;
        admission.check_host_settings(&admit).await?;
        let collected = admission.collected_overlays()?;
        // The leader's admitted definition (WI 0142): its policy, project
        // preflight and every build come from this one snapshot.
        let leader_definition = definitions.take(&agent)?;
        let leader_policy = admission.policy(&leader_definition, &admit[0])?;
        for notice in &leader_policy.notices {
            sink.write_message(notice.clone());
        }
        if let Some(plan) = &workspace_plan {
            crate::command::project::launch_plan::preflight_project_definition(
                plan,
                &launch_engine,
                &session,
                &agent,
                &leader_definition,
                crate::data::config::LaunchMode::Stdio,
            )?;
        }
        // A queued project job launches exactly the image it was admitted with.
        let admitted_image = admitted
            .as_ref()
            .map(|admitted| admitted.image_tag(&agent))
            .transpose()?;
        // Tell the scheduler which agent/model this run actually uses, so its
        // running-agent log reports the resolution rather than re-deriving it
        // (F-46).
        request.progress.leader_resolved(
            &task.name,
            leader.agent.as_str(),
            leader.model.as_deref(),
        );

        let _project_leases = crate::command::project::agent_launch::leases(
            &session,
            workspace_plan.as_deref(),
            self.engines.runtime.as_ref(),
        )?;
        // Raw container image build output goes to per-build files under
        // `<squad root>/builds/<task>/`, never into the daemon log; the daemon
        // log gets one lifecycle line per build naming the file instead.
        let mut build_logs = SquadBuildLogs::new(&self.env, &task.name, &request.run_id)?
            .with_progress(Arc::clone(&request.progress));
        let prepared = match image_source.task_context() {
            Some(context) => {
                self.prepare_run_images_for(
                    request,
                    &mut session,
                    context,
                    &pool,
                    &mut sink,
                    &mut build_logs,
                    &admission.admitted_definitions(),
                )
                .await?
            }
            None => None,
        };

        // The leader's own image is built first so it starts as soon as it
        // can; an unbuilt pool agent would otherwise cost a build in the
        // middle of the run.
        //
        // On a building runtime `ensure_agent_image*` is an `image_exists` fast
        // path. On an importing runtime (builtin) every pool agent goes through
        // provenance-checked acquisition, which for an installed image from an
        // unchanged source is a cache hit; an image from a different source is
        // re-acquired. It starts with `BuildPolicy::ImportOnly`; a missing
        // Apple Containers content blob can trigger one source-matched rebuild
        // when the builtin builder is enabled.
        match &prepared {
            None if admitted.is_some() => {}
            // WI 0105: a directory task's whole set was prepared above, before
            // the leader; nothing is refreshed or built again in this run.
            Some(prepared) => {
                for pool_agent in &pool_agents {
                    prepared.require(&task.name, pool_agent)?;
                }
            }
            None => {
                let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
                // WI 0163: rebuild the task workspace's stale (or unlabeled)
                // named images once for the whole pool; a failed rebuild keeps
                // the previous image and is logged as an `image_stale` warning.
                // `squad cancel` drops this evaluation's future (the scheduler's
                // `evaluate_task`), which stops its builds; a run carries no
                // token of its own to fire.
                let cancel = tokio_util::sync::CancellationToken::new();
                let refresh = refresh_stale_workflow_images(
                    &self.engines,
                    &session,
                    &pool_agents,
                    &cancel,
                    &mut sink,
                    Some(&mut build_logs),
                    &admission.admitted_definitions(),
                )
                .await?;
                report_stale(&request.progress, &request.run_id, &refresh.warnings);
                for pool_agent in &pool_agents {
                    ensure_agent_image_with_build_output(
                        &self.engines,
                        pool_agent,
                        &session,
                        &cancel,
                        &mut sink,
                        Some(&mut build_logs),
                        &admission.admitted_definitions(),
                    )
                    .await?;
                }
            }
        }

        let (resolved_contexts, context_prompt) = if let Some(admitted) = &admitted {
            policy
                .with_definition(&leader_definition)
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

        // WI 0105: a directory task is told where its task-owned recipes are
        // and that edits apply from the next run's preparation.
        let image_recipes = match prepared.as_ref() {
            Some(prepared) => {
                let agents: Vec<String> = prepared.agents.keys().cloned().collect();
                let same =
                    same_directory(&task.name, &task.repo_scope, &prepared.image_root).await?;
                Some(ImageRecipePrompt::at(
                    TASK_DIR_CONTAINER_PATH,
                    &agents,
                    same,
                ))
            }
            None => None,
        };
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
            &overlay_inventory(collected),
            &format!("{RUN_DIR_CONTAINER_PATH}/{VERDICT_FILE_NAME}"),
            request.guidance.as_deref(),
            image_recipes.as_ref(),
        );
        // Gaps in the task's workflow prerequisites reach the leader the same way
        // missing `env()` names do, so it does not design a step that will fail.
        let prompt = with_prerequisite_summary(prompt, &self.engines, &session, task);

        // The squad daemon resolves the same credentials a foreground launch
        // would. A daemon without access to them (for example, started where
        // the keychain is locked) fails the evaluation with that reason; the
        // typed error keeps its class and code, and the daemon log says
        // where it happened.
        // The credentials step every launch shares (never a host refresh:
        // only a workflow step runs the pre-step guard).
        let credentials = crate::command::launch::credentials::resolve(
            &self.engines,
            &launch_engine,
            &session,
            &agent,
            &leader_definition,
        )
        .await
        .inspect_err(|error| {
            tracing::error!(
                task = %task.name,
                agent = %agent.as_str(),
                %error,
                "squad leader: cannot resolve agent credentials in the squad daemon"
            );
        })?;
        let identity = crate::engine::squad::launcher::SquadContainerIdentity::new(
            task.name.clone(),
            session.id().to_string(),
        );

        // Seeded once, before the leader that mounts it is built. Idempotent:
        // leader-written files, including a prior `workflow.toml`, are kept;
        // only the static reference assets are rewritten.
        crate::engine::squad::launcher::seed_task_dir(&request.task_dir)?;
        let mut repair = WorkflowRepairLoop::new(generated_path.clone(), prompt);

        // The first attempt's verdict reason, kept for the run row once the
        // workflow has run. Repair attempts never re-decide, so never replace it.
        let mut verdict_reason: Option<String> = None;
        // The accepted workflow's agents as admission admitted them, handed
        // to the workflow command so it is not admitted twice.
        let mut admitted_agents = Vec::new();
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
                collected,
            );
            // Headless squad runs (WI 0141) launch the leader in print mode,
            // piped, like a pushed headless command.
            run_options.non_interactive = interaction.is_headless();
            run_options.workspace_plan = workspace_plan.clone();
            run_options.system_prompt = context_prompt.clone();
            run_options
                .context_overlays
                .extend(resolved_contexts.clone());
            if let Some(image) = &admitted_image {
                run_options.image_tag_override = Some(image.clone());
            }
            leader_policy.apply_modes(&mut run_options);
            // The shared build step: notices, the identity stamp, the build,
            // then the facts of what was built.
            let instance = crate::command::launch::build_agent(
                &self.engines,
                crate::command::launch::BuildRequest {
                    agent: agent.clone(),
                    definition: leader_definition.clone(),
                    facts: crate::data::launch_metadata::LaunchFacts::agent(
                        agent.clone(),
                        run_options.model.clone(),
                    )
                    .on_runtime(self.engines.runtime.runtime_kind())
                    .via(run_options.launch_mode),
                    run_opts: run_options,
                    session: session.clone(),
                    launch_engine: launch_engine.clone(),
                    credentials: credentials.clone(),
                    policy: leader_policy.policy,
                    step: None,
                    squad: Some(identity.clone()),
                    // A squad leader never asks and never saves.
                    host_settings: Default::default(),
                    recovery: Default::default(),
                },
                &mut sink,
            )
            .await?;
            let exit = crate::engine::squad::launcher::run_leader(
                instance,
                Arc::clone(&self.engines.runtime),
                &task.name,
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
                        // Its verdict is the leader's to give; a project
                        // task's generated workflow cannot run, so nothing
                        // is validated, repaired or built for it.
                        if admitted.is_some() {
                            return Err(CommandError::SquadProjectWorkflowUnsupported {
                                task: task.name.clone(),
                            });
                        }
                        verdict_reason = reason;
                    }
                }
            }

            let validation = validate_generated_workflow(&generated_path, &admission, &mut sink)
                .await
                .map(|(workflow, agents)| {
                    admitted_agents = agents;
                    workflow
                });
            if validation.is_ok() {
                admission.check_host_settings(&admitted_agents).await?;
            }
            match repair.record(validation) {
                RepairDecision::Accepted(workflow) => break *workflow,
                RepairDecision::Exhausted(error) => {
                    return Ok(EvaluationOutcome::Failed {
                        error: error.to_string(),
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
        // files, not the daemon log. The agents are the workflow command's
        // own image scope, so it has nothing left to refresh or build.
        let launched = admission.launched(&workflow)?;
        let step_agents =
            crate::command::commands::workflow_preflight::validate_workflow_agent_dockerfiles(
                &launched,
                &dockerfiles,
            )?;
        let workflow_agents: Vec<String> =
            crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
                &workflow,
                &launched,
                &session,
                admission.default_agent(),
            )
            .image_agents()?
            .into_iter()
            .map(|agent| agent.as_str().to_owned())
            .collect();
        drop(launched);
        // Whether this run made every step image ready itself (refreshing a
        // stale one once, reported against the run), so the workflow command
        // only reports their readiness.
        let images_prepared = match &prepared {
            // WI 0105: one generation per run. A step agent the leader picked
            // that was not prepared fails here; it is never built mid-run.
            // The workflow command still checks the pinned images' CLIs.
            Some(prepared) => {
                for step_agent in &step_agents {
                    prepared.require(&task.name, step_agent)?;
                }
                false
            }
            None => {
                let _preparation = PreparationGuard::new(&request.progress, &request.run_id);
                // A step agent outside the leader's pool was not covered by the
                // refresh above. Refresh its stale image here, where the build
                // is reported against this run (WI 0105), instead of leaving it
                // to the workflow's own preflight, which reports nothing to it.
                // `squad cancel` drops this evaluation's future (the scheduler's
                // `evaluate_task`), which stops its builds; a run carries no
                // token of its own to fire.
                let cancel = tokio_util::sync::CancellationToken::new();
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
                        &cancel,
                        &mut sink,
                        Some(&mut build_logs),
                        &admission.admitted_definitions(),
                    )
                    .await?;
                    report_stale(&request.progress, &request.run_id, &refresh.warnings);
                }
                for step_agent in &workflow_agents {
                    ensure_agent_image_with_build_output(
                        &self.engines,
                        step_agent,
                        &session,
                        &cancel,
                        &mut sink,
                        Some(&mut build_logs),
                        &admission.admitted_definitions(),
                    )
                    .await?;
                }
                true
            }
        };
        // The command runs the workflow admitted above, as admitted: it
        // neither reads `workflow.toml` again nor admits it twice.
        drop(admission);
        command = command.with_caller_admission(
            crate::command::commands::exec_workflow::CallerAdmission {
                workflow: workflow.clone(),
                agents: admitted_agents,
                images_prepared,
            },
        );

        // Record the engine's own state file on the run row *before* the
        // workflow starts, so the daemon's workflow route can serve live state.
        let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
        let uses_worktree = task.uses_worktree();
        let state_path = self.workflow_state_path(
            &session,
            &generated_path,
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

        if let Some(prepared) = &prepared {
            // WI 0105: the steps run the images prepared from the task
            // context, and setup/teardown its project image.
            // `prepare_run_images` checked that the context is `task_dir`.
            command = command.with_lease_images(prepared.binding());
            if task.mount_scope == MountScope::Directory {
                command = command.with_image_root(request.task_dir.clone());
            }
        }
        let outcome = self
            .run_workflow_command(request, &session, command, interaction)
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

    /// The command a task's generated workflow runs as: squad's flags
    /// ([`squad_workflow_flags`]), the task's container identity, durable
    /// workspace, prerequisite scope and (without a worktree) a run-scoped
    /// workflow-state root. Public, with [`Self::run_workflow_command`], so
    /// the hand-over is testable through the helpers a run uses.
    pub fn workflow_command(
        &self,
        request: &EvaluationRequest,
        session: Session,
        generated_path: &Path,
        interaction: InteractionDecision,
    ) -> ExecWorkflowCommand {
        let task = &request.task;
        // Stamp every generated-workflow step container with the same squad
        // identity the evaluation leader carries, so prefix discovery finds the
        // whole task's container set — not just the leader (BLOCKER-1).
        let squad_identity = crate::engine::squad::launcher::SquadContainerIdentity::new(
            task.name.clone(),
            session.id().to_string(),
        );
        let workflow_flags = squad_workflow_flags(generated_path, task, interaction);
        let command = ExecWorkflowCommand::new(workflow_flags, self.engines.clone(), session)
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
        if task.uses_worktree() {
            return command;
        }
        // No worktree means the engine's session is rooted at the task's
        // own mounted directory, which must survive every run untouched.
        // Keep awman's workflow-state bookkeeping — which is written,
        // rewritten and deleted every run — in this run's directory
        // instead. Must agree with `workflow_state_path`, which is what the
        // run row records for the daemon's workflow route.
        command.with_workflow_state_root(request.run_log_dir.clone())
    }

    /// Run a task's workflow `command` against the workflow frontend, after
    /// checking that the task's prerequisite policy does not widen what
    /// `session` grants.
    pub async fn run_workflow_command(
        &self,
        request: &EvaluationRequest,
        session: &Session,
        command: ExecWorkflowCommand,
        interaction: InteractionDecision,
    ) -> Result<crate::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError> {
        let task = &request.task;
        if let Some(task_policy) = &task.prerequisites {
            let options = crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFlowOptions::for_session(
                session, crate::command::dispatch::catalogue::FrontendKind::SQUAD_LOCAL, &Default::default(), None,
                crate::data::workflow_prerequisites::PrerequisiteOrigin::AssumedAll, None);
            crate::command::commands::workflow_prerequisites::check_task_widening(
                task_policy,
                &options.policy,
            )?;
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
            overlay_declarations: collected.declarations.clone(),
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
        session: &Session,
        workflow_path: &Path,
        workflow_name: &str,
        uses_worktree: bool,
        run_log_dir: &Path,
    ) -> Result<PathBuf, CommandError> {
        if !uses_worktree {
            return Ok(directory_workspace_state_path(run_log_dir, workflow_name));
        }
        let mut inputs = crate::command::commands::checkout_naming::CheckoutNameInputs::workflow(
            None,
            workflow_path,
            session
                .effective_config()
                .worktree_naming_policy()
                .map_err(|e| CommandError::Other(e.to_string()))?,
        )
        .single_repository(session.git_root().to_path_buf());
        inputs.owner.project = session.project().map(|p| p.project_id.to_string());
        let lifecycle = crate::command::commands::worktree_lifecycle::WorktreeLifecycle::plan(
            Arc::clone(&self.engines.git_engine),
            inputs,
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
        overlay_source: crate::data::config::overlays::OverlaySource::SquadTask,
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
            expected_inputs = ?warning.expected_inputs,
            installed_inputs = ?warning.installed_inputs,
            reason = %warning.reason,
            "image is stale: {} failed; this run keeps the previously installed image",
            warning.build
        );
    }
}

/// Whether a task's `workspace` is its image `context` directory, both
/// resolved on the blocking pool. A path that does not resolve is the task's
/// context mismatch, never a match.
async fn same_directory(
    task: &str,
    workspace: &Path,
    context: &Path,
) -> Result<bool, CommandError> {
    let (task, workspace, context) = (
        task.to_string(),
        workspace.to_path_buf(),
        context.to_path_buf(),
    );
    crate::command::launch::off_executor(move || {
        match (
            std::fs::canonicalize(&workspace),
            std::fs::canonicalize(&context),
        ) {
            (Ok(a), Ok(b)) => Ok(a == b),
            _ => Err(CommandError::SquadTaskContextMismatch {
                task,
                workspace,
                context,
            }),
        }
    })
    .await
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

#[cfg(test)]
mod leader_tests {
    use super::*;
    use crate::data::fs::task_store::TaskStatus;
    use crate::data::ids::TaskId;

    fn task(agent: Option<&str>, model: Option<&str>) -> Task {
        let now = awman_time::Utc::now();
        Task {
            id: TaskId::new(),
            name: "nightly".into(),
            description: "d".into(),
            repo_scope: PathBuf::from("/nowhere"),
            mount_scope: MountScope::Directory,
            overlays: vec![],
            interval_secs: 3600,
            status: TaskStatus::Active,
            agent: agent.map(str::to_string),
            model: model.map(str::to_string),
            backoff_until: None,
            created_at: now,
            updated_at: now,
            last_run_at: None,
            trigger_requested_at: None,
            last_run_status: None,
            last_run_phase: None,
            unmet_env: vec![],
            prerequisites: None,
        }
    }

    fn configured(value: &str, source: crate::data::config::Layer) -> LeaderChoice {
        try_configured(value, source).unwrap().unwrap()
    }

    fn try_configured(
        value: &str,
        source: crate::data::config::Layer,
    ) -> Result<Option<LeaderChoice>, CommandError> {
        let resolved = crate::data::config::ResolvedDynamicWorkflows {
            default_leader: Some(crate::data::config::Sourced {
                value: value.into(),
                source,
            }),
            agents_to_models: None,
            guidance: Vec::new(),
            guidance_counts: Default::default(),
        };
        configured_default_leader(&resolved, LeaderScope::SquadTask("nightly"))
    }

    #[test]
    fn a_malformed_default_leader_names_its_layer_and_the_task_fix() {
        use crate::data::config::Layer;
        let error = try_configured("claude", Layer::Task).unwrap_err();
        assert!(
            matches!(&error, CommandError::DefaultLeaderInvalid { origin, .. }
                if origin == "workflows.dynamic.defaultLeader in the squad task config.json"),
            "{error:?}"
        );
        assert_eq!(error.code(), "default_leader_invalid");
        let text = error.to_string();
        assert!(
            text.contains(
                "`awman config set workflows.dynamic.defaultLeader <agent::model> --task nightly`"
            ),
            "{text}"
        );
        // A global value names the global file; the task's own file still
        // overrides it for the task.
        let text = try_configured("claude", Layer::Global)
            .unwrap_err()
            .to_string();
        assert!(
            text.starts_with("workflows.dynamic.defaultLeader in <AWMAN_HOME>/config.json:"),
            "{text}"
        );
        assert!(text.contains("--task nightly`"), "{text}");
        // An environment value names the variable, not a file it is not in.
        let text = try_configured("claude", Layer::Env)
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("AWMAN_WORKFLOWS_DYNAMIC_DEFAULT_LEADER"),
            "{text}"
        );
        // A bad agent name is the same typed refusal.
        let error = try_configured("bad agent::m", Layer::Task).unwrap_err();
        assert_eq!(error.code(), "default_leader_invalid");
    }

    #[test]
    fn the_leader_falls_back_through_typed_sources() {
        use crate::data::config::Layer;
        let configured = configured("codex::gpt", Layer::Global);
        let (leader, source) =
            resolve_leader(&task(None, None), Some(&configured), None, None).unwrap();
        assert_eq!(leader.agent, "codex");
        assert_eq!(leader.model.as_deref(), Some("gpt"));
        assert_eq!(source, LeaderSource::DefaultLeader);

        let session_default = AgentName::new("claude").unwrap();
        let (leader, source) =
            resolve_leader(&task(None, None), None, None, Some(&session_default)).unwrap();
        assert_eq!(leader.agent, "claude");
        assert_eq!(source, LeaderSource::SessionDefault);

        let (_, source) =
            resolve_leader(&task(Some("codex"), None), Some(&configured), None, None).unwrap();
        assert_eq!(source, LeaderSource::Task);

        let error = resolve_leader(&task(None, None), None, None, None).unwrap_err();
        assert!(matches!(error, CommandError::SquadLeaderMissing { .. }));
        assert_eq!(error.code(), "squad_leader_missing");
        let text = error.to_string();
        assert!(text.contains("`awman squad edit nightly`"), "{text}");
        assert!(
            text.contains(
                "`awman config set workflows.dynamic.defaultLeader <agent::model> --task nightly`"
            ),
            "{text}"
        );

        let error = resolve_leader(&task(Some("bad agent"), None), None, None, None).unwrap_err();
        assert!(matches!(error, CommandError::SquadTaskAgentInvalid { .. }));
        assert_eq!(error.code(), "squad_task_agent_invalid");
    }

    /// A refused leader that `defaultLeader` chose names where it was set and
    /// how to choose another for the task, keeping the refusal's class.
    #[test]
    fn a_refused_default_leader_is_attributed_to_its_setting() {
        let configured = configured("codex::gpt", crate::data::config::Layer::Global);
        let error = configured
            .origin
            .attribute(CommandError::SquadLeaderMissing {
                task: "nightly".into(),
            });
        assert_eq!(error.code(), "squad_leader_missing");
        let text = error.to_string();
        assert!(
            text.contains(
                "The leader is set by workflows.dynamic.defaultLeader in <AWMAN_HOME>/config.json"
            ),
            "{text}"
        );
        assert!(text.contains("--task nightly`"), "{text}");
        assert!(text.contains("`awman squad edit nightly`"), "{text}");
        assert!(!text.contains("--leader"), "{text}");
    }

    #[test]
    fn the_pool_model_is_matched_case_folded() {
        let pool = std::collections::HashMap::from([(
            "Claude".to_string(),
            vec!["opus".to_string(), "sonnet".to_string()],
        )]);
        let (leader, _) =
            resolve_leader(&task(Some("claude"), None), None, Some(&pool), None).unwrap();
        assert_eq!(leader.model.as_deref(), Some("opus"));
        // The task's own model still wins.
        let (leader, _) = resolve_leader(
            &task(Some("claude"), Some("haiku")),
            None,
            Some(&pool),
            None,
        )
        .unwrap();
        assert_eq!(leader.model.as_deref(), Some("haiku"));
    }

    /// Round 7 finding 7: the workspace and image context are compared off
    /// the executor, and a path that does not resolve is a mismatch, never
    /// a match (two missing paths used to compare equal).
    #[tokio::test]
    async fn an_unresolvable_task_directory_is_a_context_mismatch() {
        let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "command::commands::squad::evaluation::leader_tests::an_unresolvable_task_directory_is_a_context_mismatch",
        ));
        let dir = s.work().join("context");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(same_directory("nightly", &dir, &dir.join("."))
            .await
            .unwrap());
        assert!(!same_directory("nightly", &dir, &s.work()).await.unwrap());
        let (missing, other) = (s.work().join("missing"), s.work().join("gone"));
        let error = same_directory("nightly", &missing, &other)
            .await
            .unwrap_err();
        assert!(
            matches!(error, CommandError::SquadTaskContextMismatch { .. }),
            "{error:?}"
        );
        s.finish();
    }

    #[test]
    fn a_logged_image_failure_keeps_the_class_of_what_failed() {
        use crate::engine::error::EngineError;
        let cancelled = || CommandError::Engine(EngineError::ImageAcquisitionCancelled);
        let logged = CommandError::SquadImagePreparationFailed {
            error: Box::new(cancelled()),
            build_log: PathBuf::from("/logs/1.log"),
        };
        assert_eq!(logged.exit_code(), cancelled().exit_code());
        assert_eq!(logged.code(), cancelled().code());
        assert_eq!(logged.stage(), cancelled().stage());
        assert_eq!(logged.http_status(), cancelled().http_status());
        assert!(matches!(
            &logged,
            CommandError::SquadImagePreparationFailed { error, .. }
                if matches!(**error, CommandError::Engine(EngineError::ImageAcquisitionCancelled))
        ));
        assert_eq!(
            logged.to_string(),
            "image acquisition was cancelled (build log: /logs/1.log)"
        );
    }
}
