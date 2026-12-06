//! `engine::init` — `InitEngine`. Multi-phase state machine for `awman init`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::data::config::file::{repo_config_path, ConfigFile, FileKind};
use crate::data::fs::repo_tree::{RepoRelPath, RepoTree};
use crate::data::init_files::{
    create_project_dockerfile, inspect_project_dockerfile, ExistingDockerfile, FileSnapshot,
    InitFile, InitFileKind, InitFileStatus, ProjectDockerfileTarget,
};
use crate::data::project::{ResolvedProjectWorkspace, SetupRoot};
use crate::data::prompt::Prompt;
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::{InitStep, SetupStep};
use crate::data::step_status::StepStatus;
use crate::engine::agent::AgentEngine;
use crate::engine::agent_runtime::AgentRuntimeEngine;
use crate::engine::error::EngineError;
use crate::engine::git::GitEngine;
use crate::engine::init::frontend::DockerfileSetupChoice;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod contracts;
pub mod frontend;
mod images;
pub mod phase;
pub mod summary;

pub use crate::engine::agent::audit::AuditRunFailure;
pub use frontend::InitFrontend;
pub use phase::{InitFailure, InitPhase};
pub use summary::InitSummary;

#[derive(Debug, Clone)]
pub struct InitEngineOptions {
    pub agent: AgentName,
    pub run_aspec_setup: bool,
    pub git_root: PathBuf,
    /// The Dockerfile-setup question, built by Layer 2
    /// (`command::prompts::dockerfile_setup`).
    ///
    /// An engine cannot name a Layer 2 type, so prompt copy reaches Layer 1
    /// the way `src/data/prompt.rs` prescribes: as a plain Layer 0
    /// `Prompt<D>` handed down through the options struct. It carries the
    /// answer a dismissal means, which both frontends used to choose for
    /// themselves (WI 0114 F-19).
    pub dockerfile_setup_prompt: Prompt<DockerfileSetupChoice>,
    /// Where every setup file is written and every image is built from and
    /// named after: the checkout (`SetupRoot::Repo`, ordinary `init`) or a
    /// project-owned folder (`SetupRoot::Project`, `project setup`).
    /// `git_root` above stays the checkout used for aspec and the
    /// uncommitted-files check; aspec and work-items setup are skipped for
    /// project-owned roots, and nothing is written to any bound repository.
    pub setup_root: SetupRoot,
    /// Parameterizes the audit for a project: every bound repository mounted
    /// and the project folder writable at `/awman/project`. `None` runs the
    /// ordinary single-repository init audit.
    pub audit: Option<AuditScope>,
    pub audit_non_interactive: bool,
    /// Builds and imports builtin images; `None` uses the host builder.
    pub local_builder: Option<Arc<dyn crate::engine::image_prep::builder::LocalImageBuilder>>,
    /// Launches the audit agent with the command layer's shared steps.
    pub audit_launcher: Arc<dyn crate::engine::agent::audit::AuditLauncher>,
    /// Cancels the audit agent (the invocation's cancel: Ctrl-C, a closed
    /// tab or an API cancel request).
    pub cancel: CancellationToken,
}

impl InitEngineOptions {
    /// Ordinary repository `init`: the checkout is also the setup root.
    pub fn for_repo(
        agent: AgentName,
        run_aspec_setup: bool,
        git_root: PathBuf,
        dockerfile_setup_prompt: Prompt<DockerfileSetupChoice>,
        audit_launcher: Arc<dyn crate::engine::agent::audit::AuditLauncher>,
    ) -> Self {
        Self {
            agent,
            run_aspec_setup,
            setup_root: SetupRoot::Repo {
                root: git_root.clone(),
            },
            git_root,
            dockerfile_setup_prompt,
            audit: None,
            audit_non_interactive: false,
            local_builder: None,
            audit_launcher,
            cancel: CancellationToken::new(),
        }
    }
}

/// The answer to init's audit question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditDecision {
    Accepted,
    Declined,
}

/// The project refresh audit's inputs: the resolved multi-repository launch
/// plan (all bound repositories mounted, the project folder read-write at
/// `/awman/project`) and the project Dockerfile's guest path, which the
/// audit prompt names as its only output.
#[derive(Debug, Clone)]
pub struct AuditScope {
    pub plan: Arc<ResolvedProjectWorkspace>,
    pub dockerfile_guest_path: PathBuf,
}

impl AuditScope {
    pub fn for_primary_plan(
        plan: Arc<ResolvedProjectWorkspace>,
        dockerfile: &std::path::Path,
    ) -> Result<Self, EngineError> {
        let primary = plan
            .repos()
            .iter()
            .find(|repo| repo.binding == plan.pin().primary)
            .ok_or(EngineError::ProjectPlanMissing)?;
        let relative = dockerfile.strip_prefix(&primary.host_path).map_err(|_| {
            EngineError::Config("the audit Dockerfile must be inside the primary repository".into())
        })?;
        if primary.access.is_read_only()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(EngineError::Config(
                "the audit needs a writable Dockerfile inside the primary repository".into(),
            ));
        }
        Ok(Self {
            dockerfile_guest_path: primary.guest_path.join(relative),
            plan,
        })
    }

    /// Build the scope from a plan with a project setup mount. The plan must
    /// be writable: the audit edits `/awman/project/Dockerfile.dev`.
    pub fn for_plan(plan: Arc<ResolvedProjectWorkspace>) -> Result<Self, EngineError> {
        let mount = plan.setup_mount().ok_or_else(|| {
            EngineError::Config(
                "the project refresh audit needs project-owned setup mounted at /awman/project"
                    .into(),
            )
        })?;
        if mount.access.is_read_only() {
            return Err(EngineError::Config(
                "the project refresh audit needs /awman/project mounted read-write".into(),
            ));
        }
        Ok(Self {
            dockerfile_guest_path: mount.base_dockerfile_guest_path.clone(),
            plan,
        })
    }

    /// The audit request sent to the agent: every repository's guest path
    /// and the project Dockerfile as the output target.
    pub fn prompt(&self) -> Result<String, EngineError> {
        let repos: Vec<_> = self
            .plan
            .repos()
            .iter()
            .map(|r| crate::data::templates::ProjectAuditRepo {
                slug: r.slug.to_string(),
                guest_path: r.guest_path.display().to_string(),
            })
            .collect();
        crate::data::templates::project_audit_prompt(
            &repos,
            &self.dockerfile_guest_path.display().to_string(),
        )
        .map_err(EngineError::Data)
    }

    /// The audit's prompt and launch plan, the one rule init and ready use.
    /// A scoped (project) audit names its plan's repositories and Dockerfile;
    /// otherwise the single repository's `dockerfile` is named at its path
    /// below the workspace mount, where `setup_root` is mounted.
    pub fn request(
        scope: Option<&Self>,
        dockerfile: &std::path::Path,
        setup_root: &std::path::Path,
    ) -> Result<(String, Option<Arc<ResolvedProjectWorkspace>>), EngineError> {
        if let Some(scope) = scope {
            return Ok((scope.prompt()?, Some(scope.plan.clone())));
        }
        let relative = dockerfile.strip_prefix(setup_root).map_err(|_| {
            EngineError::Config("the audit Dockerfile must be inside the mounted setup root".into())
        })?;
        let guest = std::path::Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH);
        let prompt =
            crate::data::templates::audit_prompts::dockerfile_audit_prompt(&guest.join(relative))?;
        Ok((prompt, None))
    }
}

pub struct InitEngine {
    session: Arc<Session>,
    git_engine: Arc<GitEngine>,
    runtime: Arc<dyn AgentRuntimeEngine>,
    agent_engine: Arc<AgentEngine>,
    options: InitEngineOptions,
    phase: InitPhase,
    summary: InitSummary,
    pending_dockerfile_path: Option<String>,
    dockerfile_path: PathBuf,
    /// Whether `.awman/config.json` existed when init started. Captured in
    /// `Preflight` so the `UseExisting` decision can decide whether to merge
    /// into the existing file (via `SavingDockerfileConfig`) or fold the
    /// dockerfile field into the fresh write performed by `WritingConfig`.
    config_existed_at_start: bool,
    /// The repo config this run is building, held across phases.
    ///
    /// `init` is the one engine that legitimately re-reads the repo config
    /// mid-run — it is the thing writing it. It used to do that with five
    /// separate `RepoConfig::load(&git_root).unwrap_or_default()` calls
    /// (WI 0114 F-31), which meant five chances to disagree and five silent
    /// `unwrap_or_default`s swallowing a malformed file. It now loads once in
    /// `Preflight`, mutates this copy, and saves it — the saved file and the
    /// engine's view can no longer diverge.
    repo_config: ConfigFile,
    definition: Option<crate::engine::agent::ResolvedAgent>,
    /// `.awman/config.json` and `.awman/Dockerfile.<agent>` as they were when
    /// init started (`None` = absent), captured in `Preflight`. Compared with
    /// the files on completion to report each as created, updated or kept —
    /// whichever phase wrote it, and however many times.
    snapshots: Vec<FileSnapshot>,
    /// The git root every project file is written through (no linked
    /// ancestors), opened in `Preflight`.
    tree: Option<RepoTree>,
    /// Where `--aspec` gets the template archive.
    aspec_downloader: crate::engine::aspec::AspecDownloader,
    /// Why the audit did not complete, when it was attempted and failed.
    audit_failure: Option<AuditRunFailure>,
    /// The answer to the audit question, once asked.
    audit_decision: Option<AuditDecision>,
    /// The project config revision this run last wrote or was pinned at
    /// (project-owned roots only), for revision-checked settings writes.
    project_revision: Option<crate::data::project::ProjectRevision>,
    image_preparer: Option<crate::engine::image_prep::AgentImagePreparer>,
}

impl InitEngine {
    pub fn new(
        session: Arc<Session>,
        git_engine: Arc<GitEngine>,
        runtime: Arc<dyn AgentRuntimeEngine>,
        agent_engine: Arc<AgentEngine>,
        options: InitEngineOptions,
    ) -> Self {
        let dockerfile_path = session
            .effective_config()
            .dockerfile_path(options.setup_root.path());
        Self {
            session,
            git_engine,
            runtime,
            agent_engine,
            options,
            phase: InitPhase::Preflight,
            summary: InitSummary::default(),
            pending_dockerfile_path: None,
            dockerfile_path,
            config_existed_at_start: false,
            repo_config: ConfigFile::default(),
            definition: None,
            snapshots: Vec::new(),
            tree: None,
            aspec_downloader: crate::engine::aspec::AspecDownloader::canonical(),
            audit_failure: None,
            audit_decision: None,
            project_revision: None,
            image_preparer: None,
        }
    }

    /// Why the audit did not complete, if it was attempted and failed.
    pub fn audit_failure(&self) -> Option<&AuditRunFailure> {
        self.audit_failure.as_ref()
    }

    fn project_owned(&self) -> bool {
        self.options.setup_root.is_project_owned()
    }

    /// Serve `--aspec` from `downloader` instead of the canonical template.
    pub fn with_aspec_downloader(
        mut self,
        downloader: crate::engine::aspec::AspecDownloader,
    ) -> Self {
        self.aspec_downloader = downloader;
        self
    }

    fn tree(&self) -> RepoTree {
        self.tree
            .clone()
            .expect("init preflight opened the repository tree")
    }

    /// Report `.awman/config.json` and the agent Dockerfile by comparing them
    /// with their `Preflight` snapshots. A file absent at both ends (an agent
    /// Dockerfile whose download failed) is not reported. Then mark which
    /// reported files a client still has to commit.
    fn record_snapshotted_files(&mut self) -> Result<(), EngineError> {
        if let Some(tree) = self.tree.clone() {
            for snapshot in std::mem::take(&mut self.snapshots) {
                if let Some(file) = snapshot
                    .finish(&tree)
                    .map_err(|e| EngineError::Other(e.to_string()))?
                {
                    self.summary.record_file(file);
                }
            }
        }
        self.mark_uncommitted();
        Ok(())
    }

    /// Set [`InitFile::uncommitted`] from `git status`: a file is uncommitted
    /// when it is new or differs from HEAD — whoever wrote it. Session setup
    /// provisions a missing project and agent Dockerfile before init can run,
    /// so init then reports them `kept` yet a client must still commit them.
    /// Outside git (or if git fails) each file keeps the default: uncommitted
    /// exactly when init wrote it.
    fn mark_uncommitted(&mut self) {
        // Project-owned setup lives outside every repository: nothing to
        // commit, so each written file stays reported as uncommitted.
        if self.project_owned() {
            return;
        }
        let candidates: Vec<String> = self
            .summary
            .files
            .iter()
            .filter(|f| {
                !matches!(f.status, InitFileStatus::Skipped { .. })
                    && !std::path::Path::new(&f.path).is_absolute()
            })
            .map(|f| f.path.clone())
            .collect();
        if candidates.is_empty() {
            return;
        }
        match self
            .git_engine
            .uncommitted_paths(&self.options.git_root, &candidates)
        {
            Ok(uncommitted) => {
                for file in &mut self.summary.files {
                    if candidates.contains(&file.path) {
                        file.uncommitted = uncommitted.contains(&file.path);
                    }
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "init: git status unavailable; reporting written files as uncommitted")
            }
        }
    }

    /// Report the project Dockerfile at `path`.
    fn record_project_dockerfile(&mut self, path: &std::path::Path, status: InitFileStatus) {
        self.summary.record_file(InitFile::at(
            self.options.setup_root.path(),
            path,
            InitFileKind::ProjectDockerfile,
            status,
        ));
    }

    /// Report the project Dockerfile at `rel` below the git root.
    fn record_project_dockerfile_rel(&mut self, rel: &RepoRelPath, status: InitFileStatus) {
        self.summary.record_file(InitFile::new(
            rel.display(),
            InitFileKind::ProjectDockerfile,
            status,
        ));
    }

    pub fn phase(&self) -> &InitPhase {
        &self.phase
    }

    pub fn summary(&self) -> &InitSummary {
        &self.summary
    }

    /// Save the run's repo config.
    fn save_existing_repo_config(&mut self, git_root: &std::path::Path) -> Result<(), EngineError> {
        self.repo_config
            .save(&repo_config_path(git_root), FileKind::Repo)?;
        Ok(())
    }

    /// Commit setup settings before launch leases, retaining the existing
    /// binding authorities and accepting only this store write's new revision.
    fn save_project_settings(
        &mut self,
        edit: &mut dyn FnMut(&mut serde_json::Value),
    ) -> Result<(), EngineError> {
        let pin = self
            .session
            .project()
            .ok_or(EngineError::ProjectPlanMissing)?
            .clone();
        let expected = self
            .project_revision
            .as_ref()
            .ok_or(EngineError::ProjectPlanMissing)?;
        let store = crate::data::project::ProjectStore::from_env(self.session.env())?;
        let record = store
            .update_settings(pin.project_id, expected, &mut |doc| {
                if !doc.is_object() {
                    *doc = serde_json::json!({});
                }
                for key in ["agents", "runtime"] {
                    if !doc.get(key).is_some_and(serde_json::Value::is_object) {
                        doc[key] = serde_json::json!({});
                    }
                }
                edit(doc);
                Ok(())
            })
            .map_err(|error| EngineError::Config(error.to_string()))?;
        let mut updated = pin;
        updated.config_revision = record.revision.clone();
        let mut session = (*self.session).clone();
        session.pin_project(updated, &record)?;
        self.project_revision = Some(record.revision.clone());
        self.repo_config = record.settings.clone();
        self.adopt_session(session);
        Ok(())
    }

    /// Continue with `session` (its config re-read or its project re-pinned)
    /// and the Dockerfile path it configures.
    fn adopt_session(&mut self, session: Session) {
        self.dockerfile_path = session
            .effective_config()
            .dockerfile_path(self.options.setup_root.path());
        self.session = Arc::new(session);
    }

    pub(crate) fn session(&self) -> &Session {
        &self.session
    }

    fn reload_saved_config(&mut self) -> Result<(), EngineError> {
        let mut session = (*self.session).clone();
        if let Some(pin) = session.project().cloned() {
            let record = crate::data::project::ProjectStore::from_env(session.env())?
                .find(pin.project_id)
                .map_err(|error| EngineError::Config(error.to_string()))?;
            // Retain the authorized bindings and revision: a concurrent
            // project edit must be admitted by a fresh invocation.
            session.pin_project(pin, &record)?;
        } else {
            session.reload_config()?;
        }
        self.adopt_session(session);
        Ok(())
    }

    pub(crate) fn set_audit_scope(&mut self, scope: Option<AuditScope>) {
        self.options.audit = scope;
    }

    /// The audit could not be launched (its image could not be prepared, or
    /// its launch failed): every such case is reported the same way.
    fn fail_audit_launch(&mut self, frontend: &mut dyn InitFrontend, failure: AuditRunFailure) {
        self.summary.audit = crate::engine::agent::audit::report_launch_failure(frontend, &failure);
        self.audit_failure = Some(failure);
    }

    /// An accepted audit that cannot be launched at all (its scope could not
    /// be admitted): nothing is built, the audit is reported as a launch
    /// failure and the run continues after the audit.
    pub(crate) fn abandon_audit(
        &mut self,
        frontend: &mut dyn InitFrontend,
        failure: AuditRunFailure,
    ) {
        self.summary.image_build = StepStatus::Skipped;
        self.summary.agent_image_build = StepStatus::Skipped;
        self.summary.image_rebuild = StepStatus::Skipped;
        self.fail_audit_launch(frontend, failure);
        self.phase = InitPhase::AwaitingWorkItemsDecision;
    }

    /// Step through every phase up to and including the audit question, and
    /// return its answer. A run that ends before the question is an error.
    pub async fn run_until_audit_decision(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> Result<AuditDecision, EngineError> {
        while self.audit_decision.is_none() {
            if matches!(self.phase, InitPhase::Complete | InitPhase::Failed(_)) {
                return Err(EngineError::Other(
                    "init finished before the audit question".into(),
                ));
            }
            self.step(frontend).await?;
        }
        Ok(self.audit_decision.expect("set by the loop"))
    }

    pub async fn step(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> Result<InitPhase, EngineError> {
        use crate::data::repo_dockerfile_paths::RepoDockerfilePaths;
        use crate::data::templates;

        frontend.report_phase(&self.phase);
        let git_root = self.options.git_root.clone();
        // Every setup file, tag and build context below uses the setup root;
        // `git_root` is only the checkout aspec and `git status` look at.
        let setup = self.options.setup_root.clone();
        let root = setup.path().to_path_buf();
        let project_owned = setup.is_project_owned();

        let next = match &self.phase {
            InitPhase::Preflight => {
                self.definition = Some(
                    self.agent_engine
                        .resolve_definition(&self.session, &self.options.agent)?,
                );
                // Every project file below is written through this tree: no
                // linked ancestor (a symlinked `.awman/`, say) is followed.
                let tree = RepoTree::open(&root).map_err(|e| EngineError::Other(e.to_string()))?;
                // Snapshot before creating .awman/ so we can tell whether
                // config.json already existed when init began. A project's
                // root `config.json` always exists: it is the project record.
                self.config_existed_at_start = setup.config_path().exists();
                self.project_revision = self
                    .session
                    .project()
                    .map(|pin| pin.config_revision.clone());
                // One load for the whole run (F-31). A malformed file is
                // reported here, where the user can still see which file and
                // why, rather than being silently defaulted away five times.
                self.repo_config = if project_owned {
                    ConfigFile::load(&setup.config_path(), FileKind::Project)?
                } else if self.config_existed_at_start {
                    ConfigFile::load(&repo_config_path(&root), FileKind::Repo)?
                } else {
                    ConfigFile::default()
                };
                let agent_dockerfile =
                    RepoDockerfilePaths::new(&root).agent_dockerfile(self.options.agent.as_str());
                let mut snapshots = Vec::new();
                // Project settings are written through the project store
                // (revision-checked), never by the repository config writer,
                // so only the agent Dockerfile is snapshotted there.
                let mut tracked = vec![(agent_dockerfile, InitFileKind::AgentDockerfile)];
                if !project_owned {
                    tracked.insert(0, (repo_config_path(&root), InitFileKind::RepoConfig));
                }
                for (path, kind) in tracked {
                    let rel = tree.relative(&path).ok_or_else(|| {
                        EngineError::Other(format!(
                            "{} is not below the setup root",
                            path.display()
                        ))
                    })?;
                    snapshots.push(
                        FileSnapshot::take(&tree, rel, kind)
                            .map_err(|e| EngineError::Other(e.to_string()))?,
                    );
                }
                self.snapshots = snapshots;
                // `.awman/` must be a real directory: the config and agent
                // Dockerfile are written into it.
                tree.create_dir_all(
                    &RepoRelPath::new(std::path::Path::new(".awman")).expect("plain name"),
                )
                .map_err(|e| EngineError::Other(e.to_string()))?;
                self.tree = Some(tree);
                InitPhase::AwaitingAspecDecision
            }
            InitPhase::AwaitingAspecDecision if project_owned => {
                // aspec belongs to repositories; project setup never adds it.
                self.summary.aspec_folder = StepStatus::Skipped;
                InitPhase::SettingUpDockerfile
            }
            InitPhase::AwaitingAspecDecision => {
                let aspec_exists = git_root.join("aspec").exists();
                if self.options.run_aspec_setup {
                    // --aspec flag: always set up (download templates).
                    InitPhase::CreatingAspecFolder
                } else if aspec_exists {
                    // aspec/ already exists: ask if the user wants to replace it.
                    if frontend.ask_replace_aspec()? {
                        InitPhase::CreatingAspecFolder
                    } else {
                        self.summary.aspec_folder = StepStatus::Skipped;
                        InitPhase::SettingUpDockerfile
                    }
                } else {
                    // No aspec/ and no --aspec flag: skip entirely.
                    self.summary.aspec_folder = StepStatus::Skipped;
                    InitPhase::SettingUpDockerfile
                }
            }
            InitPhase::CreatingAspecFolder => {
                // Always try to download the aspec template — this phase is only
                // reached when --aspec is passed or the user confirmed replacement.
                let tree = self.tree();
                let mut downloaded = false;
                let mut written = Vec::new();
                let result = match self.aspec_downloader.download().await {
                    Ok(bytes) => {
                        crate::engine::aspec::AspecDownloader::extract(&bytes, &tree, &mut written)
                    }
                    Err(e) => Err(e),
                };
                // Every template file is reported — also those written
                // before a failure part-way through.
                for file in written {
                    self.summary.record_file(file);
                }
                match result {
                    Ok(()) => downloaded = true,
                    Err(e) => frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: format!("aspec download failed: {e}; using empty aspec directory"),
                    }),
                }
                if !downloaded {
                    // Fall back to creating an empty aspec dir so subsequent
                    // engines can write into it.
                    tree.create_dir_all(
                        &RepoRelPath::new(std::path::Path::new("aspec")).expect("plain name"),
                    )
                    .map_err(|e| EngineError::Other(e.to_string()))?;
                }
                self.summary.aspec_folder = StepStatus::Done;
                InitPhase::SettingUpDockerfile
            }
            InitPhase::SettingUpDockerfile => {
                let dockerfile_path = self.dockerfile_path.clone();
                match inspect_project_dockerfile(&dockerfile_path) {
                    ExistingDockerfile::Usable => {
                        self.summary.dockerfile = StepStatus::Done;
                        self.record_project_dockerfile(&dockerfile_path, InitFileStatus::Kept);
                        InitPhase::SettingUpAgentDockerfile
                    }
                    ExistingDockerfile::Missing => InitPhase::AwaitingDockerfileDecision,
                    // A dangling link, directory or special file: not a
                    // Dockerfile a build can use, and not something to
                    // replace. Say so instead of reporting it kept.
                    ExistingDockerfile::Unusable(reason) => {
                        frontend.write_message(crate::data::message::UserMessage {
                            level: crate::data::message::MessageLevel::Warning,
                            text: reason.clone(),
                        });
                        self.record_project_dockerfile(
                            &dockerfile_path,
                            InitFileStatus::Skipped { reason },
                        );
                        self.summary.dockerfile = StepStatus::Skipped;
                        InitPhase::SettingUpAgentDockerfile
                    }
                }
            }
            InitPhase::AwaitingDockerfileDecision => {
                use crate::engine::init::frontend::DockerfileSetupDecision;
                let dockerfile_display = self
                    .dockerfile_path
                    .strip_prefix(&root)
                    .unwrap_or(&self.dockerfile_path)
                    .display()
                    .to_string();
                match frontend.ask_dockerfile_setup(
                    &self.options.dockerfile_setup_prompt,
                    &root,
                    &dockerfile_display,
                )? {
                    DockerfileSetupDecision::CreateNew => {
                        // The path `SettingUpDockerfile` looked at and every
                        // build reads — the configured `runtime.dockerfile`,
                        // else `Dockerfile.dev` — never a fixed name the
                        // build would then ignore.
                        let dockerfile_path = self.dockerfile_path.clone();
                        let tree = self.tree();
                        match ProjectDockerfileTarget::classify(&tree, &dockerfile_path) {
                            ProjectDockerfileTarget::InRepo(rel) => {
                                let status = create_project_dockerfile(
                                    &tree,
                                    &rel,
                                    templates::project_dockerfile_dev().as_bytes(),
                                )
                                .map_err(|e| EngineError::Other(e.to_string()))?;
                                if let InitFileStatus::Skipped { reason } = &status {
                                    frontend.write_message(crate::data::message::UserMessage {
                                        level: crate::data::message::MessageLevel::Warning,
                                        text: reason.clone(),
                                    });
                                    self.summary.dockerfile = StepStatus::Skipped;
                                } else {
                                    self.summary.dockerfile = StepStatus::Done;
                                }
                                self.record_project_dockerfile_rel(&rel, status);
                            }
                            ProjectDockerfileTarget::OutsideRepo(path) => {
                                let reason = ProjectDockerfileTarget::outside_reason(&path);
                                frontend.write_message(crate::data::message::UserMessage {
                                    level: crate::data::message::MessageLevel::Warning,
                                    text: reason.clone(),
                                });
                                self.record_project_dockerfile(
                                    &path,
                                    InitFileStatus::Skipped { reason },
                                );
                                self.summary.dockerfile = StepStatus::Skipped;
                            }
                        }
                        InitPhase::SettingUpAgentDockerfile
                    }
                    DockerfileSetupDecision::UseExisting(path) => {
                        // An absolute path replaces the root when joined.
                        let resolved = root.join(&path);
                        if !matches!(
                            ProjectDockerfileTarget::classify(&self.tree(), &resolved),
                            ProjectDockerfileTarget::InRepo(_)
                        ) {
                            return Err(EngineError::Config(
                                "the project Dockerfile must be inside the setup root".into(),
                            ));
                        }
                        match inspect_project_dockerfile(&resolved) {
                            ExistingDockerfile::Usable => {}
                            ExistingDockerfile::Missing => {
                                return Err(EngineError::Config(format!("{path} does not exist")))
                            }
                            ExistingDockerfile::Unusable(reason) => {
                                return Err(EngineError::Config(reason))
                            }
                        }
                        self.record_project_dockerfile(&resolved, InitFileStatus::Kept);
                        self.dockerfile_path = resolved;
                        self.pending_dockerfile_path = Some(path);
                        // If config already existed at init start, merge into
                        // it via SavingDockerfileConfig. Otherwise, let
                        // WritingConfig fold the dockerfile field into the
                        // single initial write (preserves the `agent` field).
                        if self.config_existed_at_start {
                            InitPhase::SavingDockerfileConfig
                        } else {
                            self.summary.dockerfile = StepStatus::Done;
                            InitPhase::SettingUpAgentDockerfile
                        }
                    }
                    DockerfileSetupDecision::Skip => {
                        let dockerfile_path = self.dockerfile_path.clone();
                        self.record_project_dockerfile(
                            &dockerfile_path,
                            InitFileStatus::Skipped {
                                reason: "Dockerfile setup was declined".to_string(),
                            },
                        );
                        self.summary.dockerfile = StepStatus::Skipped;
                        InitPhase::SettingUpAgentDockerfile
                    }
                }
            }
            InitPhase::SavingDockerfileConfig => {
                if let Some(dockerfile) = self.pending_dockerfile_path.take() {
                    self.repo_config
                        .runtime
                        .get_or_insert_with(Default::default)
                        .dockerfile = Some(dockerfile);
                }
                if project_owned {
                    let dockerfile = self
                        .repo_config
                        .runtime
                        .as_ref()
                        .and_then(|r| r.dockerfile.clone());
                    self.save_project_settings(&mut |doc| {
                        doc["runtime"]["dockerfile"] = serde_json::json!(dockerfile);
                    })?;
                } else {
                    self.save_existing_repo_config(&root)?;
                    self.reload_saved_config()?;
                }
                self.summary.dockerfile = StepStatus::Done;
                InitPhase::SettingUpAgentDockerfile
            }
            // Issue 10: Ensure .awman/Dockerfile.<agent> exists.
            InitPhase::SettingUpAgentDockerfile => {
                let paths = RepoDockerfilePaths::new(&root);
                let project_tag = crate::data::image_tags::setup_project_image_tag(&setup);
                let def = self
                    .definition
                    .as_ref()
                    .expect("init preflight resolved the definition");
                {
                    let dl =
                        crate::engine::agent::provision_agent_dockerfile(def, &paths, &project_tag)
                            .await;
                    if let Err(e) = dl {
                        if def.is_custom() {
                            return Err(EngineError::Other(format!(
                                "agent Dockerfile render failed: {e}"
                            )));
                        }
                        frontend.write_message(crate::data::message::UserMessage {
                            level: crate::data::message::MessageLevel::Warning,
                            text: format!(
                                "agent Dockerfile download failed: {e}; continuing without it"
                            ),
                        });
                    } else if let Ok(sync) = dl {
                        for warning in sync.warnings {
                            frontend.write_message(crate::data::message::UserMessage {
                                level: crate::data::message::MessageLevel::Warning,
                                text: warning,
                            });
                        }
                    }
                }
                InitPhase::WritingConfig
            }
            InitPhase::WritingConfig if project_owned => {
                // The project record is the settings file: never replaced,
                // only given a default agent when it names none.
                let has_default = self
                    .repo_config
                    .agents
                    .as_ref()
                    .is_some_and(|a| a.default.is_some());
                if has_default {
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Info,
                        text: "project config.json already names a default agent — preserving it."
                            .to_string(),
                    });
                } else {
                    let agent = self.options.agent.as_str().to_string();
                    self.save_project_settings(&mut |doc| {
                        doc["agents"]["default"] = serde_json::json!(agent);
                    })?;
                }
                self.summary.config = StepStatus::Done;
                InitPhase::AwaitingAuditDecision
            }
            InitPhase::WritingConfig => {
                let config_path = repo_config_path(&root);
                if !config_path.exists() {
                    let cfg = ConfigFile {
                        agents: Some(crate::data::config::AgentsConfig {
                            default: Some(self.options.agent.as_str().to_string()),
                            ..Default::default()
                        }),
                        runtime: self.pending_dockerfile_path.take().map(|dockerfile| {
                            crate::data::config::RuntimeConfig {
                                dockerfile: Some(dockerfile),
                                ..Default::default()
                            }
                        }),
                        ..Default::default()
                    };
                    cfg.save(&config_path, FileKind::Repo)?;
                } else {
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Info,
                        text: ".awman/config.json already present — preserving existing config."
                            .to_string(),
                    });
                }
                self.reload_saved_config()?;
                self.summary.config = StepStatus::Done;
                InitPhase::AwaitingAuditDecision
            }
            InitPhase::AwaitingAuditDecision => {
                let accepted = frontend.ask_run_audit()?;
                self.audit_decision = Some(if accepted {
                    AuditDecision::Accepted
                } else {
                    AuditDecision::Declined
                });
                if accepted {
                    InitPhase::BuildingImage
                } else {
                    self.summary.audit = StepStatus::Skipped;
                    self.summary.image_build = StepStatus::Skipped;
                    self.summary.agent_image_build = StepStatus::Skipped;
                    self.summary.image_rebuild = StepStatus::Skipped;
                    InitPhase::AwaitingWorkItemsDecision
                }
            }
            InitPhase::BuildingImage if self.imports_images() => {
                let images = self.prepare_import_images(false, frontend).await;
                let failure = images.failure().map(AuditRunFailure::launch);
                self.summary.image_build = images.base;
                self.summary.agent_image_build = images.agents;
                if let Some(failure) = failure {
                    self.fail_audit_launch(frontend, failure);
                    self.summary.image_rebuild = StepStatus::Skipped;
                    InitPhase::AwaitingWorkItemsDecision
                } else {
                    InitPhase::RunningAudit
                }
            }
            InitPhase::BuildingImage => {
                // Issue 16: Docker daemon pre-check — soft failure allows
                // run_to_completion to surface a summary rather than aborting.
                if !self.runtime.is_available() {
                    let msg = "Docker daemon is not running. Install Docker and retry.".to_string();
                    self.summary.image_build = StepStatus::Failed(msg.clone());
                    self.summary.agent_image_build = StepStatus::Skipped;
                    self.summary.image_rebuild = StepStatus::Skipped;
                    self.fail_audit_launch(frontend, AuditRunFailure::launch(msg.clone()));
                    frontend
                        .report_step_status(&InitStep::BuildImage.into(), StepStatus::Failed(msg));
                    self.phase = InitPhase::AwaitingWorkItemsDecision;
                    return Ok(self.phase.clone());
                }

                let dockerfile_path = self.dockerfile_path.clone();
                let tag = crate::data::image_tags::setup_project_image_tag(&setup);
                frontend.report_step_status(&InitStep::BuildBaseImage.into(), StepStatus::Running);
                let mut sink = |line: &str| {
                    frontend.report_step_status(&SetupStep::output(line), StepStatus::Running);
                };
                let result = setup_build_request(&tag, &dockerfile_path, &setup)
                    .and_then(|request| self.runtime.build_image(&request, &mut sink));
                match result {
                    Ok(()) => {
                        self.summary.image_build = StepStatus::Done;
                        frontend
                            .report_step_status(&InitStep::BuildBaseImage.into(), StepStatus::Done);
                        InitPhase::BuildingAgentImage
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.summary.image_build = StepStatus::Failed(msg.clone());
                        frontend.report_step_status(
                            &InitStep::BuildBaseImage.into(),
                            StepStatus::Failed(msg.clone()),
                        );
                        // Skip audit; nothing to audit without a base image.
                        self.fail_audit_launch(
                            frontend,
                            AuditRunFailure::launch(format!(
                                "the bootstrap base image {tag} could not be built: {msg}"
                            )),
                        );
                        self.summary.agent_image_build = StepStatus::Skipped;
                        self.summary.image_rebuild = StepStatus::Skipped;
                        InitPhase::AwaitingWorkItemsDecision
                    }
                }
            }
            // Issue 11: Build the agent image after the base image.
            InitPhase::BuildingAgentImage => {
                let paths = RepoDockerfilePaths::new(&root);
                let agent_dockerfile = paths.agent_dockerfile(self.options.agent.as_str());
                let agent_tag = crate::data::image_tags::setup_agent_image_tag(
                    &setup,
                    self.options.agent.as_str(),
                );

                if agent_dockerfile.exists() {
                    frontend
                        .report_step_status(&InitStep::BuildAgentImage.into(), StepStatus::Running);
                    let mut sink = |line: &str| {
                        frontend.report_step_status(&SetupStep::output(line), StepStatus::Running);
                    };
                    let result = setup_build_request(&agent_tag, &agent_dockerfile, &setup)
                        .and_then(|request| self.runtime.build_image(&request, &mut sink));
                    match result {
                        Ok(()) => {
                            self.summary.agent_image_build = StepStatus::Done;
                            frontend.report_step_status(
                                &InitStep::BuildAgentImage.into(),
                                StepStatus::Done,
                            );
                        }
                        Err(e) => {
                            let msg = self
                                .definition
                                .as_ref()
                                .map(|def| crate::engine::agent::custom_build_failure(def, &e))
                                .unwrap_or_else(|| e.to_string());
                            self.summary.agent_image_build = StepStatus::Failed(msg.clone());
                            frontend.report_step_status(
                                &InitStep::BuildAgentImage.into(),
                                StepStatus::Failed(msg),
                            );
                        }
                    }
                } else {
                    self.summary.agent_image_build = StepStatus::Skipped;
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: "Agent Dockerfile not found; skipping agent image build.".to_string(),
                    });
                }
                if let StepStatus::Failed(reason) = &self.summary.agent_image_build {
                    let failure = AuditRunFailure::launch(reason.clone());
                    self.fail_audit_launch(frontend, failure);
                    InitPhase::AwaitingWorkItemsDecision
                } else if self.summary.agent_image_build == StepStatus::Skipped {
                    self.fail_audit_launch(
                        frontend,
                        AuditRunFailure::launch("the audit agent's Dockerfile is missing"),
                    );
                    InitPhase::AwaitingWorkItemsDecision
                } else {
                    InitPhase::RunningAudit
                }
            }
            InitPhase::RunningAudit => {
                use crate::engine::agent::AgentRunOptions;

                // Use the shared credentialed audit launch so overlays,
                // settings and the standard /workspace working dir apply,
                // with the same terminal lifecycle as ready's audit.
                // A project audit instead carries the resolved multi-repo
                // plan: the engine derives every mount, the primary cwd, the
                // additional directories and the project prompt section from
                // it, and the request names every repository and the project
                // Dockerfile as its output target.
                let request =
                    AuditScope::request(self.options.audit.as_ref(), &self.dockerfile_path, &root);
                let (initial_prompt, workspace_plan) = match request {
                    Ok(request) => request,
                    Err(error) => {
                        self.fail_audit_launch(frontend, AuditRunFailure::Launch(Arc::new(error)));
                        self.phase = InitPhase::RebuildingAfterAudit;
                        return Ok(self.phase.clone());
                    }
                };
                let run_opts = AgentRunOptions {
                    yolo: None,
                    auto: None,
                    plan: None,
                    allowed_tools: vec![],
                    disallowed_tools: vec![],
                    initial_prompt: Some(initial_prompt),
                    allow_docker: false,
                    non_interactive: self.options.audit_non_interactive,
                    model: None,
                    env_passthrough: None,
                    directory_overlays: vec![],
                    include_all_skills: false,
                    named_skills: vec![],
                    image_tag_override: None,
                    workspace_plan,
                    ..Default::default()
                };
                match crate::engine::agent::audit::run(
                    self.options.audit_launcher.as_ref(),
                    &self.runtime,
                    &self.session,
                    &self.options.agent,
                    &run_opts,
                    &self.options.cancel,
                    frontend,
                )
                .await
                {
                    Ok(()) => self.summary.audit = StepStatus::Done,
                    Err(failure @ AuditRunFailure::Launch(_)) => {
                        self.fail_audit_launch(frontend, failure)
                    }
                    Err(failure) => {
                        self.summary.audit = failure.status();
                        self.audit_failure = Some(failure);
                    }
                }
                // Issue 12: After the audit, rebuild images if audit succeeded.
                InitPhase::RebuildingAfterAudit
            }
            // Issue 12: Post-audit image rebuild in init.
            InitPhase::RebuildingAfterAudit if self.imports_images() => {
                if matches!(self.summary.audit, StepStatus::Done) {
                    let images = self.rebuild_import_images(frontend).await;
                    self.summary.image_rebuild = images.base;
                    self.summary.agent_image_build = images.agents;
                } else {
                    self.summary.image_rebuild = StepStatus::Skipped;
                }
                InitPhase::AwaitingWorkItemsDecision
            }
            InitPhase::RebuildingAfterAudit => {
                if matches!(self.summary.audit, StepStatus::Done) {
                    let dockerfile_path = self.dockerfile_path.clone();
                    let paths = RepoDockerfilePaths::new(&root);
                    let tag = crate::data::image_tags::setup_project_image_tag(&setup);
                    frontend.report_step_status(
                        &InitStep::RebuildingAfterAudit.into(),
                        StepStatus::Running,
                    );
                    let mut sink = |line: &str| {
                        frontend.report_step_status(&SetupStep::output(line), StepStatus::Running);
                    };
                    let result = setup_build_request(&tag, &dockerfile_path, &setup)
                        .and_then(|request| self.runtime.build_image(&request, &mut sink));
                    match result {
                        Ok(()) => {
                            self.summary.image_rebuild = StepStatus::Done;
                            frontend.report_step_status(
                                &InitStep::RebuildingAfterAudit.into(),
                                StepStatus::Done,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            self.summary.image_rebuild = StepStatus::Failed(msg.clone());
                            frontend.report_step_status(
                                &InitStep::RebuildingAfterAudit.into(),
                                StepStatus::Failed(msg),
                            );
                        }
                    }
                    // Also rebuild agent image.
                    if matches!(self.summary.image_rebuild, StepStatus::Done) {
                        let agent_dockerfile = paths.agent_dockerfile(self.options.agent.as_str());
                        if agent_dockerfile.exists() {
                            let definition = self
                                .definition
                                .as_ref()
                                .expect("init preflight resolved the definition");
                            let sync = crate::engine::agent::provision_agent_dockerfile(
                                definition, &paths, &tag,
                            )
                            .await?;
                            for warning in sync.warnings {
                                frontend.write_message(crate::data::message::UserMessage {
                                    level: crate::data::message::MessageLevel::Warning,
                                    text: warning,
                                });
                            }
                            let agent_tag = crate::data::image_tags::setup_agent_image_tag(
                                &setup,
                                self.options.agent.as_str(),
                            );
                            let mut agent_sink = |line: &str| {
                                frontend.report_step_status(
                                    &SetupStep::output(line),
                                    StepStatus::Running,
                                );
                            };
                            let result = setup_build_request(&agent_tag, &agent_dockerfile, &setup)
                                .and_then(|request| {
                                    self.runtime.build_image(&request, &mut agent_sink)
                                });
                            if let Err(error) = result {
                                let status = StepStatus::Failed(
                                    crate::engine::agent::custom_build_failure(definition, error),
                                );
                                self.summary.agent_image_build = status.clone();
                                frontend
                                    .report_step_status(&InitStep::BuildAgentImage.into(), status);
                            }
                        }
                        // Every other agent image of a project derives from the
                        // rebuilt project base, so refresh each one that has
                        // a Dockerfile in the project folder.
                        if project_owned {
                            // Only trusted, known agent definitions (M7).
                            let (buildable, skipped) =
                                crate::engine::agent::registry::AgentRegistry::buildable_agent_dockerfiles(
                                    &self.session,
                                    paths.discover_agent_dockerfiles(),
                                );
                            for skip in skipped {
                                frontend.write_message(skip.warning());
                            }
                            for (agent, dockerfile) in buildable {
                                if agent == self.options.agent.as_str() {
                                    continue;
                                }
                                let agent_tag =
                                    crate::data::image_tags::setup_agent_image_tag(&setup, &agent);
                                let mut agent_sink = |line: &str| {
                                    frontend.report_step_status(
                                        &SetupStep::output(line),
                                        StepStatus::Running,
                                    );
                                };
                                let result = setup_build_request(&agent_tag, &dockerfile, &setup)
                                    .and_then(|request| {
                                        self.runtime.build_image(&request, &mut agent_sink)
                                    });
                                if let Err(error) = result {
                                    let status = StepStatus::Failed(format!("{agent}: {error}"));
                                    self.summary.agent_image_build = status.clone();
                                    frontend.report_step_status(
                                        &InitStep::BuildAgentImage.into(),
                                        status,
                                    );
                                }
                            }
                        }
                    }
                } else {
                    self.summary.image_rebuild = StepStatus::Skipped;
                }
                InitPhase::AwaitingWorkItemsDecision
            }
            InitPhase::AwaitingWorkItemsDecision if project_owned => {
                // Work-item sources are repository setup; a project-owned
                // folder takes them from its own config.json when set there.
                self.summary.work_items_setup = StepStatus::Skipped;
                InitPhase::Complete
            }
            InitPhase::AwaitingWorkItemsDecision => {
                let aspec_exists = git_root.join("aspec").exists();
                if aspec_exists {
                    self.summary.work_items_setup = StepStatus::Skipped;
                    InitPhase::Complete
                } else {
                    let cfg = frontend.ask_work_items_setup()?;
                    if let Some(work_items) = cfg {
                        self.repo_config.work_items = Some(work_items);
                        self.save_existing_repo_config(&root)?;
                        InitPhase::WritingWorkItemsConfig
                    } else {
                        self.summary.work_items_setup = StepStatus::Skipped;
                        InitPhase::Complete
                    }
                }
            }
            InitPhase::WritingWorkItemsConfig => {
                self.summary.work_items_setup = StepStatus::Done;
                InitPhase::Complete
            }
            InitPhase::Complete | InitPhase::Failed(_) => self.phase.clone(),
        };
        self.phase = next.clone();
        if matches!(self.phase, InitPhase::Complete | InitPhase::Failed(_)) {
            self.record_snapshotted_files()?;
            frontend.report_summary(&self.summary);
        }
        Ok(next)
    }

    pub async fn run_to_completion(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> Result<InitSummary, EngineError> {
        loop {
            let next = self.step(frontend).await?;
            if matches!(next, InitPhase::Complete | InitPhase::Failed(_)) {
                break;
            }
        }
        Ok(self.summary.clone())
    }
}

/// A runtime build of `dockerfile` for `setup`'s image family, with the
/// setup root as the build context (asserted to be the exact project folder
/// for project-owned setup).
fn setup_build_request(
    tag: &str,
    dockerfile: &std::path::Path,
    setup: &SetupRoot,
) -> Result<crate::engine::container::BuildRequest, EngineError> {
    crate::engine::container::BuildRequest::for_setup_root(tag, dockerfile, setup, false)
}
