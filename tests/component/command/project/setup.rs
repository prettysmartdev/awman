//! Project-owned setup (WI 0045 §3a): the single setup choice, scaffolding
//! with preservation and rollback, requirement inspection, and builds rooted
//! at the project folder. A recording runtime stands in for the container
//! engine; two private repositories with different toolchains are bound.
use crate::support;
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::catalogue::FrontendKind;
use awman::command::dispatch::Engines;
use awman::command::dispatch::{BuiltCommand, Dispatch};
use awman::command::project::ops::*;
use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use awman::command::project::setup::*;
use awman::data::fs::AuthPathResolver;
use awman::data::message::{UserMessage, UserMessageSink};
use awman::data::project::*;
use awman::data::session::{AgentHandle, Session, SessionOpenOptions, StaticGitRootResolver};
use awman::data::setup_step::SetupStep;
use awman::data::step_status::StepStatus;
use awman::data::WorkflowStateStore;
use awman::engine::agent::AgentEngine;
use awman::engine::agent_runtime::{
    execution::AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
    ResolvedAgentOptions,
};
use awman::engine::auth::AuthEngine;
use awman::engine::container::BuildRequest;
use awman::engine::error::EngineError;
use awman::engine::git::GitEngine;
use awman::engine::init::frontend::{DockerfileSetupChoice, DockerfileSetupDecision};
use awman::engine::init::{InitFrontend, InitPhase, InitSummary};
use awman::engine::overlay::OverlayEngine;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// One captured audit launch: every mount, the working directory and the
/// seeded request, exactly as the engine resolved them for the runtime.
#[derive(Debug, Clone)]
pub(super) struct Launch {
    pub mounts: Vec<(PathBuf, PathBuf, bool)>,
    pub working_dir: Option<PathBuf>,
    pub prompt: Option<String>,
    pub mode_flags: Vec<String>,
    pub additional_dirs: Vec<(String, PathBuf)>,
    pub codex_settings_files: Vec<String>,
}

/// Records every image build and container launch; never runs anything.
/// A launch is refused after capture, so the audit reports a launch failure
/// (the success/exit-code paths are covered in-crate where an execution can
/// be constructed).
pub(super) struct Recorder {
    caps: Capabilities,
    pub builds: Mutex<Vec<BuildRequest>>,
    pub launches: Mutex<Vec<Launch>>,
    pub fail_builds: bool,
    pub image_probes: std::sync::atomic::AtomicUsize,
}

impl Recorder {
    pub(super) fn new_for_tests(project_workspace: bool, fail_builds: bool) -> Self {
        Self {
            caps: Capabilities {
                arbitrary_host_mounts: project_workspace,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            builds: Default::default(),
            launches: Default::default(),
            fail_builds,
            image_probes: Default::default(),
        }
    }
}

impl AgentRuntimeEngine for Recorder {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(
        &self,
        handle: &awman::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), awman::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(awman::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        env: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn ready_agent(
        &self,
        _: &str,
        _: awman::engine::agent_runtime::ReadyAgentOptions,
        _: &mut dyn UserMessageSink,
    ) -> Result<(), EngineError> {
        Ok(())
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        self.image_probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(true)
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
        self.image_probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // As a real runtime does, an image carries the labels it was last
        // built with.
        let labels = self
            .builds
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|build| build.reference == tag && !self.fail_builds)
            .map(|build| build.labels.clone())
            .unwrap_or_default();
        Ok(Some(awman::engine::container::runtime::ImageMetadata {
            id: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: None,
            tags: vec![],
            labels,
            size_bytes: 0,
        }))
    }
    fn build_image(
        &self,
        request: &BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        self.builds.lock().unwrap().push(request.clone());
        if self.fail_builds {
            return Err(EngineError::Container("injected build failure".into()));
        }
        Ok(())
    }
    fn runtime_name(&self) -> &'static str {
        "test"
    }
    fn display_name(&self) -> &'static str {
        "recording runtime"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        true
    }
    fn build(&self, options: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
        let ResolvedAgentOptions::Container(options) = options else {
            panic!("the audit uses the container paradigm");
        };
        self.launches.lock().unwrap().push(Launch {
            mounts: options
                .overlays
                .iter()
                .map(|o| {
                    (
                        o.host_path.clone(),
                        o.container_path.clone(),
                        o.permission == awman::data::config::overlays::OverlayPermission::ReadOnly,
                    )
                })
                .collect(),
            working_dir: options.working_dir.clone(),
            prompt: options.seeded_prompt.clone(),
            mode_flags: options.agent_mode_flags.clone(),
            additional_dirs: options.agent_add_dirs.clone(),
            codex_settings_files: options
                .overlays
                .iter()
                .find(|m| m.container_path.ends_with(".codex"))
                .map(|m| {
                    std::fs::read_dir(&m.host_path)
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default(),
        });
        Err(EngineError::Other(
            "captured by the recording runtime".into(),
        ))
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
        panic!("not used")
    }
    fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
        panic!("not used")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("not used")
    }
}

/// An interactive frontend that answers the audit question with `audit`
/// and records how often it was asked.
#[derive(Default)]
pub(super) struct Answers {
    pub audit: bool,
    pub audit_questions: usize,
    pub messages: Vec<String>,
}
impl UserMessageSink for Answers {
    fn write_message(&mut self, message: UserMessage) {
        self.messages.push(message.text);
    }
    fn replay_queued(&mut self) {}
}
impl awman::engine::agent::AgentImageFrontend for Answers {
    fn report_step_status(&mut self, _: &SetupStep, _: StepStatus) {}
    fn container_frontend(
        &mut self,
    ) -> Box<dyn awman::engine::agent_runtime::frontend::AgentFrontend> {
        panic!("the recording runtime never starts a container")
    }
    fn audit_session(
        &mut self,
        _: awman::data::launch_metadata::LaunchFacts,
    ) -> awman::engine::agent::AuditSession<'_> {
        panic!("the recording runtime never starts an audit agent")
    }
}
impl InitFrontend for Answers {
    fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
        panic!("project setup never offers aspec")
    }
    fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
        self.audit_questions += 1;
        Ok(self.audit)
    }
    fn ask_work_items_setup(
        &mut self,
    ) -> Result<Option<awman::data::config::work_items::WorkItemsConfig>, EngineError> {
        panic!("project setup never offers work-items setup")
    }
    fn ask_dockerfile_setup(
        &mut self,
        _: &awman::data::prompt::Prompt<DockerfileSetupChoice>,
        _: &Path,
        _: &str,
    ) -> Result<DockerfileSetupDecision, EngineError> {
        Ok(DockerfileSetupDecision::CreateNew)
    }
    fn report_phase(&mut self, _: &InitPhase) {}
    fn report_summary(&mut self, _: &InitSummary) {}
}

/// Two private repositories with distinct toolchains, a project over both,
/// a session pinned to it and engines backed by the recording runtime.
pub(super) struct World {
    pub s: TestSandbox,
    pub env: awman::data::config::EnvSnapshot,
    pub api: PathBuf,
    pub web: PathBuf,
    pub record: ProjectRecord,
    pub runtime: Arc<Recorder>,
}

impl World {
    pub fn new(id: &'static str, source: SetupSource) -> Self {
        Self::with_runtime(id, source, Recorder::new_for_tests(true, false))
    }

    pub fn with_runtime(id: &'static str, source: SetupSource, runtime: Recorder) -> Self {
        let s = support::sandbox(id);
        ConfigTree::new()
            .global(serde_json::json!({"agents": {"auth": {"refresh": {"enabled": false}}}}))
            .write(&s, None);
        let api = RepoBuilder::new(&s, "api")
            .file(
                "Cargo.toml",
                "[package]\nname = \"api\"\nrust-version = \"1.94\"\n",
            )
            .file("rust-toolchain.toml", "[toolchain]\nchannel = \"1.94.0\"\n")
            .init()
            .path()
            .to_path_buf();
        let web = RepoBuilder::new(&s, "web")
            .file("package.json", "{\"engines\": {\"node\": \"22.x\"}}\n")
            .file(".nvmrc", "22\n")
            .init()
            .path()
            .to_path_buf();
        let env = support::env_snapshot(&s);
        let record = create(&env, "Payments", &[&api, &web], source)
            .unwrap()
            .record;
        Self {
            s,
            env,
            api,
            web,
            record,
            runtime: Arc::new(runtime),
        }
    }

    pub fn store(&self) -> ProjectStore {
        ProjectStore::from_env(&self.env).unwrap()
    }

    /// A session of this project, pinned for one invocation.
    pub fn session(&self) -> Session {
        let store = self.store();
        let git = GitEngine::with_env(self.env.clone());
        let binder = ProjectSessionBinder::new(&store, &git).with_env(&self.env);
        let owner = BindingAuthorizer::LocalOwner;
        let (membership, pin) = binder
            .membership_for_tab(self.record.metadata.id, None, None, &owner)
            .unwrap();
        let primary = pin.primary_binding().host_root.clone();
        let mut session = Session::open_or_workdir_fallback(
            primary.clone(),
            &StaticGitRootResolver::new(&primary),
            SessionOpenOptions {
                env: Some(self.env.clone()),
                project: Some(membership),
                ..Default::default()
            },
        )
        .unwrap();
        binder.pin_for_invocation(&mut session, &owner).unwrap();
        session
    }

    pub fn engines(&self) -> Engines {
        let runtime: Arc<dyn AgentRuntimeEngine> = self.runtime.clone();
        let auth = AuthPathResolver::at_home(self.s.home());
        let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
        let placeholder =
            Session::open_at_directory_root(self.s.work(), Default::default()).unwrap();
        Engines {
            runtime: runtime.clone(),
            container_runtime: None,
            sandbox_runtime: None,
            git_engine: Arc::new(GitEngine::with_env(self.env.clone())),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(AuthEngine::with_paths(
                auth,
                awman::data::fs::ApiPaths::from_env(&self.env).unwrap(),
            )),
            agent_engine: Arc::new(AgentEngine::new(overlay, runtime)),
            workflow_state_store: Arc::new(WorkflowStateStore::new(&placeholder)),
            credential_monitor: None,
            global_config: Arc::new(Default::default()),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        }
    }

    pub fn project_dir(&self) -> &Path {
        &self.record.dir
    }

    /// Every regular file below `root` (relative), excluding Git metadata.
    pub fn files(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        out.sort();
        out
    }

    pub async fn run_setup(
        &self,
        flags: ProjectSetupFlags,
        frontend: &mut Answers,
    ) -> ProjectSetupOutcome {
        ProjectSetupCommand::new(flags, self.engines(), self.session())
            .run_with_frontend(frontend)
            .await
            .unwrap()
    }
}

pub(super) fn create(
    env: &awman::data::config::EnvSnapshot,
    name: &str,
    repos: &[&Path],
    setup_source: SetupSource,
) -> Result<ProjectView, ProjectOpError> {
    let store = ProjectStore::from_env(env).unwrap();
    let git = GitEngine::with_env(env.clone());
    ProjectOperations::new(&store, &git, env, BindingAuthorizer::LocalOwner).create(&ProjectDraft {
        name: name.into(),
        repos: repos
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
}

#[test]
fn ready_refresh_in_project_owned_tab_selects_combined_repo_audit() {
    let w = World::new(
        "command::project::setup::ready_refresh_in_project_owned_tab_selects_combined_repo_audit",
        SetupSource::Project,
    );
    let bus = EventBus::new(32);
    let frontend = ApiDispatchFrontend::for_frontend(
        "ready",
        &["--refresh".into()],
        bus.sender(),
        FrontendKind::Cli,
    );
    let session = w.session();
    let mut engines = w.engines();
    engines.global_config = Arc::new(
        awman::data::config::effective::process_binding::ProcessBinding::from_config(
            &session.effective_config(),
        )
        .unwrap()
        .snapshot(&session.effective_config()),
    );
    let built = Dispatch::new(
        frontend,
        Arc::new(tokio::sync::RwLock::new(session)),
        engines,
    )
    .build_command(&["ready"])
    .unwrap();
    assert!(
        matches!(built, BuiltCommand::ProjectSetup(command) if command.flags().audit == Some(true))
    );
    w.s.finish();
}

#[test]
fn project_owned_creation_scaffolds_only_the_project_folder() {
    let w = World::new(
        "command::project::setup::project_owned_creation_scaffolds_only_the_project_folder",
        SetupSource::Project,
    );
    let dir = w.project_dir();
    assert!(dir.join("config.json").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.join("Dockerfile.dev")).unwrap(),
        awman::data::templates::project_dockerfile_dev(),
        "the existing template seeds the project Dockerfile"
    );
    for sub in [".awman", ".awman/agents", ".awman/workflows"] {
        assert!(dir.join(sub).is_dir(), "{sub}");
    }
    // Skill authoring creates the project skills folder lazily; creation
    // and setup never do.
    assert!(!dir.join(".awman/skills").exists());
    // Nothing was added to either bound repository.
    for repo in [&w.api, &w.web] {
        let files = World::files(repo);
        assert!(
            files
                .iter()
                .all(|f| !f.contains(".awman") && f != "Dockerfile.dev"),
            "{files:?}"
        );
    }
    // The single choice is persisted and selects the project folder for
    // every setup resource at once.
    assert_eq!(w.record.metadata.setup_source, SetupSource::Project);
    let session = w.session();
    let root = session.setup_root();
    assert!(root.is_project_owned());
    assert_eq!(root.path(), dir);
    assert_eq!(root.config_path(), dir.join("config.json"));
    assert_eq!(root.agents_dir(), dir.join(".awman/agents"));
    assert_eq!(root.workflows_dir(), dir.join(".awman/workflows"));
    assert_eq!(root.skills_dir(), dir.join(".awman/skills"));
    assert_eq!(
        session.definition_root(),
        dir,
        "agent definitions come from the project"
    );
}

#[test]
fn scaffolding_preserves_existing_files_and_rollback_removes_only_new_ones() {
    let s = support::sandbox(
        "command::project::setup::scaffolding_preserves_existing_files_and_rollback_removes_only_new_ones",
    );
    let dir = s.root().join("existing-project");
    std::fs::create_dir_all(dir.join(".awman/agents")).unwrap();
    std::fs::write(dir.join("Dockerfile.dev"), "FROM custom:1\nRUN keep-me\n").unwrap();
    std::fs::write(dir.join(".awman/agents/mine.toml"), "user file\n").unwrap();

    let report = scaffold_project_setup(&dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("Dockerfile.dev")).unwrap(),
        "FROM custom:1\nRUN keep-me\n",
        "an existing Dockerfile is never overwritten"
    );
    assert!(report.kept.contains(&dir.join("Dockerfile.dev")));
    assert!(report.kept.contains(&dir.join(".awman")));
    assert!(report.created.contains(&dir.join(".awman/workflows")));
    assert!(!report.created.contains(&dir.join("Dockerfile.dev")));

    // A failed creation removes exactly what this attempt created.
    rollback_project_setup(&report);
    assert!(dir.join("Dockerfile.dev").is_file());
    assert!(dir.join(".awman/agents/mine.toml").is_file());
    assert!(!dir.join(".awman/workflows").exists());
    assert!(!dir.join(".awman/skills").exists());

    // An existing project skills folder and its content are left intact.
    std::fs::create_dir_all(dir.join(".awman/skills/mine")).unwrap();
    std::fs::write(dir.join(".awman/skills/mine/SKILL.md"), "kept\n").unwrap();
    let report = scaffold_project_setup(&dir).unwrap();
    assert!(!report.created.contains(&dir.join(".awman/skills")));
    rollback_project_setup(&report);
    assert!(dir.join(".awman/skills/mine/SKILL.md").is_file());

    // A fresh folder: everything is created, and rollback leaves it empty.
    let fresh = s.root().join("fresh-project");
    std::fs::create_dir_all(&fresh).unwrap();
    let report = scaffold_project_setup(&fresh).unwrap();
    assert!(report.created.contains(&fresh.join("Dockerfile.dev")));
    assert!(!fresh.join(".awman/skills").exists());
    rollback_project_setup(&report);
    assert_eq!(std::fs::read_dir(&fresh).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn scaffolding_refuses_links_and_never_writes_through_them() {
    let s = support::sandbox(
        "command::project::setup::scaffolding_refuses_links_and_never_writes_through_them",
    );
    let outside = s.root().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let dir = s.root().join("linked-project");
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join(".awman")).unwrap();
    let error = scaffold_project_setup(&dir).unwrap_err();
    assert_eq!(error.code(), "project_setup_missing");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert!(
        !dir.join("Dockerfile.dev").exists(),
        "a failed attempt leaves nothing behind"
    );

    let linked_root = s.root().join("linked-root");
    std::os::unix::fs::symlink(&outside, &linked_root).unwrap();
    assert!(scaffold_project_setup(&linked_root).is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn requirements_report_the_selected_source_without_falling_back() {
    let s = support::sandbox(
        "command::project::setup::requirements_report_the_selected_source_without_falling_back",
    );
    let bare = RepoBuilder::new(&s, "bare").file("README.md", "x").init();
    let set_up = RepoBuilder::new(&s, "set-up")
        .file("Dockerfile.dev", "FROM x\n")
        .file(".awman/config.json", "{}")
        .file(".awman/Dockerfile.claude", "FROM y\n")
        .init();
    let agents = vec!["claude".to_string()];

    // Primary-repo source: a repo without setup is reported missing; a
    // sibling with complete setup never answers for it.
    let missing =
        inspect_setup_requirements(SetupSource::PrimaryRepo, Some(bare.path()), None, &agents);
    assert!(missing.missing_config && missing.missing_project_dockerfile);
    assert_eq!(missing.missing_agent_dockerfiles, agents);
    assert!(!missing.is_complete());
    let present =
        inspect_setup_requirements(SetupSource::PrimaryRepo, Some(set_up.path()), None, &agents);
    assert!(present.is_complete(), "{present:?}");

    // Project source before creation: the store writes config.json and
    // scaffolding the Dockerfile; repository setup is irrelevant.
    let not_yet = s.root().join("projects-x/new");
    let before = inspect_setup_requirements(
        SetupSource::Project,
        Some(set_up.path()),
        Some(&not_yet),
        &agents,
    );
    assert!(!before.missing_config);
    assert!(before.missing_project_dockerfile);

    // An existing project folder is inspected through its own config.json.
    let dir = s.root().join("project-folder");
    std::fs::create_dir_all(dir.join(".awman")).unwrap();
    std::fs::write(dir.join("config.json"), "{}").unwrap();
    std::fs::write(dir.join("Dockerfile.dev"), "FROM z\n").unwrap();
    let existing = inspect_setup_requirements(
        SetupSource::Project,
        Some(set_up.path()),
        Some(&dir),
        &agents,
    );
    assert!(!existing.missing_config && !existing.missing_project_dockerfile);
    assert_eq!(
        existing.missing_agent_dockerfiles, agents,
        "no sibling fallback"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn builds_use_the_project_folder_as_context_and_project_image_names() {
    let w = World::new(
        "command::project::setup::builds_use_the_project_folder_as_context_and_project_image_names",
        SetupSource::Project,
    );
    // A hand-maintained agent Dockerfile in the project folder: no download.
    let id8 = &w.record.metadata.id.to_string()[..8];
    let base = format!("awman-project-{}-{id8}:latest", w.record.dir_name);
    // Security review M7: a Dockerfile planted for no known agent definition
    // is never built.
    std::fs::write(
        w.project_dir().join(".awman/Dockerfile.planted"),
        "FROM scratch\nRUN echo planted-marker\n",
    )
    .unwrap();
    std::fs::write(
        w.project_dir().join(".awman/Dockerfile.claude"),
        format!("FROM {base}\nRUN echo agent\n"),
    )
    .unwrap();
    let mut frontend = Answers::default();
    let outcome = w
        .run_setup(
            ProjectSetupFlags {
                audit: Some(false),
                build: true,
                agent: Some("claude".into()),
            },
            &mut frontend,
        )
        .await;
    assert_eq!(outcome.audit, AuditOutcome::Declined);
    assert_eq!(
        frontend.audit_questions, 0,
        "an explicit --no-audit never asks"
    );
    assert!(
        w.runtime.launches.lock().unwrap().is_empty(),
        "no agent was launched"
    );
    let builds = w.runtime.builds.lock().unwrap().clone();
    let references: Vec<_> = builds.iter().map(|b| b.reference.clone()).collect();
    assert_eq!(
        references,
        [
            base.clone(),
            format!("awman-project-{}-{id8}-claude:latest", w.record.dir_name)
        ]
    );
    assert!(
        frontend
            .messages
            .iter()
            .any(|m| m.contains("Dockerfile.planted")),
        "the skipped recipe is reported: {:?}",
        frontend.messages
    );
    for build in &builds {
        assert_eq!(
            build.context,
            w.project_dir(),
            "the project folder is the only context"
        );
        assert!(build
            .setup_root
            .as_ref()
            .is_some_and(SetupRoot::is_project_owned));
        assert!(!build.context.starts_with(&w.api) && !build.context.starts_with(&w.web));
        // Every recipe is read once and built from a private copy of those
        // bytes (an agent's pinned to the base image), staged outside the
        // project folder and gone once the build finished.
        assert!(!build.dockerfile.starts_with(w.project_dir()));
        assert!(!build.dockerfile.exists());
    }
    assert_eq!(outcome.summary.image_build, StepStatus::Done);
}

mod work_items;
