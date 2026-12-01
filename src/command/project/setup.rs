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
    Ok(AuditScope::for_plan(std::sync::Arc::new(
        plan.with_read_only_repos(),
    ))?)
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
}

impl ProjectSetupCommand {
    pub fn new(flags: ProjectSetupFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
            headless: None,
        }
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
        // Resolve and preflight the multi-repo plan only when the audit may
        // run. A plan that cannot be admitted is a launch failure of the
        // optional audit, reported without launching anything.
        let scope = match self.flags.audit {
            Some(false) => None,
            _ => Some(project_audit_scope(&self.session, &self.engines, &agent)),
        };
        let (audit, scope_error) = match scope {
            Some(Ok(scope)) => (Some(scope), None),
            Some(Err(e)) => (None, Some(e.to_string())),
            None => (None, None),
        };
        // The audit container has `/awman/project` read-write: hold the use
        // and writable-setup leases for the whole setup run so the project
        // cannot be deleted or edited under it (security review M3/F06).
        let _leases = match &audit {
            Some(scope) => crate::command::commands::chat::project_launch::leases(
                &self.session,
                Some(&scope.plan),
                self.engines.runtime.as_ref(),
            )?,
            None => Vec::new(),
        };
        let mut options = InitEngineOptions::for_repo(
            agent.clone(),
            false,
            self.session.git_root().to_path_buf(),
            crate::command::prompts::dockerfile_setup(),
        );
        options.setup_root = setup_root.clone();
        options.audit = audit;
        let mut engine = InitEngine::new(
            std::sync::Arc::new(self.session.clone()),
            self.engines.git_engine.clone(),
            self.engines.overlay_engine.clone(),
            runtime.clone(),
            self.engines.agent_engine.clone(),
            options,
        );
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
        let audit = AuditOutcome::from_run(accepted, &summary, failure.as_ref());
        // `--build` without an audit still prepares the project images,
        // from the project folder, under the same build rules.
        if self.flags.build && !accepted {
            build_project_images(
                runtime.as_ref(),
                &setup_root,
                &self.session,
                agent.as_str(),
                &mut summary,
                frontend,
            );
        }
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
                "skipped .awman/Dockerfile.{name}: no trusted agent definition named {name:?}"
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
                    text: format!("project refresh agent cannot launch: {reason}"),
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
    fn report_summary(&mut self, summary: &InitSummary) {
        self.inner.report_summary(summary);
    }
}

/// Full refresh-audit orchestration with a fake runtime whose agent exits
/// with a chosen code (an execution can only be constructed in-crate): a
/// successful audit rebuilds the project base, then every agent image, from
/// the project folder; an agent failure and a rebuild failure are reported
/// apart. Two private repositories with different toolchains are bound.
#[cfg(test)]
mod orchestration_tests {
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

    struct Exit(i32);
    impl ExecutionBackend for Exit {
        fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
            Ok(AgentExitInfo {
                exit_code: self.0,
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
    struct Agent(i32);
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
            _: Box<dyn AgentFrontend>,
        ) -> Result<AgentExecution, EngineError> {
            let (tx, _) = tokio::sync::broadcast::channel(4);
            Ok(AgentExecution::new(
                AgentHandle {
                    id: "audit".into(),
                    name: "audit".into(),
                    image_tag: "audit".into(),
                    started_at: chrono::Utc::now(),
                },
                Box::new(Exit(self.0)),
                Arc::new(tx),
                None,
            ))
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
        fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
            Ok(true)
        }
        fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
            Ok(Some("/home/awman".into()))
        }
        fn build_image(
            &self,
            request: &BuildRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<(), EngineError> {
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
            self.launches
                .lock()
                .unwrap()
                .push(options.seeded_prompt.clone());
            Ok(Box::new(Agent(self.exit)))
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
    struct Accept;
    impl UserMessageSink for Accept {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl AgentImageFrontend for Accept {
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
            unreachable!("never offered for project setup")
        }
        fn ask_dockerfile_setup(
            &mut self,
            _: &Prompt<DockerfileSetupChoice>,
            _: &Path,
            _: &str,
        ) -> Result<DockerfileSetupDecision, EngineError> {
            Ok(DockerfileSetupDecision::CreateNew)
        }
        fn report_phase(&mut self, _: &InitPhase) {}
        fn report_summary(&mut self, _: &InitSummary) {}
    }

    struct World {
        _s: TestSandbox,
        record: ProjectRecord,
        session: Session,
        engines: Engines,
        runtime: Arc<Runtime>,
    }

    fn world(name: &'static str, exit: i32, succeed_builds: usize) -> World {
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
                setup_source: SetupSource::Project,
                default_agent: None,
            })
            .unwrap()
            .record;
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
        for agent in ["claude", "codex"] {
            std::fs::write(
                record.dir.join(format!(".awman/Dockerfile.{agent}")),
                format!("FROM {base}\nRUN echo {agent}\n"),
            )
            .unwrap();
        }
        let runtime = Arc::new(Runtime {
            caps: Capabilities {
                arbitrary_host_mounts: true,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            exit,
            succeed_builds,
            builds: Default::default(),
            launches: Default::default(),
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
            global_config: Arc::new(Default::default()),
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
        ProjectSetupCommand::new(
            ProjectSetupFlags {
                audit: None,
                build: false,
                agent: Some("claude".into()),
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(&mut Accept)
        .await
        .unwrap()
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
}
