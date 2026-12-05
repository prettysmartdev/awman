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
        config::env::EnvSnapshot,
        config::work_items::WorkItemsConfig,
        fs::repo_tree::{RepoRelPath, RepoTree},
        init_files::{create_project_dockerfile, InitFileStatus},
        message::{MessageLevel, UserMessage, UserMessageSink},
        project::{SetupRequirements, SetupRoot, SetupSource},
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
            AuditRunFailure, AuditScope, InitEngine, InitEngineOptions, InitPhase,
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
/// in the existing `.awman/` artifact layout.
const SETUP_DIRS: [&str; 4] = [
    ".awman",
    ".awman/agents",
    ".awman/workflows",
    ".awman/skills",
];

/// Create missing project-owned setup files from the existing templates under
/// `project_dir`: `Dockerfile.dev` (`templates::project_dockerfile_dev`) and
/// the `.awman/` artifact directories. Never overwrites, never follows links,
/// never writes outside `project_dir`, never touches a bound repo. Pure host
/// file work (no image build, no agent). The root `config.json` is the
/// project record and is written only by the project store.
pub fn scaffold_project_setup(
    project_dir: &Path,
    _env: &EnvSnapshot,
) -> Result<SetupScaffoldReport, CommandError> {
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
    /// The audit succeeded but rebuilding the project images failed.
    RebuildFailed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSetupOutcome {
    pub summary: InitSummary,
    pub audit: AuditOutcome,
}

impl AuditOutcome {
    /// The refresh was attempted and did not complete.
    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            Self::LaunchFailed(_) | Self::AuditFailed(_) | Self::RebuildFailed(_)
        )
    }

    /// Classify a finished run.
    pub fn from_run(
        accepted: bool,
        summary: &InitSummary,
        failure: Option<&AuditRunFailure>,
    ) -> Self {
        if !accepted {
            return Self::Declined;
        }
        match failure {
            Some(AuditRunFailure::Launch(reason)) => return Self::LaunchFailed(reason.clone()),
            Some(AuditRunFailure::Audit(reason)) => return Self::AuditFailed(reason.clone()),
            None => {}
        }
        match (
            &summary.audit,
            &summary.image_rebuild,
            &summary.agent_image_build,
        ) {
            (StepStatus::Done, StepStatus::Failed(e), _) => Self::RebuildFailed(e.clone()),
            (StepStatus::Done, _, StepStatus::Failed(e)) => Self::RebuildFailed(e.clone()),
            (StepStatus::Done, _, _) => Self::Completed,
            (StepStatus::Failed(e), _, _) => Self::AuditFailed(e.clone()),
            (other, _, _) => Self::LaunchFailed(format!("the audit did not run ({other:?})")),
        }
    }
}

/// The refresh audit's scope for `session`: the project's multi-repository
/// launch plan with every binding mounted read-only and the project folder
/// writable at `/awman/project`, preflighted for `agent` (prompt delivery and
/// additional-directory support) before anything is built or launched.
pub fn project_audit_scope(
    session: &Session,
    engines: &Engines,
    agent: &AgentName,
) -> Result<AuditScope, CommandError> {
    require_project_owned(session)?;
    project_refresh_scope(session, engines, agent)
}

pub(crate) fn project_refresh_scope(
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
                "{} (restore the project folder or change the setup source)",
                root.display()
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
}

impl ProjectSetupCommand {
    pub fn new(flags: ProjectSetupFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
            headless: None,
            local_builder: None,
        }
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
                return Err(CommandError::Other(
                    "--audit and --no-audit cannot be combined".into(),
                ))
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
        );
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
        let mut engine = InitEngine::new(
            std::sync::Arc::new(self.session.clone()),
            self.engines.git_engine.clone(),
            self.engines.overlay_engine.clone(),
            runtime.clone(),
            self.engines.agent_engine.clone(),
            options,
        );
        // Finish any config/path choices before freezing the audit plan and
        // acquiring the writable-setup lease. Store writes update the engine's
        // session pin without granting new binding authority.
        {
            let mut setup = ProjectSetupFrontend {
                inner: frontend,
                audit: Some(false),
                headless: self.headless.clone(),
                scope_error: None,
                accepted: false,
            };
            while *engine.phase() != InitPhase::AwaitingAuditDecision {
                engine.step(&mut setup).await?;
            }
        }
        let (audit, scope_error) = if self.flags.audit == Some(false) {
            (None, None)
        } else {
            match project_audit_scope(engine.session(), &self.engines, &agent) {
                Ok(scope) => (Some(scope), None),
                Err(error) => (None, Some(error.to_string())),
            }
        };
        let _leases = match &audit {
            Some(scope) => crate::command::project::agent_launch::leases(
                engine.session(),
                Some(&scope.plan),
                self.engines.runtime.as_ref(),
            )?,
            None => Vec::new(),
        };
        engine.set_audit_scope(audit);
        let mut answering = ProjectSetupFrontend {
            inner: frontend,
            audit: self.flags.audit,
            headless: self.headless.clone(),
            scope_error: scope_error.clone(),
            accepted: false,
        };
        let mut summary = engine
            .run_to_completion(&mut answering)
            .await
            .map_err(CommandError::from)?;
        let accepted = answering.accepted;
        let failure = match (&scope_error, accepted) {
            (Some(reason), true) => Some(AuditRunFailure::Launch(reason.clone())),
            _ => engine.audit_failure().cloned(),
        };
        if let Some(AuditRunFailure::Launch(reason)) = &failure {
            summary.audit =
                StepStatus::Failed(format!("the refresh agent could not be launched: {reason}"));
        }
        let audit = AuditOutcome::from_run(accepted, &summary, failure.as_ref());
        // `--build` without an audit still prepares the project images,
        // from the project folder, under the same build rules.
        if self.flags.build && !accepted {
            if engine.imports_images() {
                let (base, agent) = engine.prepare_import_images(true, frontend).await;
                summary.image_build = base;
                summary.agent_image_build = agent;
            } else {
                build_project_images(
                    runtime.as_ref(),
                    &setup_root,
                    engine.session(),
                    agent.as_str(),
                    &mut summary,
                    frontend,
                );
            }
        }
        frontend.report_summary(&summary);
        frontend.replay_queued();
        Ok(ProjectSetupOutcome { summary, audit })
    }
}

/// Build the project base image and every agent image with a Dockerfile in
/// the project folder, with the project folder as the build context.
pub fn build_project_images(
    runtime: &dyn crate::engine::agent_runtime::AgentRuntimeEngine,
    setup_root: &SetupRoot,
    session: &Session,
    agent: &str,
    summary: &mut InitSummary,
    sink: &mut dyn InitFrontend,
) {
    use crate::data::image_tags::{setup_agent_image_tag, setup_project_image_tag};
    use crate::engine::container::BuildRequest;
    let dockerfile = session
        .effective_config()
        .dockerfile_path(setup_root.path());
    let base = setup_project_image_tag(setup_root);
    let mut out =
        |line: &str| sink.report_step_status(&SetupStep::output(line), StepStatus::Running);
    let built = BuildRequest::for_setup_root(&base, &dockerfile, setup_root, false)
        .and_then(|request| runtime.build_image(&request, &mut out));
    summary.image_build = match built {
        Ok(()) => StepStatus::Done,
        Err(e) => StepStatus::Failed(e.to_string()),
    };
    if !matches!(summary.image_build, StepStatus::Done) {
        summary.agent_image_build = StepStatus::Skipped;
        return;
    }
    summary.agent_image_build = StepStatus::Skipped;
    let paths = setup_root.dockerfiles(None);
    // Only Dockerfiles of known, trusted agent definitions are built (M7).
    let (mut agents, skipped) =
        crate::engine::agent::registry::AgentRegistry::buildable_agent_dockerfiles(
            session,
            paths.discover_agent_dockerfiles(),
        );
    for name in skipped {
        sink.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Warning,
            text: format!(
                "skipped .awman/Dockerfile.{name}: no trusted agent definition named {name:?}; check the agent name, define a custom agent with `new agent NAME` if needed, then run `ready --agent NAME` in the project tab to review its definition and prepare its image"
            ),
        });
    }
    agents.sort_by_key(|(name, _)| name != agent);
    for (name, file) in agents {
        let tag = setup_agent_image_tag(setup_root, &name);
        let mut out =
            |line: &str| sink.report_step_status(&SetupStep::output(line), StepStatus::Running);
        let result = BuildRequest::for_setup_root(&tag, &file, setup_root, false)
            .and_then(|request| runtime.build_image(&request, &mut out));
        summary.agent_image_build = match result {
            Ok(()) if !matches!(summary.agent_image_build, StepStatus::Failed(_)) => {
                StepStatus::Done
            }
            Ok(()) => summary.agent_image_build.clone(),
            Err(e) => StepStatus::Failed(format!("{name}: {e}")),
        };
    }
}

/// Applies the audit decision (explicit flag, else headless default, else
/// the wrapped frontend) and answers unattended questions; forwards every
/// report to the frontend it wraps.
struct ProjectSetupFrontend<'a> {
    inner: &'a mut dyn InitFrontend,
    audit: Option<bool>,
    headless: Option<HeadlessDefaults>,
    scope_error: Option<String>,
    accepted: bool,
}

impl UserMessageSink for ProjectSetupFrontend<'_> {
    fn write_message(&mut self, msg: UserMessage) {
        self.inner.write_message(msg);
    }
    fn replay_queued(&mut self) {
        self.inner.replay_queued();
    }
}

impl AgentImageFrontend for ProjectSetupFrontend<'_> {
    fn audit_frontend(
        &mut self,
        facts: crate::data::launch_metadata::LaunchFacts,
        interactive: bool,
    ) -> Box<dyn crate::engine::agent_runtime::frontend::AgentFrontend> {
        self.inner.audit_frontend(facts, interactive)
    }
    fn audit_started(
        &mut self,
        execution: &crate::engine::agent_runtime::execution::AgentExecution,
    ) {
        self.inner.audit_started(execution);
    }
    fn audit_finished(&mut self, exit_code: i32) {
        self.inner.audit_finished(exit_code);
    }
    fn drain_audit_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.inner.drain_audit_output()
    }
    fn audit_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.inner.audit_cancellation()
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
        let accepted = match (self.audit, &self.headless) {
            (Some(explicit), _) => explicit,
            // Unattended creation must request the audit explicitly.
            (None, Some(defaults)) => defaults.run_audit(),
            (None, None) => self.inner.ask_run_audit()?,
        };
        self.accepted = accepted;
        if accepted {
            if let Some(reason) = &self.scope_error {
                self.inner.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("project refresh agent cannot launch: {reason}. The project is kept; resolve this launch problem, then run ready --refresh in its project tab to retry."),
                });
                // Nothing to audit with: skip the bootstrap builds as well.
                return Ok(false);
            }
        }
        Ok(accepted)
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

/// Full refresh-audit orchestration with a fake runtime whose agent exits
/// with a chosen code (an execution can only be constructed in-crate): a
/// successful audit rebuilds the project base, then every agent image, from
/// the project folder; an agent failure and a rebuild failure are reported
/// apart. Two private repositories with different toolchains are bound.
#[cfg(test)]
pub(crate) mod orchestration_tests {
    use super::*;
    use crate::command::project::ops::{
        ProjectDraft, ProjectOperations, RepoDraft, RepoDraftSource,
    };
    use crate::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    use crate::data::project::{ProjectRecord, ProjectStore};
    use crate::data::session::{AgentHandle, SessionOpenOptions, StaticGitRootResolver};
    use crate::engine::agent_runtime::execution::{
        AgentExecution, AgentExitInfo, AgentHandlePreview, AgentInstance, CancelHandle,
        ExecutionBackend,
    };
    use crate::engine::agent_runtime::frontend::{AgentFrontend, AgentIo};
    use crate::engine::agent_runtime::{
        AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition, ResolvedAgentOptions,
    };
    use crate::engine::container::BuildRequest;
    use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
    use awman_test_support::{TestCase, TestSandbox};
    use std::sync::{Arc, Mutex};

    struct Exit(Result<i32, &'static str>);
    impl ExecutionBackend for Exit {
        fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
            Ok(AgentExitInfo {
                exit_code: self.0.map_err(|error| EngineError::Other(error.into()))?,
                signal: None,
                started_at: chrono::Utc::now(),
                ended_at: chrono::Utc::now(),
            })
        }
        fn cancel(&self) -> Result<(), EngineError> {
            Ok(())
        }
        fn cancel_handle(&self) -> CancelHandle {
            CancelHandle::new(|| Ok(()))
        }
    }
    #[derive(Debug)]
    struct TerminalObservation {
        interactive: bool,
        size: Option<(u16, u16)>,
        input: Option<Vec<u8>>,
        resize: Option<(u16, u16)>,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SessionFailure {
        Launch,
        Wait,
    }
    struct Agent {
        exit: i32,
        interactive: bool,
        terminal: Arc<Mutex<Vec<TerminalObservation>>>,
        cancel_wait: Option<Arc<CancelWait>>,
        cancel_on_start: Option<tokio_util::sync::CancellationToken>,
        failure: Option<SessionFailure>,
    }
    impl AgentInstance for Agent {
        fn handle_preview(&self) -> AgentHandlePreview {
            AgentHandlePreview {
                id: "audit".into(),
                name: "audit".into(),
                image: "audit".into(),
            }
        }
        fn run_with_frontend(
            self: Box<Self>,
            mut frontend: Box<dyn AgentFrontend>,
        ) -> Result<AgentExecution, EngineError> {
            let mut io = frontend.take_io();
            self.terminal.lock().unwrap().push(TerminalObservation {
                interactive: self.interactive,
                size: io.initial_size,
                input: io.stdin_rx.try_recv().ok(),
                resize: io.resize.as_mut().and_then(|rx| rx.try_recv().ok()),
            });
            let _ = io.stdout.send(b"refresh agent ready\r\n".to_vec());
            let _ = io.stderr.send(b"refresh diagnostic\r\n".to_vec());
            if self.failure == Some(SessionFailure::Launch) {
                return Err(EngineError::Other("injected session launch failure".into()));
            }
            frontend.report_status(
                crate::engine::agent_runtime::frontend::AgentStatus::Running {
                    container_name: "audit".into(),
                },
            );
            let (tx, _) = tokio::sync::broadcast::channel(4);
            if let Some(cancel) = &self.cancel_on_start {
                cancel.cancel();
            }
            Ok(AgentExecution::new(
                AgentHandle {
                    id: "audit".into(),
                    name: "audit".into(),
                    image_tag: "audit".into(),
                    started_at: chrono::Utc::now(),
                },
                match &self.cancel_wait {
                    Some(wait) => Box::new(wait.clone()),
                    None => Box::new(Exit(if self.failure == Some(SessionFailure::Wait) {
                        Err("injected session wait failure")
                    } else {
                        Ok(self.exit)
                    })),
                },
                Arc::new(tx),
                None,
            ))
        }
    }

    #[derive(Default)]
    struct CancelWait {
        cancelled: Mutex<bool>,
        reaped: std::sync::atomic::AtomicBool,
        changed: std::sync::Condvar,
    }
    impl ExecutionBackend for Arc<CancelWait> {
        fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
            let (cancelled, _) = self
                .changed
                .wait_timeout_while(
                    self.cancelled.lock().unwrap(),
                    std::time::Duration::from_secs(3),
                    |cancelled| !*cancelled,
                )
                .unwrap();
            assert!(
                *cancelled,
                "active refresh must cancel its owned runtime execution"
            );
            self.reaped.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::new(Exit(Ok(130))).wait_blocking()
        }
        fn cancel(&self) -> Result<(), EngineError> {
            *self.cancelled.lock().unwrap() = true;
            self.changed.notify_all();
            Ok(())
        }
        fn cancel_handle(&self) -> CancelHandle {
            let this = self.clone();
            CancelHandle::new(move || this.cancel())
        }
    }

    /// Records builds/launches; the agent exits with `exit`; builds after
    /// the first `succeed_builds` fail.
    struct Runtime {
        caps: Capabilities,
        exit: i32,
        succeed_builds: usize,
        builds: Mutex<Vec<BuildRequest>>,
        launches: Mutex<Vec<Option<String>>>,
        argv: Mutex<Vec<Vec<String>>>,
        credential_files: Mutex<Vec<(PathBuf, String)>>,
        source_store: Option<Arc<crate::engine::image_prep::contracts::Store>>,
        audit_edit: Mutex<Option<PathBuf>>,
        terminal: Arc<Mutex<Vec<TerminalObservation>>>,
        cancel_wait: Mutex<Option<Arc<CancelWait>>>,
        cancel_on_start: Mutex<Option<tokio_util::sync::CancellationToken>>,
        cleanup: Mutex<Vec<&'static str>>,
        failure: Mutex<Option<SessionFailure>>,
    }
    impl AgentRuntimeEngine for Runtime {
        fn ready_agent(
            &self,
            _: &str,
            _: crate::engine::agent_runtime::ReadyAgentOptions,
            _: &mut dyn UserMessageSink,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
            match &self.source_store {
                Some(store) => store.image_exists(tag),
                None => Ok(true),
            }
        }
        fn import_image(
            &self,
            request: &crate::engine::agent_runtime::ImageImportRequest,
            sink: &mut dyn UserMessageSink,
        ) -> Result<crate::engine::agent_runtime::ImportedImage, EngineError> {
            self.source_store
                .as_ref()
                .expect("import runtime")
                .import_image(request, sink)
        }
        fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
            Ok(Some("/home/awman".into()))
        }
        fn inspect_image(
            &self,
            tag: &str,
        ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
            Ok(Some(crate::engine::container::runtime::ImageMetadata {
                id: format!("sha256:{}", "a".repeat(64)),
                manifest_digest: None,
                tags: vec![tag.into()],
                labels: self
                    .builds
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|build| build.reference == tag)
                    .map(|build| build.labels.clone())
                    .unwrap_or_default(),
                size_bytes: 0,
            }))
        }
        fn build_image(
            &self,
            request: &BuildRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<(), EngineError> {
            assert!(
                self.source_store.is_none(),
                "builtin must use the source builder"
            );
            let mut builds = self.builds.lock().unwrap();
            builds.push(request.clone());
            if builds.len() > self.succeed_builds {
                return Err(EngineError::Container("toolchain unavailable".into()));
            }
            Ok(())
        }
        fn runtime_name(&self) -> &'static str {
            "test"
        }
        fn display_name(&self) -> &'static str {
            "fake runtime"
        }
        fn capabilities(&self) -> &Capabilities {
            &self.caps
        }
        fn is_available(&self) -> bool {
            true
        }
        fn build(
            &self,
            options: ResolvedAgentOptions,
        ) -> Result<Box<dyn AgentInstance>, EngineError> {
            let ResolvedAgentOptions::Container(options) = options else {
                panic!("container paradigm");
            };
            self.argv.lock().unwrap().push(
                crate::engine::container::AgentArgv::from_options(&options)
                    .unwrap()
                    .append_to(options.entrypoint.as_ref().unwrap().0.clone()),
            );
            if let Some(path) = self.audit_edit.lock().unwrap().as_ref() {
                std::fs::write(path, "FROM scratch\nRUN echo refreshed\n").unwrap();
            }
            if let Some(store) = &self.source_store {
                assert_eq!(
                    store.imports.lock().unwrap().len(),
                    1,
                    "import before audit"
                );
                if self.succeed_builds == 2 {
                    store
                        .fail_build
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            self.launches
                .lock()
                .unwrap()
                .push(options.seeded_prompt.clone());
            self.credential_files.lock().unwrap().extend(
                options.refreshable_credentials.iter().map(|credential| {
                    (
                        credential.staged_path.clone(),
                        std::fs::read_to_string(&credential.staged_path).unwrap(),
                    )
                }),
            );
            Ok(Box::new(Agent {
                exit: self.exit,
                interactive: options.interactive,
                terminal: self.terminal.clone(),
                cancel_wait: self.cancel_wait.lock().unwrap().clone(),
                cancel_on_start: self.cancel_on_start.lock().unwrap().clone(),
                failure: *self.failure.lock().unwrap(),
            }))
        }
        fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
            unreachable!()
        }
        fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
            self.cleanup.lock().unwrap().push("stop");
            Ok(())
        }
        fn remove_agent(&self, _: &str) -> Result<(), EngineError> {
            self.cleanup.lock().unwrap().push("remove");
            Ok(())
        }
        fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
            unreachable!()
        }
    }

    struct Null;
    impl UserMessageSink for Null {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl AgentFrontend for Null {
        fn report_status(&mut self, _: crate::engine::agent_runtime::frontend::AgentStatus) {}
        fn report_progress(&mut self, _: crate::engine::agent_runtime::frontend::AgentProgress) {}
        fn take_io(&mut self) -> AgentIo {
            let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
            let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
            let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
            AgentIo {
                stdout,
                stderr,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            }
        }
    }
    /// Accepts the audit when asked.
    #[derive(Default)]
    struct Accept {
        existing: Option<String>,
        interactive: Vec<bool>,
        exits: Vec<i32>,
        summaries: Vec<InitSummary>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        cancel_on_start: bool,
    }
    impl UserMessageSink for Accept {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl AgentImageFrontend for Accept {
        fn audit_frontend(
            &mut self,
            _: crate::data::launch_metadata::LaunchFacts,
            interactive: bool,
        ) -> Box<dyn AgentFrontend> {
            self.interactive.push(interactive);
            Box::new(Null)
        }
        fn audit_finished(&mut self, code: i32) {
            self.exits.push(code);
        }
        fn audit_started(&mut self, _: &AgentExecution) {
            if self.cancel_on_start {
                self.cancel.as_ref().unwrap().cancel();
            }
        }
        fn audit_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
            self.cancel.clone()
        }
        fn report_step_status(&mut self, _: &SetupStep, _: StepStatus) {}
        fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
            Box::new(Null)
        }
    }
    impl InitFrontend for Accept {
        fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
            unreachable!("never offered for project setup")
        }
        fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
            Ok(true)
        }
        fn ask_work_items_setup(&mut self) -> Result<Option<WorkItemsConfig>, EngineError> {
            Ok(None)
        }
        fn ask_dockerfile_setup(
            &mut self,
            _: &Prompt<DockerfileSetupChoice>,
            _: &Path,
            _: &str,
        ) -> Result<DockerfileSetupDecision, EngineError> {
            Ok(self
                .existing
                .clone()
                .map(DockerfileSetupDecision::UseExisting)
                .unwrap_or(DockerfileSetupDecision::CreateNew))
        }
        fn report_phase(&mut self, _: &InitPhase) {}
        fn report_summary(&mut self, summary: &InitSummary) {
            self.summaries.push(summary.clone());
        }
    }

    impl crate::engine::ready::ReadyFrontend for Accept {
        fn ask_create_dockerfile(&mut self, _: &Path) -> Result<bool, EngineError> {
            Ok(true)
        }
        fn ask_run_audit_on_template(&mut self) -> Result<bool, EngineError> {
            panic!("--refresh is already explicit consent")
        }
        fn report_phase(&mut self, _: &crate::engine::ready::ReadyPhase) {}
        fn report_summary(&mut self, _: &crate::data::ready_summary::ReadySummary) {}
    }
    impl crate::command::commands::agent_trust::AgentTrustFrontend for Accept {}

    struct Ping;
    #[async_trait::async_trait]
    impl crate::engine::ready::ReadyHostPing for Ping {
        async fn ping(
            &self,
            _: &crate::engine::agent::ResolvedAgent,
        ) -> crate::engine::ready::LocalAgentPingResult {
            crate::engine::ready::LocalAgentPingResult::Ok {
                greeting: "Hello".into(),
                response: "Hi".into(),
            }
        }
    }

    struct World {
        _s: TestSandbox,
        record: ProjectRecord,
        session: Session,
        engines: Engines,
        runtime: Arc<Runtime>,
    }

    fn world(name: &'static str, exit: i32, succeed_builds: usize) -> World {
        world_with_source(name, exit, succeed_builds, None)
    }

    fn world_with_source(
        name: &'static str,
        exit: i32,
        succeed_builds: usize,
        source: Option<(crate::data::config::image_source::ImageSourceSpec, bool)>,
    ) -> World {
        world_for_setup(name, exit, succeed_builds, source, SetupSource::Project)
    }

    fn world_for_setup(
        name: &'static str,
        exit: i32,
        succeed_builds: usize,
        source: Option<(crate::data::config::image_source::ImageSourceSpec, bool)>,
        setup_source: SetupSource,
    ) -> World {
        let s = crate::data::project::testing::sandbox(TestCase::component(name));
        ConfigTree::new()
            .global(serde_json::json!({"agents": {"auth": {"refresh": {"enabled": false}}}}))
            .write(&s, None);
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let api = RepoBuilder::new(&s, "api")
            .file("Cargo.toml", "[package]\n")
            .init();
        let web = RepoBuilder::new(&s, "web")
            .file("package.json", "{}\n")
            .init();
        let store = ProjectStore::from_env(&env).unwrap();
        let git = crate::engine::git::GitEngine::with_env(env.clone());
        let record = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner)
            .create(&ProjectDraft {
                name: "Payments".into(),
                repos: [api.path(), web.path()]
                    .iter()
                    .map(|p| RepoDraft {
                        slug: None,
                        source: RepoDraftSource::Local {
                            path: p.to_path_buf(),
                        },
                        mount_scope: None,
                    })
                    .collect(),
                primary: 0,
                setup_source,
                default_agent: None,
            })
            .unwrap()
            .record;
        if let Some((source, enabled)) = &source {
            let path = record.dir.join("config.json");
            let mut config: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            config["runtime"] = serde_json::json!({"builtin": {
                "imageSource": source, "builder": {"enabled": enabled}
            }});
            std::fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        }
        let binder = ProjectSessionBinder::new(&store, &git).with_env(&env);
        let owner = BindingAuthorizer::LocalOwner;
        let (membership, pin) = binder
            .membership_for_tab(record.metadata.id, None, None, &owner)
            .unwrap();
        let primary = pin.primary_binding().host_root.clone();
        let mut session = Session::open_or_workdir_fallback(
            primary.clone(),
            &StaticGitRootResolver::new(&primary),
            SessionOpenOptions {
                env: Some(env.clone()),
                project: Some(membership),
                ..Default::default()
            },
        )
        .unwrap();
        binder.pin_for_invocation(&mut session, &owner).unwrap();
        let base = crate::data::image_tags::setup_project_image_tag(&session.setup_root());
        std::fs::create_dir_all(session.setup_root().path().join(".awman")).unwrap();
        for agent in ["claude", "codex"] {
            std::fs::write(
                session
                    .setup_root()
                    .path()
                    .join(format!(".awman/Dockerfile.{agent}")),
                format!("FROM {base}\nRUN echo {agent}\n"),
            )
            .unwrap();
        }
        let runtime = Arc::new(Runtime {
            caps: Capabilities {
                arbitrary_host_mounts: true,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: if source.is_some() {
                    ImageAcquisition::Import
                } else {
                    ImageAcquisition::Build
                },
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            exit,
            succeed_builds,
            builds: Default::default(),
            launches: Default::default(),
            argv: Default::default(),
            credential_files: Default::default(),
            terminal: Default::default(),
            cancel_wait: Default::default(),
            cancel_on_start: Default::default(),
            cleanup: Default::default(),
            failure: Default::default(),
            audit_edit: Mutex::new(
                source
                    .as_ref()
                    .map(|_| session.setup_root().path().join("Dockerfile.dev")),
            ),
            source_store: source
                .map(|_| Arc::new(crate::engine::image_prep::contracts::Store::default())),
        });
        let dyn_runtime: Arc<dyn AgentRuntimeEngine> = runtime.clone();
        let auth = crate::data::fs::AuthPathResolver::at_home(s.home());
        let overlay = Arc::new(crate::engine::overlay::OverlayEngine::with_auth_resolver(
            auth.clone(),
        ));
        let placeholder = Session::open_at_directory_root(s.work(), Default::default()).unwrap();
        let engines = Engines {
            runtime: dyn_runtime.clone(),
            container_runtime: None,
            sandbox_runtime: None,
            git_engine: Arc::new(git),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(crate::engine::auth::AuthEngine::with_paths(
                auth,
                crate::data::fs::ApiPaths::from_env(&env).unwrap(),
            )),
            agent_engine: Arc::new(crate::engine::agent::AgentEngine::new(overlay, dyn_runtime)),
            workflow_state_store: Arc::new(crate::data::WorkflowStateStore::new(&placeholder)),
            credential_monitor: None,
            global_config: Arc::new(
                serde_json::from_value(serde_json::json!({
                    "agents": {"auth": {"refresh": {"enabled": false}}}
                }))
                .unwrap(),
            ),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        };
        World {
            _s: s,
            record,
            session,
            engines,
            runtime,
        }
    }

    async fn run(w: &World) -> ProjectSetupOutcome {
        run_flags(
            w,
            ProjectSetupFlags {
                audit: None,
                build: false,
                agent: Some("claude".into()),
            },
        )
        .await
    }

    async fn run_flags(w: &World, flags: ProjectSetupFlags) -> ProjectSetupOutcome {
        let mut command = ProjectSetupCommand::new(flags, w.engines.clone(), w.session.clone());
        if let Some(store) = &w.runtime.source_store {
            command = command.with_local_builder(store.clone());
        }
        let mut frontend = Accept::default();
        let outcome = command.run_with_frontend(&mut frontend).await.unwrap();
        assert_eq!(frontend.summaries.len(), 1);
        if !w.runtime.launches.lock().unwrap().is_empty() {
            assert_eq!(frontend.interactive, [true]);
            assert_eq!(frontend.exits, [w.runtime.exit]);
        }
        outcome
    }

    fn references(w: &World) -> Vec<String> {
        w.runtime
            .builds
            .lock()
            .unwrap()
            .iter()
            .map(|b| {
                assert_eq!(b.context, w.record.dir, "project folder is the context");
                b.reference.clone()
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_share_the_project_agent_terminal_tui() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_share_the_project_agent_terminal_tui",
            crate::command::dispatch::catalogue::FrontendKind::Tui,
            &[(0, false, None), (1, false, None)],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_tui() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_tui",
            crate::command::dispatch::catalogue::FrontendKind::Tui,
            &[
                (130, true, None),
                (1, false, Some(SessionFailure::Launch)),
                (1, false, Some(SessionFailure::Wait)),
            ],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_tui() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_tui",
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_TUI,
            &[(0, false, None), (1, false, None)],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_tui(
    ) {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_tui",
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_TUI,
            &[
                (130, true, None),
                (1, false, Some(SessionFailure::Launch)),
                (1, false, Some(SessionFailure::Wait)),
            ],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_share_the_project_agent_terminal_cli() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_share_the_project_agent_terminal_cli",
            crate::command::dispatch::catalogue::FrontendKind::Cli,
            &[(0, false, None), (1, false, None)],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_cli() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_cli",
            crate::command::dispatch::catalogue::FrontendKind::Cli,
            &[
                (130, true, None),
                (1, false, Some(SessionFailure::Launch)),
                (1, false, Some(SessionFailure::Wait)),
            ],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_cli() {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_cli",
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_CLI,
            &[(0, false, None), (1, false, None)],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_cli(
    ) {
        assert_session_terminal(
            "command::project::setup::orchestration_tests::refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_cli",
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_CLI,
            &[
                (130, true, None),
                (1, false, Some(SessionFailure::Launch)),
                (1, false, Some(SessionFailure::Wait)),
            ],
        )
        .await;
    }

    /// One frontend kind per test, so each stays well inside the per-test
    /// deadline: the transport matrix is the set of these tests.
    async fn assert_session_terminal(
        name: &'static str,
        kind: crate::command::dispatch::catalogue::FrontendKind,
        scenarios: &[(i32, bool, Option<SessionFailure>)],
    ) {
        use crate::command::dispatch::{catalogue::FrontendKind, Dispatch};
        use crate::command::instance::{
            feeds::{ContainerSlotEvent, TabCommandFeeds},
            frontend::{DialogChannels, InstanceCommandFrontend},
        };
        {
            for &(exit, cancel_on_start, failure) in scenarios {
                // The transport matrix covers exits and cancellation. Exercise
                // the shared runner's error boundaries once through a real tab.
                if failure.is_some() && kind != FrontendKind::Tui {
                    continue;
                }
                for (command, path) in [
                    ("ready --refresh --agent codex", &["ready"][..]),
                    (
                        "exec prompt --agent codex 'inspect both repos'",
                        &["exec", "prompt"][..],
                    ),
                ] {
                    let w = world(name, exit, usize::MAX);
                    *w.runtime.failure.lock().unwrap() = failure;
                    let feeds = TabCommandFeeds::new();
                    let cancel = feeds.command_cancel.clone();
                    let wait = Arc::new(CancelWait::default());
                    if cancel_on_start {
                        *w.runtime.cancel_wait.lock().unwrap() = Some(wait.clone());
                        *w.runtime.cancel_on_start.lock().unwrap() = Some(cancel.clone());
                    }
                    let events = feeds.container.events.clone();
                    let log = feeds.status_log.clone();
                    let (requests, _requests_rx) = std::sync::mpsc::channel();
                    let (_responses, responses_rx) = std::sync::mpsc::channel();
                    let (stdout, mut output) = tokio::sync::mpsc::unbounded_channel();
                    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
                    let (resize_tx, resize_rx) = tokio::sync::mpsc::unbounded_channel();
                    stdin_tx.send(b"inspect both repos\r".to_vec()).unwrap();
                    resize_tx.send((120, 40)).unwrap();
                    let frontend = InstanceCommandFrontend::new(
                        crate::command::dispatch::parsed_input::parse(
                            command,
                            crate::command::dispatch::catalogue::CommandCatalogue::get(),
                        )
                        .unwrap(),
                        DialogChannels::new(requests, responses_rx),
                        AgentIo {
                            stdout: stdout.clone(),
                            stderr: stdout,
                            stdin_tx,
                            stdin_rx,
                            resize: Some(resize_rx),
                            initial_size: Some((103, 37)),
                        },
                        feeds,
                    )
                    .with_kind(kind)
                    .with_input_available(true);
                    let outcome = Dispatch::new(
                        frontend,
                        Arc::new(tokio::sync::RwLock::new(w.session.clone())),
                        w.engines.clone(),
                    )
                    .with_cancellation(cancel)
                    .run_command(path)
                    .await;
                    if path == ["ready"] {
                        assert_codex_refresh_argv(&w);
                    }
                    let expected = if cancel_on_start && path == ["ready"] {
                        1
                    } else {
                        exit
                    };
                    if failure.is_some() && path == ["exec", "prompt"] {
                        assert!(outcome
                            .unwrap_err()
                            .to_string()
                            .contains("injected session"));
                    } else {
                        assert_eq!(
                            outcome.unwrap().exit_code(),
                            expected,
                            "{kind:?}: {command}"
                        );
                    }
                    if cancel_on_start {
                        assert!(wait.reaped.load(std::sync::atomic::Ordering::SeqCst));
                        assert_eq!(*w.runtime.cleanup.lock().unwrap(), ["stop", "remove"]);
                    }
                    let observed = w.runtime.terminal.lock().unwrap();
                    assert_eq!(observed.len(), 1, "exactly one launch: {command}");
                    assert!(observed[0].interactive);
                    assert_eq!(observed[0].size, Some((103, 37)), "{kind:?}");
                    assert_eq!(
                        observed[0].input.as_deref(),
                        Some(b"inspect both repos\r".as_slice())
                    );
                    assert_eq!(observed[0].resize, Some((120, 40)));
                    assert_eq!(output.try_recv().unwrap(), b"refresh agent ready\r\n");
                    assert_eq!(output.try_recv().unwrap(), b"refresh diagnostic\r\n");
                    let events = events.lock().unwrap();
                    assert!(events.iter().any(|event| matches!(
                        event,
                        ContainerSlotEvent::LaunchDescribed { .. }
                            | ContainerSlotEvent::SequentialLaunched { .. }
                    )));
                    if failure != Some(SessionFailure::Launch) {
                        assert!(events.iter().any(|event| matches!(event, ContainerSlotEvent::SequentialRunning { container_name, .. } if container_name == "audit")));
                    }
                    assert!(events.iter().any(|event| matches!(event, ContainerSlotEvent::SequentialExited { exit_code, .. } if *exit_code == exit)));
                    assert_eq!(
                        w.runtime.builds.lock().unwrap().len(),
                        if path == ["exec", "prompt"] {
                            2
                        } else if exit == 0 {
                            5
                        } else {
                            2
                        },
                        "rebuild only after success"
                    );
                    if exit != 0 && path == ["ready"] {
                        assert!(log.lock().unwrap().iter().any(|line| line.text.contains(
                            if cancel_on_start {
                                "refresh cancelled"
                            } else if failure.is_some() {
                                "injected session"
                            } else {
                                "audit exited with code 1"
                            }
                        )));
                    }
                }
            }
        }
    }

    fn assert_codex_refresh_argv(w: &World) {
        let launches = w.runtime.argv.lock().unwrap();
        assert_eq!(launches.len(), 1);
        let argv = &launches[0];
        for pair in [
            ["--sandbox", "workspace-write"],
            ["--add-dir", "/workspace/repos/web"],
            ["--add-dir", "/awman/project"],
        ] {
            assert!(argv.windows(2).any(|args| args == pair), "{argv:?}");
        }
        assert!(!argv
            .iter()
            .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox"));
    }

    /// Frontend-owned journeys reuse this private project/runtime fixture.
    pub(crate) async fn assert_headless_refresh<F: crate::command::dispatch::DispatchFrontend>(
        frontend: F,
        path: &[&str],
    ) {
        let w = world("frontend::ready_journey_contracts::cli_refresh_and_project_setup_headless_launch_headless_agents", 0, usize::MAX);
        let outcome = crate::command::dispatch::Dispatch::new(
            frontend,
            Arc::new(tokio::sync::RwLock::new(w.session.clone())),
            w.engines.clone(),
        )
        .run_command(path)
        .await
        .unwrap();
        assert_eq!(outcome.exit_code(), 0);
        assert_codex_refresh_argv(&w);
        let observed = w.runtime.terminal.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert!(
            !observed[0].interactive,
            "{path:?}: headless argv and piped I/O must agree"
        );
        assert_eq!(observed[0].size, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn choosing_an_existing_recipe_updates_the_plan_before_leasing_and_building() {
        let w = world("command::project::setup::orchestration_tests::choosing_an_existing_recipe_updates_the_plan_before_leasing_and_building", 0, usize::MAX);
        std::fs::remove_file(w.record.dir.join("Dockerfile.dev")).unwrap();
        std::fs::write(w.record.dir.join("custom.dev"), "FROM scratch\n").unwrap();
        let mut frontend = Accept {
            existing: Some("custom.dev".into()),
            ..Default::default()
        };
        let outcome = ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: Some(true),
                agent: Some("claude".into()),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
        assert_eq!(outcome.audit, AuditOutcome::Completed);
        let prompt = w.runtime.launches.lock().unwrap()[0].clone().unwrap();
        assert!(prompt.contains("/awman/project/custom.dev"), "{prompt}");
        assert!(!w.record.dir.join("Dockerfile.dev").exists());
        let record = ProjectStore::from_env(w.session.env())
            .unwrap()
            .find(w.record.metadata.id)
            .unwrap();
        assert_eq!(
            record.settings.runtime.unwrap().dockerfile.as_deref(),
            Some("custom.dev")
        );
        assert!(w
            .runtime
            .builds
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.reference
                == crate::data::image_tags::setup_project_image_tag(&w.session.setup_root()))
            .all(|r| r.dockerfile == w.record.dir.join("custom.dev")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn init_refresh_honors_inherited_recipe_for_default_and_primary_project_tabs() {
        use crate::command::commands::{
            init::{InitCommand, InitCommandFlags},
            Command,
        };
        for named in [false, true] {
            let mut w = world_for_setup("command::project::setup::orchestration_tests::init_refresh_honors_inherited_recipe_for_default_and_primary_project_tabs", 0, usize::MAX, None, SetupSource::PrimaryRepo);
            ConfigTree::new().global(serde_json::json!({"runtime":{"dockerfile":"inherited.dev"},"agents":{"auth":{"refresh":{"enabled":false}}}})).write(&w._s, None);
            if named {
                let record = ProjectStore::from_env(w.session.env())
                    .unwrap()
                    .find(w.record.metadata.id)
                    .unwrap();
                w.session
                    .pin_project(w.session.project().unwrap().clone(), &record)
                    .unwrap();
                let scope = project_refresh_scope(
                    &w.session,
                    &w.engines,
                    &AgentName::new("claude").unwrap(),
                )
                .unwrap();
                for repo in scope.plan.repos() {
                    assert_eq!(
                        repo.access.is_read_only(),
                        repo.binding != scope.plan.pin().primary
                    );
                }
            } else {
                w.session = Session::open_at_directory_root(
                    w.session.git_root().to_path_buf(),
                    SessionOpenOptions {
                        env: Some(w.session.env().clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let outcome = InitCommand::new(
                InitCommandFlags {
                    agent: "claude".into(),
                    aspec: false,
                },
                w.engines.clone(),
                w.session.clone(),
            )
            .run_with_frontend(Box::new(Accept::default()))
            .await
            .unwrap();
            assert_eq!(outcome.summary.audit, StepStatus::Done);
            assert!(w.session.git_root().join("inherited.dev").is_file());
            assert!(!w.session.git_root().join("Dockerfile.dev").exists());
            let prompt = w.runtime.launches.lock().unwrap()[0].clone().unwrap();
            let expected = if named {
                "/workspace/repos/api/inherited.dev"
            } else {
                "/workspace/inherited.dev"
            };
            assert!(prompt.contains(expected), "{prompt}");
            if named {
                assert!(prompt.contains("/workspace/repos/web"));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ready_refresh_runs_and_reports_failures_in_default_and_primary_project_tabs() {
        use crate::command::commands::{
            ready::{ReadyCommand, ReadyCommandFlags},
            Command,
        };
        use crate::command::dispatch::CommandOutcome;
        for named in [false, true] {
            for (exit, succeed_builds) in [(0, usize::MAX), (7, usize::MAX), (0, 0), (0, 1)] {
                let mut w = world_for_setup("command::project::setup::orchestration_tests::ready_refresh_runs_and_reports_failures_in_default_and_primary_project_tabs", exit, succeed_builds, None, SetupSource::PrimaryRepo);
                if !named {
                    w.session = Session::open_at_directory_root(
                        w.session.git_root().to_path_buf(),
                        SessionOpenOptions {
                            env: Some(w.session.env().clone()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                }
                let recipe = w.session.git_root().join("Dockerfile.dev");
                std::fs::write(&recipe, "FROM scratch\n").unwrap();
                *w.runtime.audit_edit.lock().unwrap() = Some(recipe);
                let outcome = ReadyCommand::new(
                    ReadyCommandFlags {
                        refresh: true,
                        agent: Some("claude".into()),
                        ..Default::default()
                    },
                    w.engines.clone(),
                    w.session.clone(),
                )
                .with_host_ping(Arc::new(Ping))
                .run_with_frontend(Box::new(Accept::default()))
                .await
                .unwrap();
                let success = exit == 0 && succeed_builds == usize::MAX;
                assert_eq!(outcome.ready, success, "{outcome:?}");
                assert_eq!(w.runtime.launches.lock().unwrap().len(), 1);
                if success {
                    assert_eq!(outcome.image_rebuild, StepStatus::Done);
                    assert_eq!(
                        w.runtime.builds.lock().unwrap().len(),
                        3,
                        "base and both agents after the audit"
                    );
                } else if exit == 0 {
                    assert_eq!(outcome.audit, StepStatus::Done);
                    assert!(matches!(outcome.image_rebuild, StepStatus::Failed(_)));
                    if succeed_builds == 0 {
                        assert_eq!(w.runtime.builds.lock().unwrap().len(), 1);
                    }
                } else {
                    assert!(matches!(outcome.audit, StepStatus::Failed(_)));
                    assert_eq!(outcome.image_rebuild, StepStatus::Skipped);
                    assert!(w.runtime.builds.lock().unwrap().is_empty());
                }
                assert_eq!(
                    CommandOutcome::Ready(outcome).exit_code(),
                    i32::from(!success)
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_refresh_does_not_launch_or_report_success() {
        let w = world("command::project::setup::orchestration_tests::cancelled_refresh_does_not_launch_or_report_success", 0, usize::MAX);
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let mut frontend = Accept {
            cancel: Some(cancel),
            ..Default::default()
        };
        let outcome = ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: Some(true),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
        assert!(matches!(outcome.audit, AuditOutcome::LaunchFailed(_)));
        assert!(matches!(frontend.summaries[0].audit, StepStatus::Failed(_)));
        assert!(w.runtime.launches.lock().unwrap().is_empty());
        assert!(w.store_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_running_refresh_stops_the_agent_and_never_rebuilds() {
        let w = world("command::project::setup::orchestration_tests::cancelling_a_running_refresh_stops_the_agent_and_never_rebuilds", 0, usize::MAX);
        let wait = Arc::new(CancelWait::default());
        *w.runtime.cancel_wait.lock().unwrap() = Some(wait.clone());
        let mut frontend = Accept {
            cancel: Some(tokio_util::sync::CancellationToken::new()),
            cancel_on_start: true,
            ..Default::default()
        };
        let outcome = ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: Some(true),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
        assert!(
            matches!(outcome.audit, AuditOutcome::AuditFailed(ref reason) if reason == "refresh cancelled")
        );
        assert_eq!(
            frontend.exits,
            [crate::data::command_status::CANCELLED_EXIT_CODE]
        );
        assert_eq!(w.runtime.builds.lock().unwrap().len(), 2);
        assert_eq!(w.runtime.terminal.lock().unwrap().len(), 1);
        assert!(
            *wait.cancelled.lock().unwrap(),
            "backend received cancellation"
        );
        assert!(wait.reaped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(*w.runtime.cleanup.lock().unwrap(), ["stop", "remove"]);
        assert!(w.store_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn import_only_sources_never_claim_to_have_rebuilt_audited_images() {
        use crate::data::config::image_source::ImageSourceSpec;
        for source in [
            (ImageSourceSpec::AppleStore { reference: None }, false),
            (
                ImageSourceSpec::Registry {
                    registry: None,
                    reference: None,
                },
                true,
            ),
        ] {
            let w = world_with_source("command::project::setup::orchestration_tests::import_only_sources_never_claim_to_have_rebuilt_audited_images", 0, usize::MAX, Some(source));
            let outcome = run(&w).await;
            assert_eq!(outcome.summary.audit, StepStatus::Done);
            assert!(
                matches!(outcome.audit, AuditOutcome::RebuildFailed(_)),
                "{outcome:?}"
            );
            let store = w.runtime.source_store.as_ref().unwrap();
            assert!(store.built.lock().unwrap().is_empty());
            assert_eq!(store.imports.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kit_runtime_refuses_dockerfile_refresh_before_preparation_or_launch() {
        use crate::command::commands::{
            init::{InitCommand, InitCommandFlags},
            ready::{ReadyCommand, ReadyCommandFlags},
            Command,
        };
        let mut w = world("command::project::setup::orchestration_tests::kit_runtime_refuses_dockerfile_refresh_before_preparation_or_launch", 0, usize::MAX);
        let runtime = Arc::new(Runtime {
            caps: Capabilities {
                arbitrary_host_mounts: false,
                kit_declarative: true,
                has_image_store: false,
                image_acquisition: ImageAcquisition::Kit,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            exit: 0,
            succeed_builds: 0,
            builds: Default::default(),
            launches: Default::default(),
            argv: Default::default(),
            credential_files: Default::default(),
            source_store: None,
            audit_edit: Default::default(),
            terminal: Default::default(),
            cancel_wait: Default::default(),
            cancel_on_start: Default::default(),
            cleanup: Default::default(),
            failure: Default::default(),
        });
        w.engines.runtime = runtime.clone();
        w.engines.agent_engine = Arc::new(crate::engine::agent::AgentEngine::new(
            w.engines.overlay_engine.clone(),
            runtime.clone(),
        ));
        let error = ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: Some(true),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(&mut Accept::default())
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            CommandError::ProjectRuntimeUnsupported { .. }
        ));
        w.session = Session::open_at_directory_root(
            w.session.git_root().to_path_buf(),
            SessionOpenOptions {
                env: Some(w.session.env().clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let error = ReadyCommand::new(
            ReadyCommandFlags {
                refresh: true,
                agent: Some("claude".into()),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .with_host_ping(Arc::new(Ping))
        .run_with_frontend(Box::new(Accept::default()))
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Dockerfile refresh"), "{error}");
        let error = InitCommand::new(
            InitCommandFlags {
                agent: "claude".into(),
                aspec: false,
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(Box::new(Accept::default()))
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("Dockerfile initialization"),
            "{error}"
        );
        assert!(runtime.builds.lock().unwrap().is_empty());
        assert!(runtime.launches.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_receives_sanitized_credentials_and_headless_audits_use_pipes() {
        let mut w = world("command::project::setup::orchestration_tests::refresh_receives_sanitized_credentials_and_headless_audits_use_pipes", 0, usize::MAX);
        ConfigTree::new()
            .global(serde_json::json!({"agents":{"auth":{"refresh":{"enabled":true}}}}))
            .write(&w._s, None);
        let record = ProjectStore::from_env(w.session.env())
            .unwrap()
            .find(w.record.metadata.id)
            .unwrap();
        w.session
            .pin_project(w.session.project().unwrap().clone(), &record)
            .unwrap();
        let overlay = Arc::new(crate::engine::overlay::OverlayEngine::with_auth_resolver(
            crate::data::fs::AuthPathResolver::at_home(w._s.home())
        ).with_credential_provider(Arc::new(|_| Some(crate::engine::auth::credential::CredentialFile {
            relative_path: ".credentials.json".into(), contents: br#"{"claudeAiOauth":{"accessToken":"test-access","expiresAt":1900000000000}}"#.to_vec(), mode: 0o600,
        }))));
        w.engines.agent_engine = Arc::new(crate::engine::agent::AgentEngine::new(
            overlay.clone(),
            w.runtime.clone(),
        ));
        w.engines.overlay_engine = overlay;
        let mut frontend = Accept::default();
        let outcome = ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: Some(true),
                agent: Some("claude".into()),
                ..Default::default()
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .with_headless(HeadlessDefaults::api())
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
        assert_eq!(outcome.audit, AuditOutcome::Completed);
        assert_eq!(frontend.interactive, [false]);
        assert_eq!(frontend.exits, [0]);
        let files = w.runtime.credential_files.lock().unwrap();
        assert_eq!(
            files.len(),
            1,
            "refresh must resolve credentials, not preview options"
        );
        // Inspect the bytes received at launch. Execution-owned settings are
        // deliberately gone once the audit has completed.
        let (path, contents) = &files[0];
        assert!(contents.contains("test-access"));
        assert!(!contents.contains("refreshToken"));
        assert!(!path.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completed_audit_rebuilds_the_project_base_then_every_agent_image() {
        let w = world(
            "command::project::setup::orchestration_tests::completed_audit_rebuilds_the_project_base_then_every_agent_image",
            0,
            usize::MAX,
        );
        let outcome = run(&w).await;
        assert_eq!(
            outcome.audit,
            AuditOutcome::Completed,
            "{:?}",
            outcome.summary
        );
        let root = w.session.setup_root();
        let base = crate::data::image_tags::setup_project_image_tag(&root);
        let agent = |a| crate::data::image_tags::setup_agent_image_tag(&root, a);
        assert_eq!(
            references(&w),
            [
                base.clone(),
                agent("claude"),
                base,
                agent("claude"),
                agent("codex")
            ],
            "bootstrap base+agent, then the post-audit base and every agent"
        );
        let launches = w.runtime.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        let prompt = launches[0].as_deref().unwrap();
        assert!(prompt.contains("/workspace/repos/api") && prompt.contains("/workspace/repos/web"));
        assert!(prompt.contains("/awman/project/Dockerfile.dev"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_agent_is_an_audit_failure_and_nothing_is_rebuilt() {
        let w = world(
            "command::project::setup::orchestration_tests::a_failing_agent_is_an_audit_failure_and_nothing_is_rebuilt",
            3,
            usize::MAX,
        );
        let outcome = run(&w).await;
        assert_eq!(
            outcome.audit,
            AuditOutcome::AuditFailed("audit exited with code 3".into())
        );
        assert_eq!(references(&w).len(), 2, "only the bootstrap images");
        assert!(matches!(outcome.summary.image_rebuild, StepStatus::Skipped));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_post_audit_rebuild_is_reported_apart_from_the_audit() {
        let w = world(
            "command::project::setup::orchestration_tests::a_failed_post_audit_rebuild_is_reported_apart_from_the_audit",
            0,
            2,
        );
        let outcome = run(&w).await;
        let AuditOutcome::RebuildFailed(reason) = &outcome.audit else {
            panic!("{:?}", outcome.audit)
        };
        assert!(reason.contains("toolchain unavailable"), "{reason}");
        assert_eq!(outcome.summary.audit, StepStatus::Done);
        assert!(w.store_ok());
    }

    impl World {
        fn store_ok(&self) -> bool {
            ProjectStore::from_env(self.session.env())
                .unwrap()
                .find(self.record.metadata.id)
                .is_ok()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_refresh_builds_in_the_selected_store_and_imports_before_the_audit() {
        use crate::data::config::image_source::ImageSourceSpec;
        let sources = [
            ImageSourceSpec::AppleStore { reference: None },
            #[cfg(unix)]
            ImageSourceSpec::DockerStore {
                host: Some("unix:///tmp/project-refresh-test.sock".into()),
                tls: None,
                reference: None,
            },
        ];
        for source in sources {
            let w = world_with_source(
                "command::project::setup::orchestration_tests::project_refresh_builds_in_the_selected_store_and_imports_before_the_audit",
                0, usize::MAX, Some((source.clone(), true)),
            );
            std::fs::write(
                w.record.dir.join(".awman/Dockerfile.unknown"),
                "FROM scratch\n",
            )
            .unwrap();
            let outcome = run(&w).await;
            assert_eq!(
                outcome.audit,
                AuditOutcome::Completed,
                "{:?}",
                outcome.summary
            );
            let store = w.runtime.source_store.as_ref().unwrap();
            let setup = w.session.setup_root();
            let base = crate::data::image_tags::setup_project_image_tag(&setup);
            let claude = crate::data::image_tags::setup_agent_image_tag(&setup, "claude");
            let codex = crate::data::image_tags::setup_agent_image_tag(&setup, "codex");
            assert_eq!(
                *store.built.lock().unwrap(),
                [
                    base.clone(),
                    claude.clone(),
                    base,
                    claude.clone(),
                    codex.clone()
                ]
            );
            assert_eq!(
                *store.imports.lock().unwrap(),
                [claude.clone(), claude, codex]
            );
            for request in store.import_requests.lock().unwrap().iter() {
                assert_eq!(request.source.kind(), source.kind());
                assert!(request.expected_built_identity.is_some());
                assert!(request.refresh);
            }
            for request in store.source_build_requests.lock().unwrap().iter() {
                assert_eq!(request.context, w.record.dir);
                let expected = match &source {
                    ImageSourceSpec::AppleStore { .. } => {
                        crate::engine::container::BuildTarget::Apple
                    }
                    ImageSourceSpec::DockerStore { host, .. } => {
                        crate::engine::container::BuildTarget::Docker {
                            endpoint: host.clone().unwrap(),
                        }
                    }
                    _ => unreachable!(),
                };
                assert_eq!(request.target, expected);
            }
            assert!(store.source_build_recipes.lock().unwrap()[2]
                .1
                .contains("RUN echo refreshed"));
            let launches = w.runtime.launches.lock().unwrap();
            assert_eq!(launches.len(), 1);
            let prompt = launches[0].as_deref().unwrap();
            assert!(
                prompt.contains("/workspace/repos/api") && prompt.contains("/workspace/repos/web")
            );
            assert!(prompt.contains("/awman/project/Dockerfile.dev"));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_bootstrap_import_does_not_launch_the_audit_with_an_old_image() {
        let w = world_with_source(
            "command::project::setup::orchestration_tests::failed_bootstrap_import_does_not_launch_the_audit_with_an_old_image",
            0, usize::MAX,
            Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, true)),
        );
        let store = w.runtime.source_store.as_ref().unwrap();
        let tag = crate::data::image_tags::setup_agent_image_tag(&w.session.setup_root(), "claude");
        store.installed.lock().unwrap().insert(
            tag.clone(),
            crate::engine::image_prep::contracts::identity(&tag),
        );
        store
            .apple_missing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let outcome = run(&w).await;
        assert!(
            matches!(outcome.audit, AuditOutcome::LaunchFailed(_)),
            "{:?}",
            outcome.audit
        );
        assert_eq!(outcome.summary.image_build, StepStatus::Done);
        assert!(matches!(
            outcome.summary.agent_image_build,
            StepStatus::Failed(_)
        ));
        assert!(w.runtime.launches.lock().unwrap().is_empty());
        assert_eq!(store.built.lock().unwrap().len(), 2);
        assert!(w.store_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_source_rebuild_is_reported_after_a_successful_audit() {
        let w = world_with_source(
            "command::project::setup::orchestration_tests::failed_source_rebuild_is_reported_after_a_successful_audit",
            0, 2,
            Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, true)),
        );
        let outcome = run(&w).await;
        assert!(
            matches!(outcome.audit, AuditOutcome::RebuildFailed(_)),
            "{:?}",
            outcome.audit
        );
        assert_eq!(outcome.summary.audit, StepStatus::Done);
        assert!(matches!(
            outcome.summary.image_rebuild,
            StepStatus::Failed(_)
        ));
        assert_eq!(
            w.runtime
                .source_store
                .as_ref()
                .unwrap()
                .imports
                .lock()
                .unwrap()
                .len(),
            1
        );
        assert!(w.store_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_build_without_audit_honors_the_builder_setting() {
        for enabled in [true, false] {
            let w = world_with_source(
                "command::project::setup::orchestration_tests::project_build_without_audit_honors_the_builder_setting",
                0, usize::MAX,
                Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, enabled)),
            );
            let outcome = run_flags(
                &w,
                ProjectSetupFlags {
                    audit: Some(false),
                    build: true,
                    agent: Some("claude".into()),
                },
            )
            .await;
            assert_eq!(outcome.audit, AuditOutcome::Declined);
            assert_eq!(
                outcome.summary.agent_image_build,
                StepStatus::Done,
                "{:?}",
                outcome.summary
            );
            assert!(w.runtime.launches.lock().unwrap().is_empty());
            let store = w.runtime.source_store.as_ref().unwrap();
            assert_eq!(store.imports.lock().unwrap().len(), 2);
            assert_eq!(
                store.built.lock().unwrap().len(),
                if enabled { 3 } else { 0 }
            );
        }
    }
}
