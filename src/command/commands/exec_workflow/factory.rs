//! The Layer 2 side of workflow execution: the per-container frontend proxy
//! the engine drives, and the factory that turns a workflow step into a
//! prepared agent run.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::*;
use crate::data::config::effective::EffectiveConfig;

fn workflow_step_stuck_timeout() -> std::time::Duration {
    // Workflow `--yolo` gives Stuck its own lifecycle meaning in the engine.
    // The advisory inactivity setting must not change that countdown.
    crate::engine::container::timing::DEFAULT_STUCK_TIMEOUT
}

// ─── AgentFrontendProxy ──────────────────────────────────────────────────
//
// Passed to `AgentInstance::run_with_frontend`. Unlike the deleted
// `WorkflowProxy`, this is not a pure forwarder and the blanket
// `AgentFrontend for Arc<Mutex<Box<_>>>` impl cannot replace it: it owns
// per-container state (the I/O pairing below). Everything that *is* pure forwarding goes through the blanket
// impl on `self.frontend`.

pub(crate) struct AgentFrontendProxy {
    frontend: SharedWorkflowFrontend,
    /// Each workflow container must receive the I/O sink paired with its own
    /// `Running { container_name }` callback. Keeping the taken I/O on this
    /// per-container proxy prevents parallel workflow steps from consuming a
    /// different step's per-container log file.
    io: Option<crate::engine::agent_runtime::frontend::AgentIo>,
    /// Whether this container's I/O has been taken from the frontend, by
    /// either path. Runtimes differ in order: Docker and Apple report
    /// `Running` before `take_io`, the builtin runtime takes its I/O first.
    /// A second take would make the TUI build fresh channels and move the
    /// keyboard onto them while the agent still reads the first set.
    io_taken: bool,
    output_format: crate::data::agent_output_format::AgentOutputFormat,
    /// This container's event attribution (WI 0137 §5), lent to the shared
    /// frontend for the duration of every forwarded call. The container
    /// name is filled in here when the runtime reports `Running`.
    source: Option<crate::engine::workflow::frontend::ContainerSource>,
}

impl AgentFrontendProxy {
    pub(crate) fn new(frontend: SharedWorkflowFrontend) -> Self {
        Self {
            frontend,
            io: None,
            io_taken: false,
            output_format: Default::default(),
            source: None,
        }
    }

    /// Attribute this container's events to `source`.
    pub(crate) fn with_source(mut self, source: crate::data::execution_event::EventSource) -> Self {
        self.source = Some(std::sync::Arc::new(std::sync::Mutex::new(source)));
        self
    }

    /// Run `operation` on the shared frontend with this container's source
    /// set, under one lock so no other container's call sees it.
    fn with_attributed<T>(
        &self,
        operation: impl FnOnce(&mut dyn ExecWorkflowCommandFrontend) -> T,
    ) -> T {
        let mut frontend = self.frontend.lock().unwrap();
        attributed(&self.source, frontend.as_mut(), operation)
    }
}

fn attributed<T>(
    source: &Option<crate::engine::workflow::frontend::ContainerSource>,
    frontend: &mut dyn ExecWorkflowCommandFrontend,
    operation: impl FnOnce(&mut dyn ExecWorkflowCommandFrontend) -> T,
) -> T {
    if source.is_none() {
        return operation(frontend);
    }
    frontend.set_container_source(source.clone());
    let result = operation(&mut *frontend);
    frontend.set_container_source(None);
    result
}

#[async_trait]
impl AgentFrontend for AgentFrontendProxy {
    fn translated_output(&mut self, item: crate::engine::agent_output::Translated) -> bool {
        self.with_attributed(|f| f.translated_output(item))
    }
    fn terminal_source(&self) -> Option<crate::data::execution_event::EventSource> {
        self.source
            .as_ref()
            .and_then(|source| source.lock().ok().map(|s| s.clone()))
    }
    fn report_status(&mut self, status: crate::engine::agent_runtime::frontend::AgentStatus) {
        let is_running = matches!(
            &status,
            crate::engine::agent_runtime::frontend::AgentStatus::Running { .. }
        );
        if let (
            Some(source),
            crate::engine::agent_runtime::frontend::AgentStatus::Running { container_name },
        ) = (&self.source, &status)
        {
            source.lock().unwrap().container = Some(container_name.clone());
        }
        // One lock for both calls: a parallel step must not slip in between
        // the `Running` report and the matching `take_io`.
        let mut frontend = self.frontend.lock().unwrap();
        let take_io = is_running && !self.io_taken;
        let io = attributed(&self.source, frontend.as_mut(), |frontend| {
            frontend.report_status(status);
            take_io.then(|| {
                frontend.set_agent_output_format(self.output_format);
                frontend.take_io()
            })
        });
        if take_io {
            self.io = io;
            self.io_taken = true;
        }
    }

    fn report_progress(&mut self, progress: crate::engine::agent_runtime::frontend::AgentProgress) {
        self.with_attributed(|frontend| frontend.report_progress(progress));
    }

    fn take_io(&mut self) -> crate::engine::agent_runtime::frontend::AgentIo {
        let io = self.io.take().unwrap_or_else(|| {
            self.with_attributed(|frontend| {
                frontend.set_agent_output_format(self.output_format);
                frontend.take_io()
            })
        });
        self.io_taken = true;
        io
    }

    fn set_agent_output_format(
        &mut self,
        format: crate::data::agent_output_format::AgentOutputFormat,
    ) {
        // Lend the protocol atomically with take_io, just like attribution.
        self.output_format = format;
    }

    fn grace_timeout(&self) -> std::time::Duration {
        self.frontend.with(|frontend| frontend.grace_timeout())
    }
    fn startup_timing(&self) -> crate::data::automation::StartupTiming {
        self.frontend.with(|frontend| frontend.startup_timing())
    }

    fn stuck_timeout(&self) -> std::time::Duration {
        workflow_step_stuck_timeout()
    }
}

impl UserMessageSink for AgentFrontendProxy {
    fn write_message(&mut self, msg: UserMessage) {
        self.with_attributed(|frontend| frontend.write_message(msg));
    }

    fn replay_queued(&mut self) {
        self.frontend.replay_queued();
    }
}

// ─── CommandLayerFactory ─────────────────────────────────────────────────────
//
// Implements `AgentExecutionFactory` for the workflow engine. Builds a
// container instance from per-step parameters + command flags, then binds a
// `AgentFrontendProxy` to it via `run_with_frontend`.
//
// Workflow prerequisite credentials (WI 0149) are deliberately not a field
// and never passed in: this factory launches main agent steps, parallel
// groups and `on_failure` remediation agents (`launch_on_failure_agent`),
// none of which may receive the user's SSH key or token. Those reach only
// setup/teardown containers, through `apply_grant_overlays` in `prepare.rs`.
// The one grant every container shares is the run's fixed commit identity
// (`grant_env`, from `agent_container_env`), the same value setup/teardown
// containers get from `prerequisite_grant_overlays`.

pub(crate) struct CommandLayerFactory {
    pub(crate) workspace_session: Session,
    pub(crate) workspaces: std::sync::Mutex<WorkflowWorkspaces>,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) settings_profile: Option<crate::data::settings_profile::SettingsProfileName>,
    pub(crate) profiles: std::sync::Mutex<
        HashMap<String, crate::command::commands::launch_policy::settings_profile::ProfileSession>,
    >,

    pub(crate) shared: SharedWorkflowFrontend,
    /// The invocation's host-settings decisions (WI 0165): a recovery answer
    /// for one step's agent applies to its later steps, retries and
    /// remediation agents too.
    pub(crate) host_settings: crate::command::launch::HostSettingsDecisions,
    pub(crate) engines: Engines,
    pub(crate) flags: Arc<ExecWorkflowCommandFlags>,
    pub(crate) cli_typed_overlays: Vec<TypedOverlay>,
    pub(crate) work_item_context: Option<WorkItemContext>,
    /// Resolver-authored private input; never promote a user directory here.
    pub(crate) work_item_overlay: Option<TypedOverlay>,
    /// The original repository git root (not the worktree). Used for image tag
    /// derivation so worktree-based runs use the correct project image.
    pub(crate) image_git_root: PathBuf,
    /// Workflow-level overlays applied to every step.
    pub(crate) workflow_overlays: Option<Vec<String>>,
    /// Optional shared naming and attribution for step containers.
    pub(crate) container_identity: Option<crate::command::launch::ContainerIdentity>,
    pub(crate) unattended: bool,
    /// A supplied durable directory overriding the context(workflow)
    /// host directory for every step. `None` for an ordinary `exec workflow`.
    pub(crate) durable_context_dir: Option<PathBuf>,
    /// Resolves each step's `agents.flags`; see [`workflow_agent_flags`].
    pub(crate) agent_flags: EffectiveConfig,
    /// Mounted read-write at `/awman/output` into every step container
    /// (WI 0137 §3). `None` outside the API.
    pub(crate) output_dir: Option<PathBuf>,
    /// The access workflow admission admitted every agent with (WI 0152): a
    /// step is read-only when the command, its own `read_only_workspace`, a
    /// read-only lease engine or a named `--plan` says so.
    pub(crate) access: crate::command::commands::workflow_admission::WorkflowAccess,
    /// The definition admission admitted each agent with (WI 0142): every
    /// step, retry and remediation launches from it.
    pub(crate) definitions: crate::command::commands::workflow_admission::AdmittedDefinitions,
    /// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` for the run's fixed identity, set on
    /// every agent container this factory launches. Empty without one.
    pub(crate) grant_env: Vec<(String, String)>,
    /// The invocation's immutable project workspace (WI 0045 §12.1). Every
    /// agent this factory launches — static and generated steps, retries and
    /// `on_failure` remediation — receives this same plan; a step's `repo`
    /// only selects its working directory. `None` for a Default session.
    pub(crate) project_plan: Option<Arc<crate::data::project::ResolvedProjectWorkspace>>,
    /// The invocation's frozen repository-context identities (M4/F16).
    pub(crate) project_contexts: Option<crate::data::context::RepoContextIdentities>,
    /// Set once a container of this run owns the checkouts.
    pub(crate) launched: crate::command::project::worktree_guard::LaunchMarker,
    /// A Default run's linked worktree points at its repository's common Git
    /// directory; every agent step mounts it, as chat and phases do.
    /// Roots an authentication-recovery ping never resolves its executable
    /// from: the run's checkouts and every root the plan mounts
    /// ([`ping_excluded_roots`](crate::command::launch::credentials::ping_excluded_roots)).
    pub(crate) ping_excluded_roots: Vec<PathBuf>,
}

#[derive(Default)]
pub(crate) struct WorkflowWorkspaces {
    launches: HashMap<String, WorkflowWorkspace>,
    steps: HashMap<String, String>,
    // Recovery runs after execution_finished has retired the container.
    // Retain only the process-private identity, per step, until replacement.
    credentials: HashMap<String, crate::engine::auth::credential::CredentialFingerprint>,
}

#[derive(Clone)]
struct WorkflowWorkspace {
    session: Session,
    engine: Arc<crate::engine::agent::AgentEngine>,
    agent: crate::data::session::AgentName,
    options: AgentRunOptions,
    identity: Option<String>,
}

impl WorkflowWorkspace {
    fn current_identity(&self) -> Result<Option<String>, EngineError> {
        let resolution =
            self.engine
                .agent_workspace_exclusions(&self.session, &self.agent, &self.options)?;
        Ok(crate::data::workspace::workspace_exclusion_identity(
            resolution.plans(),
        ))
    }

    fn still_matches(&self) -> Result<bool, EngineError> {
        Ok(self.identity == self.current_identity()?)
    }
}

/// The one per-entry selection: the plan and working directory a workflow
/// agent launches with.
///
/// A read-only step (or a named `--plan` run) narrows every mounted
/// repository and the setup mount to read-only. `repo` must name a bound
/// slug and selects the working directory; `repos` keeps only the listed
/// bindings mounted (absent: all). In a Default session either field is
/// refused. Static and generated steps, retries, `on_failure` agents and the
/// dynamic leader (no `repo`/`repos`: the primary cwd and every repository)
/// all go through this one selection, and its view is the exact mount set the
/// engine checks before runtime create.
pub fn step_project_view(
    plan: Option<&Arc<crate::data::project::ResolvedProjectWorkspace>>,
    repo: Option<&str>,
    repos: Option<&[String]>,
    access: crate::data::workspace::WorkspaceAccess,
) -> Result<
    (
        Option<Arc<crate::data::project::ResolvedProjectWorkspace>>,
        Option<PathBuf>,
    ),
    EngineError,
> {
    let Some(plan) = plan else {
        if let Some(repo) = repo {
            return Err(EngineError::Config(format!(
                "workflow step selects repository '{repo}' but this session is not in a named project"
            )));
        }
        if repos.is_some() {
            return Err(EngineError::Config(
                "workflow step selects repositories but this session is not in a named project"
                    .into(),
            ));
        }
        return Ok((None, None));
    };
    if repo.is_none() && repos.is_none() && (!access.is_read_only() || plan.access().is_read_only())
    {
        // The unchanged invocation plan, shared rather than cloned.
        return Ok((Some(Arc::clone(plan)), None));
    }
    let (view, cwd) = plan
        .step_view(repo, repos, access)
        .map_err(|e| EngineError::Config(format!("workflow step: {e}")))?;
    Ok((Some(Arc::new(view)), cwd))
}

/// The image a workflow agent (a step, remediation or the dynamic leader)
/// launches, for both the image option and the `image_home_dir` inspection
/// that places its overlays. Images pinned on the session (a worker lease, or
/// a squad directory task's prepared run, WI 0105) are what the engine
/// launches. Otherwise a named project's pinned setup root names the image
/// family (D13), and a Default run's original repository root does, so a
/// worktree-based run resolves its project's image.
pub(crate) fn workflow_agent_image_tag(
    session: &Session,
    image_git_root: &Path,
    agent: &str,
) -> String {
    if let Some(tag) = session
        .lease_images()
        .and_then(|images| images.agents.get(agent))
    {
        return tag.clone();
    }
    if session.project().is_some() {
        session.agent_image_tag(agent)
    } else {
        crate::data::image_tags::agent_image_tag(image_git_root, agent)
    }
}

/// The `agents.flags` resolver for every agent a workflow run launches.
///
/// Built from the *invoking* session, never the re-rooted worktree session:
/// that one re-reads `.awman/config.json` from the worktree checkout (which
/// lacks uncommitted or post-branch edits) and opens with an empty env
/// snapshot (so a relocated global config is missed). `--agent-flag` targets
/// `target_agent` — the workflow's default agent — falling back to the
/// invoking session's configured agent when `None`.
pub(crate) fn workflow_agent_flags(
    invoking: &Session,
    target_agent: Option<String>,
    cli: Option<Vec<String>>,
) -> EffectiveConfig {
    invoking
        .effective_config()
        .with_flags(crate::data::config::FlagConfig {
            agent: target_agent,
            agent_flags: cli,
            ..Default::default()
        })
}

pub(super) fn flag_origin(config: &EffectiveConfig) -> crate::data::config::effective::Layer {
    if config.flags().agent_flags.is_some() && config.agent().as_deref() == Some("aw") {
        crate::data::config::effective::Layer::Flag
    } else {
        config.source_of("agents.flags.aw")
    }
}

/// Everything one step's context resolution reads, owned, so the work can
/// run on the blocking pool while the shared frontend stays free.
pub(crate) struct StepContextInput {
    pub(crate) session: Session,
    pub(crate) git: Arc<crate::engine::git::GitEngine>,
    pub(crate) specs: Vec<crate::data::config::overlays::ContextOverlaySpec>,
    pub(crate) agent: crate::data::session::AgentName,
    pub(crate) definition: crate::engine::agent::ResolvedAgent,
    pub(crate) workflow_invocation_id: uuid::Uuid,
    pub(crate) workflow_step_info: Option<crate::engine::context_prompt::WorkflowStepInfo>,
    /// The step's mounted set: the plan's access and bound repositories.
    /// Repository contexts follow it, never the whole project.
    pub(crate) mounted: Option<(
        crate::data::workspace::WorkspaceAccess,
        Vec<crate::data::project::RepoBindingId>,
    )>,
    pub(crate) identities: Option<crate::data::context::RepoContextIdentities>,
}

/// Resolve a step's context overlays and system prompt on the blocking pool
/// from an immutable snapshot. Its reports are buffered — including those
/// produced before a failure — and replayed under the shared frontend's lock
/// only once the work has finished, so no other step's reports or the
/// frontend's controls wait behind Git or filesystem work. If the caller is
/// dropped (cancelled) the work finishes on its own, owning everything it
/// touches, and reports to nobody.
pub(crate) async fn resolve_step_context(
    shared: &SharedWorkflowFrontend,
    input: StepContextInput,
) -> Result<(Vec<crate::engine::overlay::ContextOverlay>, Option<String>), EngineError> {
    let resolved = buffered_off_executor(
        move |reports| {
            let policy = LaunchPolicy::for_session(&input.session)
                .with_git(&input.git)
                .with_definition(&input.definition);
            let policy = match input.mounted {
                Some((access, bindings)) => policy
                    .with_workspace_access(access)
                    .with_mounted_bindings(bindings),
                None => policy,
            };
            let policy = match input.identities {
                Some(identities) => policy.with_context_identities(identities),
                None => policy,
            };
            policy.resolve_context_overlays(
                &input.specs,
                &input.agent,
                Some(input.workflow_invocation_id),
                input.workflow_step_info.as_ref(),
                reports,
            )
        },
        |reports| shared.with(|frontend| reports.replay(frontend)),
    )
    .await?;
    Ok(resolved?)
}

/// Run `work` on the blocking pool with a private report buffer, then hand the
/// buffer to `replay` — the only step that touches the shared frontend — once
/// the work has finished, whether it succeeded or not. The buffer is returned
/// to `replay` even when `work` produced a failure value, so reports made
/// before a failure are never lost. `work` never sees the frontend.
pub(super) async fn buffered_off_executor<T: Send + 'static>(
    work: impl FnOnce(&mut crate::command::launch::BufferedLaunchReports) -> T + Send + 'static,
    replay: impl FnOnce(crate::command::launch::BufferedLaunchReports),
) -> Result<T, crate::command::error::CommandError> {
    let (value, reports) = crate::command::launch::off_executor(move || {
        let mut reports = crate::command::launch::BufferedLaunchReports::default();
        let value = work(&mut reports);
        Ok((value, reports))
    })
    .await?;
    replay(reports);
    Ok(value)
}

impl CommandLayerFactory {
    fn gated(
        &self,
        gate: crate::command::launch::StartGate,
        step: &str,
    ) -> Result<Box<dyn crate::engine::agent_runtime::AgentInstance>, EngineError> {
        match gate {
            crate::command::launch::StartGate::Start(instance) => Ok(instance),
            crate::command::launch::StartGate::Cancelled { cleanup } => {
                if let Some(cleanup) = cleanup {
                    self.shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "workflow step '{}': {cleanup}; prepared resources may remain",
                            step
                        ),
                    });
                }
                Err(CommandError::Aborted.into())
            }
        }
    }

    async fn execution_with_prompt(
        &self,
        step: &WorkflowStep,
        session: &Session,
        runtime: &WorkflowRuntimeContext,
        substitution: crate::data::workflow_prompt_template::Substitution,
    ) -> Result<crate::engine::agent_runtime::execution::AgentExecution, EngineError> {
        if self.cancel.is_cancelled() {
            return Err(CommandError::Aborted.into());
        }
        // The access workflow admission admitted this step with.
        let workspace_access = self.access.step(step);
        let (step_plan, step_cwd) = step_project_view(
            self.project_plan.as_ref(),
            step.repo.as_deref(),
            step.repos.as_deref(),
            workspace_access,
        )?;
        let launch_engine = crate::command::commands::workspace_access::agent_engine_for(
            workspace_access,
            &self.engines.agent_engine,
        );
        // The step agent's definition as workflow admission admitted it (WI
        // 0142): its policy, settings profile and options all come from this
        // one snapshot, never a definition file read again mid-run. Only an
        // agent the run did not admit (a merge-fix agent chosen at merge-back)
        // is resolved here, on the blocking pool, and judged by the same policy
        // and capability validator below before anything is prepared for it.
        let def = match self.definitions.get(&runtime.step_agent) {
            Some(def) => def,
            None => {
                launch_engine
                    .resolve_definition_off_executor(session, &runtime.step_agent)
                    .await?
            }
        };
        let admitted_definition = def.clone();
        // Compute per-step overlays by merging config/env/CLI with step-level overlays.
        let source = if runtime.step_agent.as_str() == "aw" {
            launch_engine.workspace_exclusion_session(session)
        } else {
            launch_engine.workspace_overlay_session(session)
        };
        let collected = source.collected_overlays_from(
            self.cli_typed_overlays.clone(),
            self.flags.overlay_source,
            self.workflow_overlays.as_deref(),
            step.overlays.as_deref(),
        )?;

        crate::command::commands::launch_policy::report_docker_requests(
            &collected.docker,
            &mut **self.shared.lock().unwrap(),
        );

        // Resolve context overlays.
        let (mut context_overlays, system_prompt) = resolve_step_context(
            &self.shared,
            StepContextInput {
                session: session.clone(),
                git: Arc::clone(&self.engines.git_engine),
                specs: collected.context_overlays.clone(),
                agent: runtime.step_agent.clone(),
                definition: def.clone(),
                workflow_invocation_id: runtime.workflow_invocation_id,
                workflow_step_info: runtime.workflow_step_info.clone(),
                mounted: step_plan.as_ref().map(|plan| {
                    (
                        plan.access(),
                        plan.repos().iter().map(|r| r.binding).collect::<Vec<_>>(),
                    )
                }),
                identities: self.project_contexts.clone(),
            },
        )
        .await?;

        // A durable context replaces the host side of the ordinary workflow mount.
        if let Some(workspace) = &self.durable_context_dir {
            match context_overlays
                .iter_mut()
                .find(|o| o.scope == crate::engine::overlay::ContextScope::Workflow)
            {
                Some(existing) => existing.host_path = workspace.clone(),
                None => context_overlays.push(crate::engine::overlay::ContextOverlay {
                    scope: crate::engine::overlay::ContextScope::Workflow,
                    host_path: workspace.clone(),
                    container_path: std::path::PathBuf::from("/awman/context/workflow"),
                    permission: crate::engine::container::options::OverlayPermission::ReadWrite,
                }),
            }
        }

        if let Some(overlay) = context_overlays
            .iter()
            .find(|overlay| overlay.scope == crate::engine::overlay::ContextScope::Workflow)
        {
            self.shared
                .lock()
                .unwrap()
                .report_workflow_context_path(&overlay.host_path);
        }

        let correct_tag =
            workflow_agent_image_tag(session, &self.image_git_root, runtime.step_agent.as_str());
        // Every step shares the command's one outputs directory (WI 0137 §3).
        let directory_overlays = collected.directories;
        let mut command_mounts = runtime.command_mounts.clone();
        if let Some(TypedOverlay::Directory(directory)) = &self.work_item_overlay {
            command_mounts.push(directory.clone());
        }
        let outputs_dir = self.output_dir.as_ref();
        let system_prompt = match outputs_dir {
            Some(dir) => {
                command_mounts.push(crate::data::fs::command_outputs::output_dir_overlay(dir));
                Some(crate::engine::context_prompt::with_outputs_section(
                    system_prompt,
                    crate::engine::context_prompt::OutputsPromptRole::Step(&step.name),
                ))
            }
            None => system_prompt,
        };
        // The read-only section goes last, after the outputs section.
        let system_prompt = crate::command::commands::workspace_access::system_prompt_for(
            workspace_access,
            system_prompt,
            outputs_dir.is_some(),
            &context_overlays,
        );
        // The step's native start mode, permission modes and mount access, by
        // the resolver workflow admission already ran for this agent.
        let outcome = crate::command::commands::workflow_admission::workflow_agent_policy(
            &def,
            &self.flags,
            &self.engines,
            &runtime.step_agent,
            workspace_access,
            runtime.step_model.is_some(),
        )?;
        {
            let mut frontend = self.shared.lock().unwrap();
            for note in &outcome.notices {
                frontend.write_message(UserMessage {
                    level: note.level,
                    text: format!("workflow step '{}': {}", step.name, note.text),
                });
            }
        }
        let mut run_opts = AgentRunOptions {
            aw_manifest: None,
            agent_flags_origin: Some(flag_origin(&self.agent_flags)),
            host_copy: None,
            staging_cancel: Default::default(),
            workspace_plan: step_plan,
            working_dir_override: step_cwd,
            native_session: None,
            profile_state: None,
            settings_profile_name: None,
            automation_channel: None,
            command_secrets: self.engines.command_secrets(),
            // Set from the policy outcome below.
            yolo: None,
            auto: None,
            plan: self.flags.plan.then_some(PlanMode::Enabled),
            // Workflow agents run over stdio (workflow admission).
            launch_mode: crate::data::config::agents::LaunchMode::Stdio,
            allowed_tools: vec![],
            disallowed_tools: vec![],
            initial_prompt: Some(substitution.rendered),
            // Workflow agents run over stdio: the task rides in-band.
            first_prompt_out_of_band: false,
            first_task_out_of_band: false,
            allow_docker: self.flags.allow_docker,
            non_interactive: self.flags.non_interactive,
            structured_output: self.output_dir.is_some(),
            model: runtime.step_model.clone(),
            // Always `Some`: resolved here from the invoking session so the
            // engine never falls back to the worktree session's config.
            agent_flags: Some(self.agent_flags.agent_flags(runtime.step_agent.as_str())),
            env_passthrough: if collected.env_passthrough.is_empty() {
                None
            } else {
                Some(collected.env_passthrough)
            },
            directory_overlays,
            overlay_declarations: collected.declarations,
            ssh_directories: collected.ssh_directories,
            command_mounts,
            include_all_skills: collected.include_all_skills,
            named_skills: collected.named_skills,
            image_tag_override: Some(correct_tag),
            system_prompt,
            context_overlays,
            grant_env: self.grant_env.clone(),
        };
        outcome.apply_modes(&mut run_opts);
        run_opts.settings_profile_name = step
            .settings_profile
            .clone()
            .or_else(|| self.settings_profile.clone());
        crate::command::commands::aw_manifest_trust::check_with_access(
            &launch_engine,
            session,
            &runtime.step_agent,
            &mut run_opts,
            &mut self.shared.clone(),
            !self.unattended,
        )
        .await?;
        let policy = outcome.policy;
        let request = crate::command::commands::launch_policy::settings_profile::ProfileRequest {
            name: run_opts.settings_profile_name.clone(),
            agent_session: None,
            worker: self.engines.ephemeral_secrets.for_worker_command(),
        };
        // Entering the settings profile blocks, so it runs on the blocking
        // pool. Credentials mirror the same step in `chat` and `exec_prompt`
        // (resolved off the executor, refreshed near expiry); the build step
        // folds them into the container options.
        let mut profile = {
            let runtime_handle = self.engines.runtime.clone();
            let session = session.clone();
            let agent = runtime.step_agent.clone();
            let run_opts = run_opts.clone();
            tokio::task::spawn_blocking(move || {
                Ok::<_, EngineError>(
                    crate::command::commands::launch_policy::settings_profile::ProfileGuard::new(
                        crate::command::commands::launch_policy::settings_profile::enter_sync(
                            &session,
                            &agent,
                            &request,
                            &run_opts,
                            &def,
                            runtime_handle.clone(),
                        )?,
                        runtime_handle,
                    ),
                )
            })
            .await
            .map_err(|e| EngineError::Other(format!("preparing workflow step failed: {e}")))??
        };
        // `security.md` trigger (c): the workflow pre-step guard.
        let credentials = crate::command::launch::credentials::workflow_step_guard(
            &self.engines,
            &launch_engine,
            session,
            self.project_plan.as_ref(),
            &runtime.step_agent,
            &admitted_definition,
            &run_opts,
        )
        .await?;
        run_opts.profile_state = profile.get().map(|p| p.run_state());
        run_opts.settings_profile_name = profile.get().map(|p| p.execution_binding().name);
        if let Some(warning) = &credentials.warning {
            self.shared.lock().unwrap().write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("workflow step '{}': {warning}", step.name),
            });
        }
        let credentials = credentials.credentials;
        // Buffered, then replayed under one lock, so parallel steps' output
        // is never blocked behind this step's build.
        let mut workspace = WorkflowWorkspace {
            session: session.clone(),
            engine: launch_engine.clone(),
            agent: runtime.step_agent.clone(),
            options: AgentRunOptions {
                workspace_plan: run_opts.workspace_plan.clone(),
                working_dir_override: run_opts.working_dir_override.clone(),
                directory_overlays: run_opts.directory_overlays.clone(),
                overlay_declarations: run_opts.overlay_declarations.clone(),
                plan: run_opts.plan,
                aw_manifest: run_opts.aw_manifest.clone(),
                ..Default::default()
            },
            identity: None,
        };
        let lookup = workspace.clone();
        workspace.identity = tokio::task::spawn_blocking(move || lookup.current_identity())
            .await
            .map_err(|e| {
                EngineError::Other(format!("resolving workflow reuse workspace failed: {e}"))
            })??;
        let mut reports = self.shared.launch_reports();
        let instance = crate::command::launch::build_workflow_agent(
            &self.engines,
            crate::command::launch::BuildRequest {
                agent: runtime.step_agent.clone(),
                definition: admitted_definition,
                run_opts,
                session: session.clone(),
                launch_engine,
                credentials,
                policy,
                step: Some(step.name.clone()),
                window_step: runtime.source.step_name.clone(),
                identity: self.container_identity.clone(),
                host_settings: self.host_settings.clone(),
                recovery: crate::command::launch::RecoveryContext::workflow(
                    session,
                    self.unattended,
                ),
            },
            self.unattended,
            &self.cancel,
            &mut reports,
        )
        .await;
        reports.replay();
        let (gate, credential) = instance?;
        let instance = self.gated(gate, &step.name)?;
        let proxy =
            AgentFrontendProxy::new(self.shared.clone()).with_source(runtime.source.clone());
        if let Some(profile) = profile.get_mut() {
            let redaction = instance.output_redaction();
            redaction.absorb(&proxy.output_redaction());
            let caller = crate::command::commands::launch_policy::profile_recovery::caller_values(
                &self.engines,
                session,
            );
            profile.bind_git_identity(&self.grant_env)?;
            profile.bind_run_redaction(redaction, &caller)?;
            profile.bind_resource(&instance.handle_preview().name)?;
        }
        // Reports and profile binding may yield control to the caller after
        // the build gate; check again at the transport boundary.
        let instance = self.gated(
            crate::command::launch::start_gate(instance, &self.cancel).await,
            &step.name,
        )?;
        if let Some(profile) = profile.get_mut() {
            profile.launch_attempted()?;
        }
        let execution = instance.run_with_frontend(Box::new(proxy))?;
        self.launched.mark();
        {
            let mut workspaces = self.workspaces.lock().unwrap();
            workspaces.credentials.remove(&step.name);
            if let Some(credential) = credential {
                workspaces.credentials.insert(step.name.clone(), credential);
            }
            workspaces
                .steps
                .insert(step.name.clone(), execution.handle().id.clone());
            workspaces
                .launches
                .insert(execution.handle().id.clone(), workspace);
        }
        if let Some(profile) = profile.take() {
            self.profiles
                .lock()
                .unwrap()
                .insert(execution.handle().id.clone(), profile);
        }
        Ok(execution)
    }
}

#[async_trait::async_trait]
impl AgentExecutionFactory for CommandLayerFactory {
    fn settings_scope_matches(&self, current: &WorkflowStep, next: &WorkflowStep) -> bool {
        // The next step must resolve its manifest on the current checkout.
        if self.agent_flags.agent().as_deref() == Some("aw")
            || self.workspace_session.configured_agent().as_str() == "aw"
            || self.flags.agent.as_deref() == Some("aw")
            || [current, next]
                .iter()
                .any(|s| s.agent.as_deref() == Some("aw"))
        {
            return false;
        }
        // A different effective plan always needs a fresh container. Keep
        // ordinary and unmatched-global workflows on their existing path.
        let identity = |step: &WorkflowStep| -> Result<_, EngineError> {
            let access = self.access.step(step);
            let (workspace_plan, working_dir_override) = step_project_view(
                self.project_plan.as_ref(),
                step.repo.as_deref(),
                step.repos.as_deref(),
                access,
            )?;
            let engine = crate::command::commands::workspace_access::agent_engine_for(
                access,
                &self.engines.agent_engine,
            );
            let collected = engine
                .workspace_overlay_session(&self.workspace_session)
                .collected_overlays_from(
                    self.cli_typed_overlays.clone(),
                    self.flags.overlay_source,
                    self.workflow_overlays.as_deref(),
                    step.overlays.as_deref(),
                )?;
            let run = AgentRunOptions {
                workspace_plan,
                working_dir_override,
                directory_overlays: collected.directories,
                overlay_declarations: collected.declarations,
                ..Default::default()
            };
            let agent = match step.agent.as_deref().or(self.flags.agent.as_deref()) {
                Some(agent) => crate::data::session::AgentName::new(agent)?,
                None => self.workspace_session.configured_agent(),
            };
            let resolution =
                engine.agent_workspace_exclusions(&self.workspace_session, &agent, &run)?;
            Ok(crate::data::workspace::workspace_exclusion_identity(
                resolution.plans(),
            ))
        };
        let previous = {
            let workspaces = self.workspaces.lock().unwrap();
            workspaces
                .steps
                .get(&current.name)
                .and_then(|id| workspaces.launches.get(id))
                .cloned()
        };
        if !matches!((previous, identity(next)), (Some(previous), Ok(incoming)) if previous.identity == incoming)
        {
            return false;
        }
        let matches = current
            .settings_profile
            .as_ref()
            .or(self.settings_profile.as_ref())
            == next
                .settings_profile
                .as_ref()
                .or(self.settings_profile.as_ref());
        if matches {
            // The same live container can now represent the next step. Keep
            // its original storage identity through every reused step.
            let mut workspaces = self.workspaces.lock().unwrap();
            if let Some(id) = workspaces.steps.get(&current.name).cloned() {
                workspaces.steps.insert(next.name.clone(), id);
                workspaces.credentials.remove(&next.name);
                if let Some(credential) = workspaces.credentials.get(&current.name).copied() {
                    workspaces.credentials.insert(next.name.clone(), credential);
                }
            }
        }
        matches
    }

    fn execution_finished(
        &self,
        handle: crate::data::session::AgentHandle,
        successful_exit: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let profile = self.profiles.lock().unwrap().remove(&handle.id);
        {
            let mut workspaces = self.workspaces.lock().unwrap();
            let ended = workspaces.launches.remove(&handle.id);
            workspaces.steps.retain(|_, id| id != &handle.id);
            let kept = ended.and_then(|w| w.options.aw_manifest);
            for text in kept.iter().flat_map(|m| m.keep_forks()) {
                self.shared.lock().unwrap().write_message(UserMessage {
                    level: MessageLevel::Info,
                    text,
                });
            }
        }
        Box::pin(async move {
            if let Some(profile) = profile {
                // The pipeline's one turn-state rule; workflow steps do not
                // observe a native completion stream.
                let turn = crate::command::launch::RunEnd {
                    successful_exit,
                    native: crate::command::launch::NativeTurn::Unobserved,
                }
                .turn_state();
                let notices = match profile.leave(self.engines.runtime.clone(), turn).await {
                    Ok(m) => {
                        crate::command::commands::launch_policy::settings_profile::exit_notices(&m)
                    }
                    Err(error) => vec![UserMessage {
                        level: MessageLevel::Warning,
                        text: format!("settings profile remains closing: {error}"),
                    }],
                };
                for notice in notices {
                    self.shared.lock().unwrap().write_message(notice);
                }
            }
        })
    }

    async fn execution_for_step(
        &self,
        step: &WorkflowStep,
        session: &Session,
        runtime: &WorkflowRuntimeContext,
    ) -> Result<crate::engine::agent_runtime::execution::AgentExecution, EngineError> {
        self.execution_with_prompt(
            step,
            session,
            runtime,
            substitute_prompt(&step.prompt_template, self.work_item_context.as_ref()),
        )
        .await
    }

    async fn execution_for_rendered_step(
        &self,
        step: &WorkflowStep,
        session: &Session,
        runtime: &WorkflowRuntimeContext,
    ) -> Result<crate::engine::agent_runtime::execution::AgentExecution, EngineError> {
        self.execution_with_prompt(
            step,
            session,
            runtime,
            crate::data::workflow_prompt_template::Substitution {
                rendered: step.prompt_template.clone(),
                warnings: vec![],
            },
        )
        .await
    }

    fn inject_prompt(
        &self,
        execution: &crate::engine::agent_runtime::execution::AgentExecution,
        prompt: &str,
    ) -> Result<Option<()>, EngineError> {
        // Reuse the running container for the next step:
        // write the prompt followed by `\r` (Enter) directly into the running
        // container's PTY stdin. The Container Execution back-end returns
        // `Ok(true)` if it accepted the bytes (PTY-bridged backends do),
        // `Ok(false)` if it can't inject (inherit-stdio with no PTY) — in
        // which case we report `Ok(None)` and the engine launches a fresh
        // container.
        let workspace = self
            .workspaces
            .lock()
            .unwrap()
            .launches
            .get(&execution.handle().id)
            .cloned();
        if !workspace.is_some_and(|workspace| workspace.still_matches().unwrap_or(false)) {
            return Ok(None);
        }
        if !execution.prepare_workflow_reuse()? {
            return Ok(None);
        }
        if self.flags.allow_docker {
            self.shared.lock().unwrap().write_message(
                crate::command::commands::launch_policy::docker_warning(None),
            );
        }
        let mut payload = prompt.as_bytes().to_vec();
        payload.push(b'\r');
        match execution.try_inject_stdin(&payload)? {
            true => Ok(Some(())),
            false => Ok(None),
        }
    }

    async fn recover_auth_failure(
        &self,
        step_name: &str,
        agent: &crate::data::session::AgentName,
        output_tail: &str,
    ) -> Result<crate::engine::workflow::factory::AuthRecovery, EngineError> {
        use crate::engine::workflow::factory::AuthRecovery;
        let Some(spec) = refreshable_spec_for(agent) else {
            return Ok(AuthRecovery::NotApplicable);
        };
        if !(spec.is_auth_failure)(output_tail) {
            return Ok(AuthRecovery::NotApplicable);
        }
        let Some(monitor) = self.engines.credential_monitor.clone() else {
            return Ok(AuthRecovery::NotApplicable);
        };
        let Some(rejected) = self
            .workspaces
            .lock()
            .unwrap()
            .credentials
            .remove(step_name)
        else {
            return Ok(AuthRecovery::NotApplicable);
        };
        monitor.add_checkout_roots(self.ping_excluded_roots.clone());
        let outcome = monitor
            .recover_rejected(
                agent,
                crate::command::launch::credentials::CREDENTIAL_REFRESH_WAIT,
                rejected,
            )
            .await;
        if let Some(warning) = crate::command::launch::credentials::refresh_warning(&outcome) {
            self.shared.lock().unwrap().write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("workflow authentication recovery: {warning}"),
            });
            return Ok(AuthRecovery::Unchanged);
        }
        Ok(AuthRecovery::Retry)
    }

    async fn stop_agent(
        &self,
        handle: &crate::data::session::AgentHandle,
        interrupt: Option<crate::engine::agent_runtime::execution::CancelHandle>,
    ) -> Result<(), EngineError> {
        crate::engine::agent_runtime::session::stop_cancelled_agent(
            Arc::clone(&self.engines.runtime),
            handle.clone(),
            interrupt,
            None,
        )
        .await
    }
}

/// WI 0142 responsiveness: context resolution holds no frontend lock and
/// blocks no executor thread while it runs. Deterministic: a barrier orders
/// every step, no timers.
#[cfg(test)]
mod responsiveness_tests {
    use super::buffered_off_executor;
    use crate::command::launch::{BufferedLaunchReports, LaunchReports};
    use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
    use std::sync::{Arc, Barrier, Mutex};

    #[derive(Default)]
    struct Recorder(Vec<String>);
    impl UserMessageSink for Recorder {
        fn write_message(&mut self, msg: UserMessage) {
            self.0.push(msg.text);
        }
        fn replay_queued(&mut self) {}
    }
    impl LaunchReports for Recorder {}

    fn note(text: &str) -> UserMessage {
        UserMessage {
            level: MessageLevel::Info,
            text: text.into(),
        }
    }

    /// While the work is held on the blocking pool, the shared frontend can
    /// still be locked and written to, other tasks run on a one-thread
    /// executor, and the buffered reports (including those made before the
    /// work failed) replay only after release, in order.
    #[tokio::test(flavor = "current_thread")]
    async fn held_resolution_leaves_the_frontend_and_executor_free_and_replays_failures() {
        let frontend = Arc::new(Mutex::new(Recorder::default()));
        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let task = {
            let (frontend, held, release) = (frontend.clone(), held.clone(), release.clone());
            tokio::spawn(async move {
                buffered_off_executor(
                    move |reports: &mut BufferedLaunchReports| {
                        reports.write_message(note("before failure"));
                        held.wait();
                        release.wait();
                        Err::<(), &str>("resolution failed")
                    },
                    |reports| reports.replay(&mut *frontend.lock().unwrap()),
                )
                .await
            })
        };
        // Wait for the work to be held, off the executor thread.
        let at_barrier = held.clone();
        tokio::task::spawn_blocking(move || at_barrier.wait())
            .await
            .unwrap();
        // Another step still reports under the very lock replay will take.
        frontend.lock().unwrap().write_message(note("other step"));
        assert_eq!(frontend.lock().unwrap().0, ["other step"]);
        // The executor itself is free: a sibling task completes while held.
        assert_eq!(tokio::spawn(async { 7 }).await.unwrap(), 7);
        let release_work = release.clone();
        tokio::task::spawn_blocking(move || release_work.wait())
            .await
            .unwrap();
        let result = task.await.unwrap().unwrap();
        assert_eq!(result, Err("resolution failed"));
        assert_eq!(
            frontend.lock().unwrap().0,
            ["other step", "before failure"],
            "the report made before the failure replays after the work ends"
        );
    }

    /// Dropping the caller while the work is held (cancellation) lets the
    /// owned work finish and replays nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_resolution_finishes_its_owned_work_and_reports_to_nobody() {
        let frontend = Arc::new(Mutex::new(Recorder::default()));
        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (finished, finished_rx) = std::sync::mpsc::channel::<()>();
        let task = {
            let (frontend, held, release) = (frontend.clone(), held.clone(), release.clone());
            tokio::spawn(async move {
                buffered_off_executor(
                    move |reports: &mut BufferedLaunchReports| {
                        reports.write_message(note("never shown"));
                        held.wait();
                        release.wait();
                        finished.send(()).unwrap();
                    },
                    |reports| reports.replay(&mut *frontend.lock().unwrap()),
                )
                .await
            })
        };
        let at_barrier = held.clone();
        tokio::task::spawn_blocking(move || at_barrier.wait())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let release_work = release.clone();
        tokio::task::spawn_blocking(move || release_work.wait())
            .await
            .unwrap();
        // The abandoned work still ran to completion.
        tokio::task::spawn_blocking(move || finished_rx.recv().unwrap())
            .await
            .unwrap();
        assert!(frontend.lock().unwrap().0.is_empty());
    }
}

#[cfg(test)]
mod stuck_timeout_tests {
    #[test]
    fn workflow_stuck_countdown_keeps_its_lifecycle_default() {
        assert_eq!(
            super::workflow_step_stuck_timeout(),
            crate::engine::container::timing::DEFAULT_STUCK_TIMEOUT
        );
    }
}

#[cfg(test)]
mod exclusion_reuse_tests {
    use super::*;
    use awman_test_support::{fixtures::ConfigTree, TestCase, TestSandbox};

    #[test]
    fn reuse_compares_with_the_launch_identity_including_an_initial_global_miss() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::exec_workflow::factory::exclusion_reuse_tests::reuse_compares_with_the_launch_identity_including_an_initial_global_miss"));
        ConfigTree::new()
            .global(serde_json::json!({"workspace":{"excludedDirs":["node_modules"]}}))
            .write(&s, None);
        let env = crate::data::config::env::EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let session = Session::open_at_git_root(
            s.work(),
            s.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let engine = Arc::new(crate::engine::agent::AgentEngine::new(
            Arc::new(crate::engine::overlay::OverlayEngine::with_auth_resolver(
                crate::data::fs::AuthPathResolver::at_home(s.home()),
            )),
            Arc::new(crate::engine::container::ContainerRuntime::docker_in(env)),
        ));
        let mut workspace = WorkflowWorkspace {
            session,
            engine,
            agent: crate::data::session::AgentName::new("claude").unwrap(),
            options: AgentRunOptions::default(),
            identity: None,
        };
        assert_eq!(workspace.current_identity().unwrap(), None);
        assert!(workspace.still_matches().unwrap());
        std::fs::create_dir(s.work().join("node_modules")).unwrap();
        assert!(
            !workspace.still_matches().unwrap(),
            "an originally empty plan cannot reuse a container after a global target appears"
        );
        workspace.identity = workspace.current_identity().unwrap();
        assert!(workspace.still_matches().unwrap());
        std::fs::rename(s.work().join("node_modules"), s.work().join("previous")).unwrap();
        std::fs::create_dir(s.work().join("node_modules")).unwrap();
        assert!(
            !workspace.still_matches().unwrap(),
            "a replaced target needs a fresh launch"
        );
        s.finish();
    }
}
