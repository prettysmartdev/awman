//! Project-owned setup (WI 0045 §3a): scaffolding the project folder from the
//! existing templates, inspecting what the selected setup source is missing,
//! and the `project setup` command — init's bootstrap-image → refresh audit →
//! post-audit rebuild flow, run with the project folder as setup root and the
//! project's multi-repository launch plan.
//!
//! Nothing here writes to a bound repository. Every file is created below the
//! project folder through the no-follow repository tree, never over an
//! existing file, and a failed creation removes only what it created.
use crate::{
    command::{
        dispatch::{BuildContext, Engines},
        error::CommandError,
        headless::HeadlessDefaults,
        project::launch_plan::{preflight_project_agent, resolve_launch_plan, LaunchPlanRequest},
    },
    data::{
        config::work_items::WorkItemsConfig,
        fs::repo_tree::{RepoRelPath, RepoTree},
        init_files::{create_project_dockerfile, InitFileStatus},
        message::{UserMessage, UserMessageSink},
        project::{
            ProjectLeaseStore, ProjectUseLease, ProjectUseOwner, SetupRequirements, SetupRoot,
            SetupSource,
        },
        prompt::Prompt,
        session::{AgentName, Session},
        setup_step::SetupStep,
        step_status::StepStatus,
        workspace::WorkspaceAccess,
    },
    engine::{
        agent::AgentImageFrontend,
        error::EngineError,
        init::{
            frontend::{DockerfileSetupChoice, DockerfileSetupDecision, InitFrontend},
            summary::InitSummary,
            AuditDecision, AuditRunFailure, AuditScope, InitEngine, InitEngineOptions, InitPhase,
        },
    },
};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Files a creation attempt added, so cancellation/failure can remove exactly those.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct SetupScaffoldReport {
    /// Paths this attempt created, in creation order (directories before
    /// the files inside them).
    pub created: Vec<PathBuf>,
    /// Existing user files and directories left exactly as they were.
    pub kept: Vec<PathBuf>,
}

/// The project-owned setup directories, relative to the project folder,
/// in the existing `.awman/` artifact layout. `.awman/skills` is not one:
/// skill authoring creates it lazily, and an existing one is left intact.
const SETUP_DIRS: [&str; 3] = [".awman", ".awman/agents", ".awman/workflows"];

/// Create missing project-owned setup files from the existing templates under
/// `project_dir`: `Dockerfile.dev` (`templates::project_dockerfile_dev`) and
/// the `.awman/` artifact directories. Never overwrites, never follows links,
/// never writes outside `project_dir`, never touches a bound repo. Pure host
/// file work (no image build, no agent). The root `config.json` is the
/// project record and is written only by the project store.
pub fn scaffold_project_setup(project_dir: &Path) -> Result<SetupScaffoldReport, CommandError> {
    let mut report = SetupScaffoldReport::default();
    match scaffold_into(project_dir, &mut report) {
        Ok(()) => Ok(report),
        Err(e) => {
            rollback_project_setup(&report);
            Err(e)
        }
    }
}

fn scaffold_into(project_dir: &Path, report: &mut SetupScaffoldReport) -> Result<(), CommandError> {
    let unwritable = |reason: String| CommandError::ProjectSetupMissing {
        setup_source: "project",
        missing: vec![format!("{}: {reason}", project_dir.display())],
    };
    let meta = std::fs::symlink_metadata(project_dir).map_err(|e| unwritable(e.to_string()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(unwritable("not a real directory".into()));
    }
    let tree = RepoTree::open(project_dir).map_err(|e| unwritable(e.to_string()))?;
    for dir in SETUP_DIRS {
        let path = project_dir.join(dir);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                report.kept.push(path);
                continue;
            }
            Ok(_) => {
                return Err(unwritable(format!(
                    "{dir} exists and is not a real directory; refusing to replace it"
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(unwritable(e.to_string())),
        }
        tree.create_dir_all(&RepoRelPath::new(Path::new(dir)).expect("plain relative name"))
            .map_err(|e| unwritable(e.to_string()))?;
        report.created.push(path);
    }
    let rel = RepoRelPath::new(Path::new("Dockerfile.dev")).expect("plain name");
    let dockerfile = project_dir.join("Dockerfile.dev");
    match create_project_dockerfile(
        &tree,
        &rel,
        crate::data::templates::project_dockerfile_dev().as_bytes(),
    )
    .map_err(|e| unwritable(e.to_string()))?
    {
        InitFileStatus::Created => report.created.push(dockerfile),
        // A link, directory or other refused entry is never replaced.
        InitFileStatus::Skipped { reason } => return Err(unwritable(reason)),
        // An existing user Dockerfile is kept byte-for-byte.
        _ => report.kept.push(dockerfile),
    }
    Ok(())
}

/// Remove what `report.created` lists (and nothing else). Used when creation
/// fails after scaffolding. Files are removed only while they are still
/// regular files and directories only while empty; links are never followed.
pub fn rollback_project_setup(report: &SetupScaffoldReport) {
    for path in report.created.iter().rev() {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        let result = if meta.is_dir() && !meta.file_type().is_symlink() {
            std::fs::remove_dir(path)
        } else if meta.is_file() {
            std::fs::remove_file(path)
        } else {
            continue;
        };
        if let Err(e) = result {
            tracing::debug!(path = %path.display(), error = %e, "project setup rollback kept a path");
        }
    }
}

/// What the wizard shows for the chosen source.
///
/// `PrimaryRepo` inspects the primary repository's ordinary setup
/// (`.awman/config.json`, `Dockerfile.dev`, `.awman/Dockerfile.<agent>`).
/// `Project` inspects the project folder; before the project exists, the
/// files creation scaffolds (Dockerfile.dev) are reported missing and the
/// project record (config.json) is not, because the store writes it. A
/// missing source is never answered from another repository.
pub fn inspect_setup_requirements(
    source: SetupSource,
    primary_root: Option<&Path>,
    project_dir: Option<&Path>,
    agents: &[String],
) -> SetupRequirements {
    let unavailable = |dockerfile: &str| SetupRequirements {
        missing_config: true,
        missing_project_dockerfile: true,
        project_dockerfile: dockerfile.to_string(),
        missing_agent_dockerfiles: agents.to_vec(),
        unwritable: true,
        symlinked_entries: Vec::new(),
    };
    match source {
        SetupSource::PrimaryRepo => match primary_root {
            Some(root) if root.is_dir() => SetupRequirements::inspect(
                &SetupRoot::Repo {
                    root: root.to_path_buf(),
                },
                agents,
                None,
            ),
            _ => unavailable("Dockerfile.dev"),
        },
        SetupSource::Project => {
            let Some(dir) = project_dir else {
                return unavailable("Dockerfile.dev");
            };
            match std::fs::symlink_metadata(dir) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                    inspect_project_dir(dir, agents)
                }
                // Not created yet: creation writes config.json and
                // scaffolds the rest inside the projects directory.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => SetupRequirements {
                    missing_config: false,
                    missing_project_dockerfile: true,
                    project_dockerfile: "Dockerfile.dev".into(),
                    missing_agent_dockerfiles: agents.to_vec(),
                    unwritable: dir.parent().is_some_and(|p| {
                        p.exists()
                            && std::fs::metadata(p).map_or(true, |m| m.permissions().readonly())
                    }),
                    symlinked_entries: Vec::new(),
                },
                _ => SetupRequirements {
                    symlinked_entries: vec![dir.display().to_string()],
                    ..unavailable("Dockerfile.dev")
                },
            }
        }
    }
}

/// Inspect an existing project folder through the no-follow config reader.
fn inspect_project_dir(dir: &Path, agents: &[String]) -> SetupRequirements {
    // Only path selection matters for this pure filesystem inspection: the
    // Dockerfile layout is the same below a project folder and a checkout.
    let root = SetupRoot::Repo {
        root: dir.to_path_buf(),
    };
    let mut requirements = SetupRequirements::inspect(&root, agents, None);
    // A project's settings file is its root config.json, not .awman/config.json.
    requirements.missing_config = !matches!(
        crate::data::fs::config_file::read_config_file_within(dir, &dir.join("config.json")),
        Ok(Some(_))
    );
    requirements
}

/// `project setup` flags. `audit`: `Some(true)` runs the refresh agent
/// without asking (the explicit unattended opt-in), `Some(false)` never runs
/// it, `None` asks the frontend (headless API callers decline).
#[derive(Debug, Clone, Default)]
pub struct ProjectSetupFlags {
    pub audit: Option<bool>,
    pub build: bool,
    pub agent: Option<String>,
}

/// What happened to the optional refresh audit. Launch, audit and rebuild
/// failures are distinct from success and from each other; none of them
/// deletes or invalidates the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum AuditOutcome {
    /// The audit was not offered (setup source is not project-owned).
    NotOffered,
    /// The user (or an unattended caller) declined; no agent was launched.
    Declined,
    /// The audit ran successfully and the project images were refreshed.
    Completed,
    /// The refresh agent could not be started (bootstrap image, options,
    /// runtime or plan admission).
    LaunchFailed(String),
    /// The refresh agent ran and failed.
    AuditFailed(String),
    /// The audit was cancelled before or while its agent ran.
    Cancelled,
    /// The audit succeeded but rebuilding the project images failed.
    RebuildFailed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSetupOutcome {
    /// The name of the project that was set up.
    pub project_name: String,
    pub summary: InitSummary,
    pub audit: AuditOutcome,
}

impl ProjectSetupOutcome {
    /// The run's result in one sentence, with the next step when the refresh
    /// or an image build failed. Every frontend shows it after the steps.
    pub fn summary_line(&self) -> String {
        let project = super::actions::shell_quote(&self.project_name);
        let images_failed = self.summary.images_failed();
        match &self.audit {
            AuditOutcome::NotOffered | AuditOutcome::Declined if images_failed => {
                "Project setup did not prepare every image; review the failed steps above.".into()
            }
            AuditOutcome::NotOffered => "Project setup finished.".into(),
            AuditOutcome::Declined => {
                "Project setup finished; the Dockerfile refresh agent was not run.".into()
            }
            AuditOutcome::Completed => {
                "Project setup finished; the Dockerfile refresh agent completed and the project \
                 images were rebuilt."
                    .into()
            }
            AuditOutcome::LaunchFailed(reason) => {
                format!("The Dockerfile refresh agent could not be launched: {reason}. The project is kept. Resolve the launch error, then run `awman ready --project {project} --refresh` to retry.")
            }
            AuditOutcome::AuditFailed(reason) => {
                format!("The Dockerfile refresh agent failed: {reason}. The project and its files are kept. Review the agent output and any file changes, fix the reported issue, then run `awman ready --project {project} --refresh` to retry.")
            }
            AuditOutcome::Cancelled => format!(
                "The Dockerfile refresh was cancelled. The project and its files are kept. Run \
                 `awman ready --project {project} --refresh` to run it again."
            ),
            AuditOutcome::RebuildFailed(reason) => format!(
                "The Dockerfile refresh agent completed, but rebuilding the project images failed: \
                 {reason}. The project and edited Dockerfiles are kept. Fix the reported build error, then run `awman ready --project {project}` to rebuild."
            ),
        }
    }
}

impl AuditOutcome {
    /// The refresh was attempted and did not complete.
    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            Self::LaunchFailed(_) | Self::AuditFailed(_) | Self::Cancelled | Self::RebuildFailed(_)
        )
    }

    /// Classify a finished run. A post-audit pass this runtime cannot run
    /// (a warning) is a rebuild failure: the images were not refreshed.
    pub fn from_run(
        decision: AuditDecision,
        summary: &InitSummary,
        failure: Option<&AuditRunFailure>,
    ) -> Self {
        if decision == AuditDecision::Declined {
            return Self::Declined;
        }
        match failure {
            Some(AuditRunFailure::Cancelled) => return Self::Cancelled,
            Some(failure @ AuditRunFailure::Launch(_)) => {
                return Self::LaunchFailed(failure.reason())
            }
            Some(failure) => return Self::AuditFailed(failure.reason()),
            None => {}
        }
        match (
            &summary.audit,
            &summary.image_rebuild,
            &summary.agent_image_build,
        ) {
            (StepStatus::Done, StepStatus::Failed(e) | StepStatus::Warn(e), _) => {
                Self::RebuildFailed(e.clone())
            }
            (StepStatus::Done, _, StepStatus::Failed(e)) => Self::RebuildFailed(e.clone()),
            (StepStatus::Done, _, _) => Self::Completed,
            (StepStatus::Failed(e), _, _) => Self::AuditFailed(e.clone()),
            (other, _, _) => {
                Self::LaunchFailed(format!("the audit did not run ({})", other.label()))
            }
        }
    }
}

/// The refresh audit's scope for `session`: the project's multi-repository
/// launch plan with every binding mounted read-only and the project folder
/// writable at `/awman/project` (or, for a primary-repository project, its
/// Dockerfile writable there), preflighted for `agent` (prompt delivery and
/// additional-directory support) before anything is built or launched.
fn project_refresh_scope(
    session: &Session,
    engines: &Engines,
    agent: &AgentName,
) -> Result<AuditScope, CommandError> {
    let plan = resolve_launch_plan(
        session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: Some(agent),
            other_guest_paths: Vec::new(),
            checkouts: &[],
        },
    )?
    .ok_or(CommandError::ProjectPlanMissing)?;
    preflight_project_agent(
        &plan,
        &engines.agent_engine,
        session,
        agent,
        crate::data::config::LaunchMode::Stdio,
    )?;
    // The audit reads every repository but writes only `/awman/project`;
    // enforcement never depends on the prompt.
    let plan = std::sync::Arc::new(plan.for_setup_audit());
    if session.setup_root().is_project_owned() {
        Ok(AuditScope::for_plan(plan)?)
    } else {
        let dockerfile = session
            .effective_config()
            .dockerfile_path(session.setup_root().path());
        Ok(AuditScope::for_primary_plan(plan, &dockerfile)?)
    }
}

/// Admit `session`'s project refresh audit for `agent`: its scope and the
/// leases its run holds (the project use lease, and the writable-setup lease
/// when its plan mounts project setup read-write). `ready --refresh` fails
/// with the error; `init` and `project setup` report it as the audit's
/// launch failure ([`admit_accepted_audit`]).
pub(crate) fn admit_refresh_audit(
    session: &Session,
    engines: &Engines,
    agent: &AgentName,
) -> Result<(AuditScope, Vec<ProjectUseLease>), CommandError> {
    let scope = project_refresh_scope(session, engines, agent)?;
    let leases = crate::command::project::agent_launch::leases(
        session,
        Some(&scope.plan),
        engines.runtime.as_ref(),
    )?;
    Ok((scope, leases))
}

/// Admit an accepted `init` or `project setup` audit into `engine` and return
/// the leases it holds. One that cannot be admitted is reported as the
/// audit's launch failure: nothing is built and the run continues after the
/// audit.
pub(crate) fn admit_accepted_audit(
    engine: &mut InitEngine,
    engines: &Engines,
    agent: &AgentName,
    frontend: &mut dyn InitFrontend,
) -> Vec<ProjectUseLease> {
    match admit_refresh_audit(engine.session(), engines, agent) {
        Ok((scope, leases)) => {
            engine.set_audit_scope(Some(scope));
            leases
        }
        Err(error) => {
            engine.abandon_audit(
                frontend,
                AuditRunFailure::Launch(std::sync::Arc::new(EngineError::from(error))),
            );
            Vec::new()
        }
    }
}

/// A pinned named-project session whose setup source is the project folder.
fn require_project_owned(session: &Session) -> Result<&Path, CommandError> {
    let pin = session
        .project()
        .ok_or(CommandError::ProjectSetupNotProjectOwned)?;
    if pin.setup_source != SetupSource::Project || !pin.setup_root.is_project_owned() {
        return Err(CommandError::ProjectSetupNotProjectOwned);
    }
    let root = pin.setup_root.path();
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => Ok(root),
        // Missing selected setup is repaired or the source changed
        // explicitly; it never falls back to a repository.
        _ => Err(CommandError::ProjectSetupMissing {
            setup_source: "project",
            missing: vec![format!(
                "{} (restore the project folder, or use the primary repository's setup with \
                 `awman project edit {} --setup-source primary-repo`)",
                root.display(),
                shell_words::quote(pin.name.as_str()),
            )],
        }),
    }
}

/// The `project setup` command: bootstrap image → optional refresh audit →
/// rebuild, for the session's project-owned setup root. Requires a
/// named-project session with `SetupSource::Project` (else
/// `project_setup_not_project_owned`).
pub struct ProjectSetupCommand {
    flags: ProjectSetupFlags,
    engines: Engines,
    session: Session,
    headless: Option<HeadlessDefaults>,
    local_builder:
        Option<std::sync::Arc<dyn crate::engine::image_prep::builder::LocalImageBuilder>>,
    /// The invocation's cancel (a closed tab or an API cancel request); it
    /// stops the audit agent, as Ctrl-C does.
    cancel: tokio_util::sync::CancellationToken,
}

impl ProjectSetupCommand {
    pub fn new(flags: ProjectSetupFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
            headless: None,
            local_builder: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Stop the audit agent when `cancel` fires.
    pub fn with_cancellation(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Build and import builtin images with `builder` instead of the host
    /// builder.
    pub fn with_local_builder(
        mut self,
        builder: std::sync::Arc<dyn crate::engine::image_prep::builder::LocalImageBuilder>,
    ) -> Self {
        self.local_builder = Some(builder);
        self
    }

    /// Answer questions from `defaults` instead of the frontend. An
    /// unattended caller never launches the audit unless `flags.audit` is
    /// `Some(true)`.
    pub fn with_headless(mut self, defaults: HeadlessDefaults) -> Self {
        self.headless = Some(defaults);
        self
    }

    /// Construct from the catalogue-resolved input. Expected flags (the
    /// catalogue entry is registered by the CLI owner): `--audit`,
    /// `--no-audit`, `--build` (booleans) and `--agent <name>`.
    pub fn from_context(ctx: &BuildContext) -> Result<Self, CommandError> {
        let audit = match (ctx.flags.bool("audit"), ctx.flags.bool("no-audit")) {
            (true, true) => {
                return Err(CommandError::InvalidFlagValue {
                    command: vec!["project".into(), "setup".into()],
                    flag: "no-audit".into(),
                    reason: "--audit and --no-audit cannot be combined".into(),
                })
            }
            (true, false) => Some(true),
            (false, true) => Some(false),
            (false, false) => None,
        };
        let command = Self::new(
            ProjectSetupFlags {
                audit,
                build: ctx.flags.bool("build"),
                agent: ctx.flags.string("agent"),
            },
            ctx.engines.clone(),
            ctx.session.clone(),
        )
        .with_cancellation(ctx.cancel.clone());
        Ok(
            match crate::command::commands::init::InitCommand::headless_for(ctx.caller.frontend()) {
                Some(defaults) => command.with_headless(defaults),
                None if ctx.flags.bool("headless") => {
                    command.with_headless(HeadlessDefaults::cli())
                }
                None => command,
            },
        )
    }

    pub fn flags(&self) -> &ProjectSetupFlags {
        &self.flags
    }

    pub async fn run_with_frontend(
        self,
        frontend: &mut dyn InitFrontend,
    ) -> Result<ProjectSetupOutcome, CommandError> {
        require_project_owned(&self.session)?;
        // Every project container needs the complete multi-mount layout; a
        // runtime without it (sbx) is refused before anything is built.
        let runtime = self.engines.runtime.clone();
        if !runtime.capabilities().project_workspace() {
            return Err(CommandError::ProjectRuntimeUnsupported {
                runtime: runtime.display_name().into(),
            });
        }
        let agent = AgentName::new(
            self.flags
                .agent
                .clone()
                .unwrap_or_else(|| self.session.configured_agent().as_str().to_string()),
        )?;
        let setup_root = self.session.setup_root();
        let mut options = InitEngineOptions::for_repo(
            agent.clone(),
            false,
            self.session.git_root().to_path_buf(),
            crate::command::prompts::dockerfile_setup(),
            crate::command::launch::audit::CommandAuditLauncher::shared(self.engines.clone()),
        );
        options.setup_root = setup_root.clone();
        options.audit_non_interactive = self.headless.is_some();
        options.local_builder = self.local_builder.clone();
        options.cancel = self.cancel.clone();
        let mut engine = InitEngine::new(
            std::sync::Arc::new(self.session.clone()),
            self.engines.git_engine.clone(),
            runtime.clone(),
            self.engines.agent_engine.clone(),
            options,
        );
        // The project is in use for the whole run, from its first settings
        // write. The writable-setup lease comes later: the store's
        // revision-checked settings writes refuse while one is held.
        let leases = ProjectLeaseStore::from_env(self.session.env())?;
        let endpoint = crate::command::project::agent_launch::launch_endpoint(runtime.as_ref());
        let project = self
            .session
            .project()
            .ok_or(CommandError::ProjectPlanMissing)?;
        let (project_id, project_name) = (project.project_id, project.name.to_string());
        let _use = leases.acquire_launch_use(
            project_id,
            ProjectUseOwner::Session(self.session.id()),
            endpoint,
        )?;
        let mut setup = ProjectSetupFrontend {
            inner: frontend,
            audit: self.flags.audit,
            headless: self.headless.clone(),
        };
        // Config and path choices are finished before the audit plan is
        // frozen. Store writes update the engine's session pin without
        // granting new binding authority; settings writes keep the pin's
        // setup source, which was checked on entry.
        let decision = engine.run_until_audit_decision(&mut setup).await?;
        let _audit_leases = match decision {
            AuditDecision::Accepted => {
                admit_accepted_audit(&mut engine, &self.engines, &agent, &mut setup)
            }
            AuditDecision::Declined => Vec::new(),
        };
        // `--build` prepares the project images, from the project folder,
        // under the same build rules, unless a successful audit already
        // prepared them all again. Ctrl-C cancels the whole run.
        let build = self.flags.build;
        let cancel = self.cancel.clone();
        let run = async {
            let mut summary = engine.run_to_completion(&mut setup).await?;
            if build && summary.audit != StepStatus::Done && !cancel.is_cancelled() {
                let images = engine.rebuild_setup_images(&mut setup).await;
                summary.image_build = images.base_status();
                summary.agent_image_build = images.agents_status();
            }
            Ok::<_, EngineError>(summary)
        };
        // A cancel (Ctrl-C in the CLI) stops the run, which still stops and
        // removes its audit agent before it returns.
        let summary = run.await?;
        let frontend = setup.inner;
        let audit = AuditOutcome::from_run(decision, &summary, engine.audit_failure());
        frontend.report_summary(&summary);
        frontend.replay_queued();
        Ok(ProjectSetupOutcome {
            project_name,
            summary,
            audit,
        })
    }
}

/// Applies the audit decision (explicit flag, else headless default, else
/// the wrapped frontend) and answers unattended questions; forwards every
/// report to the frontend it wraps.
struct ProjectSetupFrontend<'a> {
    inner: &'a mut dyn InitFrontend,
    audit: Option<bool>,
    headless: Option<HeadlessDefaults>,
}

impl UserMessageSink for ProjectSetupFrontend<'_> {
    fn write_message(&mut self, msg: UserMessage) {
        self.inner.write_message(msg);
    }
    fn replay_queued(&mut self) {
        self.inner.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.inner.report_image_stale(warning);
    }
}

impl AgentImageFrontend for ProjectSetupFrontend<'_> {
    fn audit_session(
        &mut self,
        facts: crate::data::launch_metadata::LaunchFacts,
    ) -> crate::engine::agent::AuditSession<'_> {
        self.inner.audit_session(facts)
    }

    fn report_step_status(&mut self, step: &SetupStep, status: StepStatus) {
        self.inner.report_step_status(step, status);
    }
    fn container_frontend(
        &mut self,
    ) -> Box<dyn crate::engine::agent_runtime::frontend::AgentFrontend> {
        self.inner.container_frontend()
    }
}

impl InitFrontend for ProjectSetupFrontend<'_> {
    fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
        Ok(false)
    }
    fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
        match (self.audit, &self.headless) {
            (Some(explicit), _) => Ok(explicit),
            // Unattended creation must request the audit explicitly.
            (None, Some(defaults)) => Ok(defaults.run_audit()),
            (None, None) => self.inner.ask_run_audit(),
        }
    }
    fn ask_work_items_setup(&mut self) -> Result<Option<WorkItemsConfig>, EngineError> {
        Ok(None)
    }
    fn ask_dockerfile_setup(
        &mut self,
        prompt: &Prompt<DockerfileSetupChoice>,
        root: &Path,
        dockerfile_path: &str,
    ) -> Result<DockerfileSetupDecision, EngineError> {
        match &self.headless {
            Some(defaults) => Ok(defaults.dockerfile_setup()),
            None => self
                .inner
                .ask_dockerfile_setup(prompt, root, dockerfile_path),
        }
    }
    fn report_phase(&mut self, phase: &InitPhase) {
        self.inner.report_phase(phase);
    }
    fn report_summary(&mut self, _: &InitSummary) {}
}

/// Full refresh-audit orchestration against a fake runtime.
#[cfg(test)]
#[path = "setup/tests.rs"]
pub(crate) mod orchestration_tests;
