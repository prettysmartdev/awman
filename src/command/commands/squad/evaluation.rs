//! `LocalTaskEvaluator` — the Layer-2 half of task evaluation.
//!
//! The scheduler (Layer 1) decides *when* a task is evaluated and owns its
//! run row. This module decides *what happens* when one is: resolve the leader
//! agent and model, assemble the leader prompt, run the shared workflow command, with
//! durable workspace and run-scoped policy supplied at admission.
//!
//! It lives at Layer 2 because every one of those steps is a Layer-2 concern
//! (config precedence, workflow validation, command execution). Layer 1 only
//! ever calls the [`TaskEvaluator`] trait.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::command::commands::exec_workflow::{
    ExecWorkflowCommand, ExecWorkflowCommandFlags, ExecWorkflowCommandFrontend, LeaderInputs,
    LeaderVerdictGate,
};
// Decision Q13 (WI 0114 F-51): the shared preflight helpers are their own
// module, so the evaluator no longer reaches into `exec_workflow` for them.
use crate::command::commands::mount_scope::MountScopeDecision;
use crate::command::commands::squad::overlay_summary::overlay_inventory;
use crate::command::commands::squad::runtime_guard::require_container_tier;
use crate::command::commands::squad::task_policy::TaskPrerequisitePlan;
use crate::command::commands::workflow_preflight::{
    agents_section_for_leader, configured_default_leader, ensure_agent_image_with_build_output,
    refresh_stale_workflow_images, BuildOutputTarget, LeaderChoice, LeaderOrigin, LeaderScope,
};
use crate::command::commands::Command;
use crate::command::dispatch::CommandOutcome;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::interaction::{decision_for, InteractionDecision};
use crate::data::config::daemon::DaemonSettings;
use crate::data::config::env::EnvSnapshot;
use crate::data::dynamic_workflow_assets::{build_squad_leader_prompt, ImageRecipePrompt};
use crate::data::fs::task_store::{MountScope, Task};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::engine::container::options::OverlayPermission;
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

/// Data needed to open the one frontend for a scheduled run, before its
/// leader launches. The resident instance uses the session and the same
/// cancellation token the scheduler holds.
pub struct SquadRunStart {
    pub task: crate::data::ids::TaskId,
    pub task_name: String,
    pub run_id: crate::data::fs::RunId,
    pub session: Session,
    pub run_log_dir: PathBuf,
    pub preset: crate::command::headless::HeadlessDefaults,
    pub cancel: tokio_util::sync::CancellationToken,
    pub interaction: InteractionDecision,
}

/// The daemon supplies the ordinary workflow frontend for the entire run.
pub trait SquadRunFrontends: Send + Sync {
    fn run_frontend(
        &self,
        run: &SquadRunStart,
    ) -> Result<Box<dyn ExecWorkflowCommandFrontend>, CommandError>;

    fn run_finished(
        &self,
        _run_id: &crate::data::fs::RunId,
        _end: crate::data::instance_snapshot::RunEndWire,
        _result: Result<CommandOutcome, CommandError>,
    ) {
    }
}

struct RunTabCompletion<'a> {
    frontends: &'a dyn SquadRunFrontends,
    run_id: &'a crate::data::fs::RunId,
    end: crate::data::instance_snapshot::RunEndWire,
    result: Option<Result<CommandOutcome, CommandError>>,
}

impl Drop for RunTabCompletion<'_> {
    fn drop(&mut self) {
        self.frontends.run_finished(
            self.run_id,
            self.end,
            self.result.take().unwrap_or(Err(CommandError::Aborted)),
        );
    }
}

fn task_leader_scope(task: &str) -> LeaderScope {
    LeaderScope::Supplied {
        rewrite: format!(
            "set it for this task with `awman config set workflows.dynamic.defaultLeader <agent::model> --task {task}`"
        ),
        choose_another: format!(
            "choose another for this task with `awman config set workflows.dynamic.defaultLeader <agent::model> --task {task}`, or set the task's own agent with `awman squad edit {task}`"
        ),
    }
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
    offered: crate::command::commands::workflow_preflight::OfferedAgents,
    pub agents: Vec<String>,
    /// Where the leader came from, named on a refusal of a configured one.
    origin: LeaderOrigin,
}

impl RunPool {
    async fn check_credentials(
        &mut self,
        engines: &Engines,
        session: &Session,
        admitted_definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
        env_passthrough: &[String],
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        let Some(monitor) = engines
            .credential_monitor
            .as_ref()
            .filter(|_| session.effective_config().auth_refresh().enabled)
        else {
            return Ok(());
        };
        let options = crate::engine::agent::AgentRunOptions {
            env_passthrough: Some(env_passthrough.to_vec()),
            command_secrets: engines.command_secrets(),
            ..Default::default()
        };
        for (name, definition) in admitted_definitions.iter() {
            if crate::engine::auth::keychain::refreshable_spec_for(name).is_none() {
                continue;
            }
            let credentials = engines
                .auth_engine
                .resolve_agent_auth_for(session, name, definition)?;
            if !matches!(
                credentials.delivery,
                crate::engine::auth::CredentialDelivery::File(_)
            ) || crate::command::launch::credentials::provider_env(session, name, &options)
            {
                continue;
            }
            let source = monitor.clone();
            let checked = name.clone();
            let health =
                crate::command::launch::off_executor(move || Ok(source.credential_state(&checked)))
                    .await?;
            if let Err(reason) = health {
                let error =
                    crate::command::launch::credentials::auth_error(name, &reason.to_string());
                if self.leader.agent.eq_ignore_ascii_case(name.as_str()) {
                    return Err(error.into());
                }
                sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!("Omitting {name} from the task pool. {error}"),
                });
                self.agents
                    .retain(|a| !a.eq_ignore_ascii_case(name.as_str()));
                self.offered.exclude(name.as_str());
            }
        }
        Ok(())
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

    /// Read `daemon.terminal.{cols,rows}` live (the daemon passes its reloadable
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

    /// Every scheduled run has a PTY sized by the daemon.
    fn interaction(&self) -> InteractionDecision {
        let settings = self.daemon_settings();
        decision_for(
            crate::data::config::daemon::Interaction::Interactive,
            &settings,
        )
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
    fn open_session(
        &self,
        task: &Task,
        task_config: &crate::data::config::ConfigFile,
    ) -> Result<Session, CommandError> {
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
        session
            .set_task_config(task_config.clone())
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
        let configured = configured_default_leader(&dynamic, task_leader_scope(&task.name))?;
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
        let mut offered = agents_section_for_leader(&dynamic, &available)?;
        for warning in offered.warnings.drain(..) {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
        let mut agents = vec![leader.agent.clone()];
        for name in &offered.agents {
            if !agents.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                agents.push(name.clone());
            }
        }
        Ok(RunPool {
            leader,
            offered,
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
            &request.cancel,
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
        // task creation, so reaching here without a container runtime handle
        // means something is mis-wired.
        require_container_tier(&self.engines)?;
        if request.cancel.is_cancelled() {
            return Err(CommandError::Aborted);
        }

        let task = &request.task;
        crate::engine::container::naming::validate_task_slug(&task.name)?;
        let seed = self.open_session(task, &request.task_config)?;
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
        // One decision per run: every agent this run spawns (leader, repairs,
        // workflow steps) runs the same way, sized as configured now.
        let interaction = self.interaction();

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

        // The leader and the agents it is offered, once: the listing it sees
        // and the pool admitted and prepared below are the one list.
        let mut pool = self
            .run_pool(request, &session, &image_source, &mut sink)
            .await?;
        let leader = pool.leader.clone();
        let agent = AgentName::new(leader.agent.clone()).map_err(CommandError::Data)?;
        let generated_path = request.task_dir.join("workflow.toml");
        // WI 0110: every agent the leader is offered, the leader's first. The
        // leader picks its generated workflow's step agents from the listing
        // it was shown, so each is admitted and has its image before the
        // leader runs.
        let pool_agents = &pool.agents;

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
        let command = self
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
        // Read only after admission. Expired credentials can still rotate
        // via the live leader lease or the ordinary workflow step guard.
        let admitted_definitions = admission.admitted_definitions();
        pool.check_credentials(
            &self.engines,
            &session,
            &admitted_definitions,
            &collected.env_passthrough,
            &mut sink,
        )
        .await?;
        let pool_agents = pool.agents.clone();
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
                &session,
                &agent,
                &leader_definition,
                crate::data::config::LaunchMode::Stdio,
            )?;
        }
        if pool_agents.iter().any(|name| name == "aw") {
            let agent = AgentName::new("aw")?;
            let engine = crate::command::commands::workspace_access::agent_engine_for(
                access,
                &self.engines.agent_engine,
            );
            let mut run = crate::engine::agent::AgentRunOptions {
                workspace_plan: workspace_plan.clone(),
                command_secrets: self.engines.command_secrets(),
                ..Default::default()
            };
            crate::command::commands::launch_policy::apply_collected_overlays(
                admission.collected_overlays()?.clone(),
                &mut run,
            );
            crate::command::commands::aw_manifest_trust::unattended(
                &engine, &session, &agent, &mut run,
            )?;
        }
        // A queued project job launches exactly the image it was admitted with.
        if let Some(admitted) = &admitted {
            admitted.image_tag(&agent)?;
        }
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
                // The scheduler's token stops image preparation as well as the run.
                let cancel = request.cancel.clone();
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
            &pool.offered.section,
            &overlay_inventory(collected),
            &format!("{RUN_DIR_CONTAINER_PATH}/{VERDICT_FILE_NAME}"),
            request.guidance.as_deref(),
            image_recipes.as_ref(),
        );
        // Gaps in the task's workflow prerequisites reach the leader the same way
        // missing `env()` names do, so it does not design a step that will fail.
        let prompt = with_prerequisite_summary(prompt, &self.engines, &session, task);
        let leader_ssh_directories = collected.ssh_directories.clone();
        let collected_overlays = collected.clone();

        // The shared command starts with the images prepared above. Its
        // leader, repairs, and generated workflow use the same frontend.
        drop(admission);
        let prepared_agents = if prepared.is_none() && admitted.is_none() {
            pool_agents.clone()
        } else {
            Vec::new()
        };
        let mut contexts = vec![ContextOverlay {
            scope: ContextScope::Workflow,
            host_path: request.task_dir.clone(),
            container_path: PathBuf::from(TASK_DIR_CONTAINER_PATH),
            permission: OverlayPermission::ReadWrite,
        }];
        contexts.extend(resolved_contexts);
        let mut command = command
            .with_leader_inputs(LeaderInputs {
                label: task.name.clone(),
                prompt,
                choice: LeaderChoice {
                    agent: agent.clone(),
                    model: leader.model,
                    origin: pool.origin,
                },
                offered_agents: pool_agents,
                admitted_definitions,
                collected_overlays,
                leader_mounts: vec![crate::engine::overlay::DirectorySpec {
                    host: request.run_log_dir.to_string_lossy().into_owned(),
                    container: RUN_DIR_CONTAINER_PATH.to_string(),
                    permission: OverlayPermission::ReadWrite,
                }],
                ssh_directories: leader_ssh_directories,
                context_overlays: contexts,
                system_prompt: context_prompt,
                project_plan: workspace_plan,
                image_root,
                prepared_agents,
            })
            .with_leader_verdict_gate(LeaderVerdictGate {
                verdict_file: request.run_log_dir.join(VERDICT_FILE_NAME),
                proceed_refusal: admitted.as_ref().map(|_| {
                    CommandError::SquadProjectWorkflowUnsupported {
                        task: task.name.clone(),
                    }
                    .to_string()
                }),
            });
        if let Some(prepared) = &prepared {
            command = command.with_lease_images(prepared.binding());
        }
        if task.mount_scope == MountScope::Directory {
            command = command.with_image_root(request.task_dir.clone());
        }
        // Capture the actual state path emitted after the command has
        // prepared the checkout and initialized the workflow engine.
        let state_path = Arc::new(std::sync::Mutex::new(None));
        let progress = Arc::clone(&request.progress);
        let run_id = request.run_id.clone();
        let state_path_for_run = state_path.clone();
        let command = command.with_workflow_started(Arc::new(move |workflow, state| {
            progress.workflow_started(&run_id, workflow, state);
            *state_path_for_run.lock().unwrap() = Some(state.to_path_buf());
        }));
        let outcome = match self
            .drive_command(request, &session, command, interaction, sink.messages)
            .await
        {
            Err(CommandError::LeaderProceedRefused { .. }) => {
                return Err(CommandError::SquadProjectWorkflowUnsupported {
                    task: task.name.clone(),
                })
            }
            other => other?,
        };
        let verdict = outcome
            .leader_verdict
            .ok_or_else(|| CommandError::LeaderVerdictInvalid {
                reason: "leader stopped before reporting a verdict".into(),
            })?;
        if !verdict.proceed {
            return Ok(EvaluationOutcome::NotTriggered {
                reason: verdict.reason,
            });
        }
        let workflow_state_path = state_path.lock().unwrap().clone();
        Ok(EvaluationOutcome::WorkflowExecuted {
            reason: verdict.reason,
            workflow_path: generated_path,
            workflow_state_path,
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
        let identity = crate::command::launch::ContainerIdentity {
            name_prefix: format!(
                "{}{}",
                crate::engine::container::naming::SQUAD_NAME_PREFIX,
                task.name
            ),
            labels: vec![
                (
                    crate::engine::squad::launcher::SESSION_LABEL_KEY.into(),
                    session.id().to_string(),
                ),
                (
                    crate::engine::squad::launcher::TASK_LABEL_KEY.into(),
                    task.name.clone(),
                ),
            ],
        };
        let workflow_flags = squad_workflow_flags(generated_path, task, interaction);
        let command = ExecWorkflowCommand::new(workflow_flags, self.engines.clone(), session)
            .with_frontend_kind(crate::command::dispatch::catalogue::FrontendKind::SQUAD_LOCAL)
            .with_container_identity(identity)
            .with_cancellation(request.cancel.clone())
            .with_preset_answers(crate::command::headless::HeadlessDefaults::captured(
                mount_scope_decision(task.mount_scope),
            ))
            .with_prerequisite_origin(
                crate::data::workflow_prerequisites::PrerequisiteOrigin::AssumedAll,
            )
            // Every step container also gets the durable task workspace at the
            // stable `context(workflow)` path, so a task's persistent data is
            // reachable from its workflow as well as from its leader.
            .with_durable_context_dir(request.task_dir.clone())
            // The task's captured scope decides which prerequisites the run
            // preflight and the generated workflow check (WI 0088).
            .with_prerequisite_scope(
                crate::command::commands::squad::task_policy::TaskPrerequisitePlan::for_task(task)
                    .run_scope(),
            );
        if task.uses_worktree() {
            return command;
        }
        // No worktree means the engine's session is rooted at the task's
        // own mounted directory, which must survive every run untouched.
        // Keep awman's workflow-state bookkeeping — which is written,
        // rewritten and deleted every run — in this run's directory
        // instead. The command publishes the actual state file to run progress.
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
        _interaction: InteractionDecision,
    ) -> Result<crate::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError> {
        self.drive_command(request, session, command, self.interaction(), Vec::new())
            .await
    }

    async fn drive_command(
        &self,
        request: &EvaluationRequest,
        session: &Session,
        command: ExecWorkflowCommand,
        interaction: InteractionDecision,
        messages: Vec<UserMessage>,
    ) -> Result<crate::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError> {
        let task = &request.task;
        if request.cancel.is_cancelled() {
            return Err(CommandError::Aborted);
        }
        if let Some(task_policy) = &task.prerequisites {
            let options = crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFlowOptions::for_session(
                session, crate::command::dispatch::catalogue::FrontendKind::SQUAD_LOCAL, &Default::default(), None,
                crate::data::workflow_prerequisites::PrerequisiteOrigin::AssumedAll, None);
            crate::command::commands::squad::task_policy::check_task_widening(
                task_policy,
                &options.policy,
            )?;
        }
        let mut workflow_frontend = self.frontends.run_frontend(&SquadRunStart {
            task: task.id.clone(),
            task_name: task.name.clone(),
            run_id: request.run_id.clone(),
            session: session.clone(),
            run_log_dir: request.run_log_dir.clone(),
            preset: crate::command::headless::HeadlessDefaults::captured(mount_scope_decision(
                task.mount_scope,
            )),
            cancel: request.cancel.clone(),
            interaction,
        })?;
        use crate::data::instance_snapshot::RunEndWire;
        let mut completion = RunTabCompletion {
            frontends: self.frontends.as_ref(),
            run_id: &request.run_id,
            end: RunEndWire::Cancelled,
            result: None,
        };
        for message in messages {
            workflow_frontend.write_message(message);
        }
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
        let command = command.with_cancellation(request.cancel.clone());
        let result = run_on_command_thread(move || command.run_with_frontend(workflow_frontend))
            .await
            .unwrap_or_else(Err);
        completion.result = Some(match &result {
            _ if request.cancel.is_cancelled() => Err(CommandError::Aborted),
            Ok(outcome) => Ok(CommandOutcome::ExecWorkflow(outcome.clone())),
            Err(err) => Err(CommandError::Relayed(crate::command::error::RelayedError {
                code: err.code().into(),
                exit_code: i32::from(err.exit_code()),
                message: err.to_string(),
                details: err.details(),
            })),
        });
        completion.end = run_end(request.cancel.is_cancelled(), &result);
        result
    }
}

/// Drive the shared command on a dedicated thread, as an ordinary instance
/// tab's command is driven (`EngineInstance::submit`). The instance frontend
/// asks questions synchronously (a person-opened control board, for one);
/// parking a Tokio worker there pins it for the whole wait and can strand the
/// host pump in that worker's LIFO slot, so the board is never delivered.
/// Dropping the returned future leaves the thread to finish on the command's
/// own cancellation token.
async fn run_on_command_thread<F, Fut, T>(start: F) -> Result<T, CommandError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = T>,
    T: Send + 'static,
{
    let handle = tokio::runtime::Handle::current();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    // The dynamic-workflow launch stack needs the CLI main thread's budget.
    std::thread::Builder::new()
        .name("awman-command".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let result = handle.block_on(Box::pin(start()));
            let _ = finished_tx.send(result);
        })
        .map_err(|error| CommandError::Other(format!("cannot start the run's thread: {error}")))?;
    finished_rx.await.map_err(|_| CommandError::Aborted)
}

/// How a run's tab ends, from the shared command's result.
fn run_end(
    cancelled: bool,
    result: &Result<crate::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError>,
) -> crate::data::instance_snapshot::RunEndWire {
    use crate::data::instance_snapshot::RunEndWire;
    if cancelled {
        return RunEndWire::Cancelled;
    }
    match result {
        Ok(outcome) if outcome.leader_verdict.as_ref().is_some_and(|v| !v.proceed) => {
            RunEndWire::Declined
        }
        // A paused run (no exit code) did not complete.
        Ok(outcome) if outcome.exit_code == Some(0) => RunEndWire::Completed,
        _ => RunEndWire::Failed,
    }
}

#[async_trait]
impl TaskEvaluator for LocalTaskEvaluator {
    fn cooperative_cancellation(&self) -> bool {
        true
    }

    async fn evaluate(&self, request: EvaluationRequest) -> EvaluationOutcome {
        // The tab relay owns the PTY and registers it with the shared hub.
        // A second runtime registration would create a second input grant.
        let outcome = match self.evaluate_inner(&request).await {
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
    _interaction: InteractionDecision,
) -> ExecWorkflowCommandFlags {
    let uses_worktree = task.uses_worktree();
    let overlays = &task.overlays;
    let prerequisites = task.prerequisites.clone().map(Box::new);
    ExecWorkflowCommandFlags {
        prerequisites: Default::default(),
        // The task's stored prerequisite decisions (WI 0149), layered under
        // flags and over the global `squad.workflows.prerequisites` block by
        // the one Layer 0 merge.
        stored_prerequisite_policy: prerequisites,
        overlay_source: crate::data::config::overlays::OverlaySource::SquadTask,
        workflow: Some(workflow_path.to_path_buf()),
        work_item: None,
        non_interactive: false,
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
    messages: Vec<UserMessage>,
}

impl TracingSink {
    fn new(task: &str) -> Self {
        Self {
            task: task.to_string(),
            messages: Vec::new(),
        }
    }
}

/// Preparation precedes the first launch. Replay its notices into the
/// admitted command while keeping failed preparation visible in daemon logs.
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
        self.messages.push(message);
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
        crate::command::commands::squad::task_policy::TaskPrerequisitePlan::for_task(task)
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
            building_image: None,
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
        configured_default_leader(&resolved, task_leader_scope("nightly"))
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

    #[test]
    fn a_paused_or_failed_run_never_ends_its_tab_as_completed() {
        use crate::command::commands::exec_workflow::ExecWorkflowOutcome;
        use crate::data::instance_snapshot::RunEndWire;
        use crate::data::leader_verdict::LeaderVerdict;
        let outcome = |proceed: bool, exit_code: Option<i32>| {
            Ok(ExecWorkflowOutcome {
                leader_verdict: Some(LeaderVerdict {
                    proceed,
                    reason: None,
                }),
                workflow: "dynamic-nightly".into(),
                exit_code,
                worktree_used: false,
                prerequisites: None,
            })
        };
        assert_eq!(
            run_end(false, &outcome(true, Some(0))),
            RunEndWire::Completed
        );
        assert_eq!(
            run_end(false, &outcome(false, Some(0))),
            RunEndWire::Declined
        );
        // Pause on a board after a "run" verdict: nothing finished.
        assert_eq!(run_end(false, &outcome(true, None)), RunEndWire::Failed);
        assert_eq!(run_end(false, &outcome(true, Some(2))), RunEndWire::Failed);
        assert_eq!(
            run_end(true, &outcome(true, Some(0))),
            RunEndWire::Cancelled
        );
        assert_eq!(
            run_end(false, &Err(CommandError::Aborted)),
            RunEndWire::Failed
        );
    }

    /// A run's synchronous question must not park the runtime that delivers
    /// its answer. On a one-thread runtime the "pump" below can only run if
    /// the command is off the runtime's worker; driven inline this hangs.
    #[tokio::test(flavor = "current_thread")]
    async fn a_blocking_question_in_a_run_never_parks_the_runtime_that_answers_it() {
        let (ask_tx, ask_rx) = std::sync::mpsc::channel::<()>();
        let (answer_tx, answer_rx) = std::sync::mpsc::channel::<&'static str>();
        let pump = tokio::spawn(async move {
            loop {
                if ask_rx.try_recv().is_ok() {
                    let _ = answer_tx.send("answered");
                    return;
                }
                tokio::task::yield_now().await;
            }
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_on_command_thread(move || async move {
                ask_tx.send(()).unwrap();
                // As `InstanceCommandFrontend::ask_dialog` waits.
                answer_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap_or("timed out")
            }),
        )
        .await
        .expect("the run's thread finished")
        .unwrap();
        assert_eq!(result, "answered");
        pump.await.unwrap();
    }
}
