//! `edit` and `new spec|workflow|skill|agent` against admitted project setup (WI 0118).
//!
//! Sandboxes are named `command::project::authoring::<test name>`.
//!
//! Every command runs through its production `Command` interface in a pinned
//! two-repository project (`api` primary, `web` sibling) with a recording
//! runtime. The runtime captures the one launch and refuses to start it, so
//! no agent ever runs: that is also how a "later failure after the seed" is
//! exercised. Admission failures are injected before the seed.
use super::launch_plan::{fixture, Fixture};
use awman::{
    command::{
        commands::{
            api_server::event_bus::EventBus,
            edit::{
                EditArtifactFlags, EditCommand, EditCommonFlags, EditSpecFlags, EditSubcommand,
            },
            new::{
                NewAgentFlags, NewCommand, NewInput, NewSkillFlags, NewSpecFlags, NewSubcommand,
                NewWorkflowFlags,
            },
            Command,
        },
        dispatch::Engines,
        error::CommandError,
    },
    data::{
        config::ConfigOverrides,
        fs::{ApiPaths, AuthPathResolver},
        project::ProjectLeaseStore,
        session::{AgentHandle, Session},
        worker::lease_images::LeaseImageBinding,
        WorkflowStateStore,
    },
    engine::{
        agent::AgentEngine,
        agent_runtime::{
            AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
            ReadyAgentOptions, ResolvedAgentOptions,
        },
        auth::AuthEngine,
        container::{options::ResolvedContainerOptions, runtime::ImageMetadata, BuildRequest},
        error::EngineError,
        git::GitEngine,
        overlay::OverlayEngine,
    },
    frontend::api::command_frontend::ApiDispatchFrontend,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

const CAPTURED: &str = "captured authoring launch";

/// One captured launch: the resolved options and whether each watched path
/// existed at the moment the runtime was asked to build the container.
struct Launch {
    options: ResolvedContainerOptions,
    existed: Vec<(PathBuf, bool)>,
}

struct Runtime {
    caps: Capabilities,
    watch: Mutex<Vec<PathBuf>>,
    launches: Mutex<Vec<Launch>>,
    image_calls: AtomicUsize,
    change_seed: Mutex<Option<PathBuf>>,
}
impl Runtime {
    fn new(project_mounts: bool) -> Arc<Self> {
        Arc::new(Self {
            caps: Capabilities {
                arbitrary_host_mounts: project_mounts,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            watch: Default::default(),
            launches: Default::default(),
            image_calls: AtomicUsize::new(0),
            change_seed: Default::default(),
        })
    }
    fn watch(&self, path: PathBuf) {
        self.watch.lock().unwrap().push(path);
    }
    fn count(&self) -> usize {
        self.launches.lock().unwrap().len()
    }
}
impl AgentRuntimeEngine for Runtime {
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
    fn runtime_name(&self) -> &'static str {
        "recording"
    }
    fn display_name(&self) -> &'static str {
        "recording"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        true
    }
    fn ready_agent(
        &self,
        _: &str,
        _: ReadyAgentOptions,
        _: &mut dyn awman::data::message::UserMessageSink,
    ) -> Result<(), EngineError> {
        panic!("unexpected ready")
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        self.image_calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn inspect_image(&self, _: &str) -> Result<Option<ImageMetadata>, EngineError> {
        self.image_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(ImageMetadata {
            id: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: None,
            tags: vec![],
            labels: Default::default(),
            size_bytes: 0,
        }))
    }
    fn build_image(&self, _: &BuildRequest, _: &mut dyn FnMut(&str)) -> Result<(), EngineError> {
        panic!("unexpected build")
    }
    fn build(&self, options: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
        let ResolvedAgentOptions::Container(options) = options else {
            panic!("unexpected sandbox")
        };
        let existed = self
            .watch
            .lock()
            .unwrap()
            .iter()
            .map(|p| (p.clone(), p.exists()))
            .collect();
        self.launches.lock().unwrap().push(Launch {
            options: *options,
            existed,
        });
        if let Some(path) = self.change_seed.lock().unwrap().as_ref() {
            std::fs::write(path, "user changed this seed\n").unwrap();
        }
        Err(EngineError::Other(CAPTURED.into()))
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
        unreachable!()
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}

fn engines(s: &awman_test_support::TestSandbox, session: &Session, rt: Arc<Runtime>) -> Engines {
    let env = session.env().clone();
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
    Engines {
        runtime: rt.clone(),
        // Only `require_container_runtime` reads this handle; every launch
        // goes through the recording `runtime`.
        container_runtime: Some(awman::engine::container::ContainerRuntime::docker_handle(
            env.clone(),
        )),
        sandbox_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth,
            ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, rt)),
        workflow_state_store: Arc::new(WorkflowStateStore::new(session)),
        credential_monitor: None,
        global_config: Arc::new(
            awman::data::config::effective::process_binding::ProcessBinding::from_config(
                &session.effective_config(),
            )
            .unwrap()
            .snapshot(&session.effective_config()),
        ),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    }
}

fn frontend(command: &str) -> Box<ApiDispatchFrontend> {
    let bus = EventBus::new(1024);
    Box::new(ApiDispatchFrontend::new(command, &[], bus.sender()))
}

/// A project-tab invocation: codex as the agent, images pinned, no refresh.
fn project(s: &awman_test_support::TestSandbox, owned: bool) -> Fixture {
    let mut f = project_default_items(s, owned);
    if owned {
        // These authoring cases explicitly choose project-owned work items;
        // an unset directory now inherits the primary repository.
        f.session
            .add_overrides(ConfigOverrides::new(vec![(
                "workItems.dir".into(),
                serde_json::json!(f.pin.setup_root.path().join("aspec/work-items")),
            )]))
            .unwrap();
    }
    f
}

fn project_default_items(s: &awman_test_support::TestSandbox, owned: bool) -> Fixture {
    let mut f = fixture(s, owned, false);
    f.session
        .add_overrides(ConfigOverrides::new(vec![
            (
                "agents.auth.refresh.enabled".into(),
                serde_json::json!(false),
            ),
            ("agents.default".into(), serde_json::json!("codex")),
        ]))
        .unwrap();
    f.session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
    });
    f
}

fn setup_root(f: &Fixture) -> PathBuf {
    f.pin.setup_root.path().to_path_buf()
}
fn primary(f: &Fixture) -> PathBuf {
    f.pin.bindings[0].host_root.clone()
}
fn sibling(f: &Fixture) -> PathBuf {
    f.pin.bindings[1].host_root.clone()
}

/// Every regular file under `root` (outside `.git`) with its bytes.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(&path, out);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

/// The files under the project-owned setup folder that are authoring
/// output (not the record, approvals or the fixture's Dockerfiles).
fn authored(root: &Path) -> Vec<PathBuf> {
    tree(root)
        .into_keys()
        .filter(|p| {
            let rel = p.strip_prefix(root).unwrap();
            rel.starts_with(".awman/workflows")
                || rel.starts_with(".awman/skills")
                || rel.starts_with(".awman/agents")
                || rel.starts_with("aspec")
        })
        .filter(|p| !p.ends_with("0000-template.md"))
        .collect()
}

fn input(title: &str) -> NewInput {
    NewInput {
        title: Some(title.into()),
        summary: Some("Describe the release steps".into()),
    }
}

fn project_skill() -> NewSubcommand {
    NewSubcommand::Skill(NewSkillFlags {
        project: true,
        input: input("release-skill"),
        ..Default::default()
    })
}

/// Change the source by a hand edit while an authoring question is open.
struct ChangeSetupDuringQuestion(PathBuf);
impl awman::data::message::UserMessageSink for ChangeSetupDuringQuestion {
    fn write_message(&mut self, _: awman::data::message::UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl awman::command::commands::mount_scope::MountScopeFrontend for ChangeSetupDuringQuestion {
    fn ask_mount_scope(
        &mut self,
        _: &Path,
        _: &Path,
    ) -> Result<awman::command::commands::mount_scope::MountScopeDecision, CommandError> {
        panic!("named project scope is already admitted")
    }
}
impl awman::command::commands::agent_setup::HasAgentFrontend for ChangeSetupDuringQuestion {
    fn container_frontend(
        &mut self,
    ) -> Box<dyn awman::engine::agent_runtime::frontend::AgentFrontend> {
        panic!("no agent preparation after the setup changes")
    }
    fn container_frontend_for_pty(
        &mut self,
    ) -> Box<dyn awman::engine::agent_runtime::frontend::AgentFrontend> {
        panic!("no agent start after the setup changes")
    }
}
impl awman::command::commands::agent_trust::AgentTrustFrontend for ChangeSetupDuringQuestion {}
impl awman::command::commands::agent_setup::AgentLaunchFrontend for ChangeSetupDuringQuestion {
    fn set_pty_active(&mut self, _: bool) {
        panic!("no terminal after the setup changes")
    }
    fn automation_host(
        &self,
    ) -> Result<awman::command::automation::launch::AutomationHosting, CommandError> {
        Ok(awman::command::automation::launch::AutomationHosting::Foreground)
    }
}
impl awman::command::launch::LaunchReports for ChangeSetupDuringQuestion {}
impl awman::command::work_item::spec_service::NewSpecFrontend for ChangeSetupDuringQuestion {}
impl awman::command::commands::new::NewCommandFrontend for ChangeSetupDuringQuestion {
    fn ask_skill_summary(&mut self) -> Result<String, CommandError> {
        let mut doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&self.0).unwrap()).unwrap();
        doc["project"]["setupSource"] = "primaryRepo".into();
        std::fs::write(&self.0, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
        Ok("Project review conventions".into())
    }
}

#[tokio::test]
async fn explicit_project_skill_rechecks_setup_after_authoring_questions() {
    use awman::data::project::ProjectStore;
    let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_rechecks_setup_after_authoring_questions");
    let f = project(&s, true);
    let root = setup_root(&f);
    let record = ProjectStore::from_env(&f.env)
        .unwrap()
        .find(f.pin.project_id)
        .unwrap();
    let before = (tree(&primary(&f)), tree(&sibling(&f)));
    let rt = Runtime::new(true);
    let error = NewCommand::new(
        NewSubcommand::Skill(NewSkillFlags {
            project: true,
            input: NewInput {
                title: Some("release-skill".into()),
                summary: None,
            },
            ..Default::default()
        }),
        Default::default(),
        engines(&s, &f.session, rt.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(ChangeSetupDuringQuestion(record.config_path)))
    .await
    .unwrap_err();
    assert!(
        matches!(
            error,
            CommandError::ProjectNeedsApproval { .. }
                | CommandError::ProjectRevisionConflict { .. }
        ),
        "{error}"
    );
    assert_eq!(rt.count(), 0);
    assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
    assert!(!root.join(".awman/skills").exists());
    assert_eq!((tree(&primary(&f)), tree(&sibling(&f))), before);
}

#[tokio::test]
async fn explicit_project_skill_dispatch_keeps_the_boolean_scope() {
    use awman::command::dispatch::catalogue::FrontendKind;
    use awman::command::dispatch::{BuiltCommand, Dispatch};
    let s = crate::support::sandbox(
        "command::project::authoring::explicit_project_skill_dispatch_keeps_the_boolean_scope",
    );
    let f = project(&s, true);
    for kind in [FrontendKind::Cli, FrontendKind::Tui] {
        let rt = Runtime::new(true);
        let e = engines(&s, &f.session, rt.clone());
        let bus = EventBus::new(64);
        let front = ApiDispatchFrontend::for_frontend(
            "new skill",
            &[
                "--project".into(),
                "--title".into(),
                "Review changes".into(),
                "--prompt".into(),
                "Review conventions".into(),
            ],
            bus.sender(),
            kind,
        );
        let dispatch = Dispatch::new(
            front,
            Arc::new(tokio::sync::RwLock::new(f.session.clone())),
            e,
        );
        let BuiltCommand::New(command) = dispatch.build_command(&["new", "skill"]).unwrap() else {
            panic!("new command");
        };
        let NewSubcommand::Skill(flags) = command.subcommand() else {
            panic!("skill command");
        };
        assert!(flags.project);
        assert!(!flags.global);
        assert_eq!(flags.input.title.as_deref(), Some("Review changes"));
        assert_eq!(flags.input.summary.as_deref(), Some("Review conventions"));
        assert_eq!(rt.count(), 0);
        assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn explicit_project_skill_typed_conflicts_have_no_side_effects() {
    let s = crate::support::sandbox(
        "command::project::authoring::explicit_project_skill_typed_conflicts_have_no_side_effects",
    );
    let f = project(&s, true);
    let before = tree(&setup_root(&f));
    for conflicting in [
        NewSkillFlags {
            global: true,
            ..Default::default()
        },
        NewSkillFlags {
            pull: Some("github.com/obra/superpowers".into()),
            ..Default::default()
        },
        NewSkillFlags {
            pull_all: true,
            ..Default::default()
        },
        NewSkillFlags {
            subdir: Some("skills".into()),
            ..Default::default()
        },
    ] {
        let rt = Runtime::new(true);
        let error = NewCommand::new(
            NewSubcommand::Skill(NewSkillFlags {
                project: true,
                ..conflicting
            }),
            Default::default(),
            engines(&s, &f.session, rt.clone()),
            f.session.clone(),
        )
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
        assert!(
            matches!(error, CommandError::MutuallyExclusive { .. }),
            "{error}"
        );
        assert_eq!(rt.count(), 0);
        assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tree(&setup_root(&f)), before);
    }
}

#[tokio::test]
async fn explicit_project_skill_rejects_other_scopes_before_questions_or_preparation() {
    use awman::data::session::SessionOpenOptions;
    let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_rejects_other_scopes_before_questions_or_preparation");
    let f = project(&s, false);
    let default = Session::open_at_git_root(
        primary(&f),
        primary(&f),
        SessionOpenOptions {
            env: Some(f.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    for session in [default, f.session.clone()] {
        let before = (
            tree(&setup_root(&f)),
            tree(&primary(&f)),
            tree(&sibling(&f)),
            tree(&s.awman_home()),
        );
        let rt = Runtime::new(true);
        let error = NewCommand::new(
            NewSubcommand::Skill(NewSkillFlags {
                project: true,
                ..Default::default()
            }),
            Default::default(),
            engines(&s, &session, rt.clone()),
            session.clone(),
        )
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("project-owned settings"), "{text}");
        assert!(
            text.contains("omit --project") || text.contains("Omit --project"),
            "{text}"
        );
        if session.project().is_some() {
            assert!(text.contains(&primary(&f).display().to_string()), "{text}");
            assert!(text.contains("primary repository"), "{text}");
        } else {
            assert!(text.contains("current named project"), "{text}");
            assert!(text.contains("open such a project"), "{text}");
        }
        assert_eq!(rt.count(), 0);
        assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
        assert!(!setup_root(&f).join(".awman/skills").exists());
        assert_eq!(
            (
                tree(&setup_root(&f)),
                tree(&primary(&f)),
                tree(&sibling(&f)),
                tree(&s.awman_home())
            ),
            before
        );
    }
}

#[tokio::test]
async fn explicit_project_skill_membership_without_a_pin_never_falls_back() {
    use awman::data::session::SessionOpenOptions;
    let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_membership_without_a_pin_never_falls_back");
    let f = project(&s, true);
    let mut session = Session::open_at_git_root(
        primary(&f),
        primary(&f),
        SessionOpenOptions {
            env: Some(f.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_project_membership(f.pin.membership()).unwrap();
    let before = (tree(&setup_root(&f)), tree(&primary(&f)));
    let rt = Runtime::new(true);
    let error = NewCommand::new(
        project_skill(),
        headless(),
        engines(&s, &session, rt.clone()),
        session,
    )
    .run_with_frontend(frontend("new"))
    .await
    .unwrap_err();
    assert!(matches!(error, CommandError::ProjectPlanMissing), "{error}");
    assert_eq!(rt.count(), 0);
    assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
    assert_eq!((tree(&setup_root(&f)), tree(&primary(&f))), before);
}

#[cfg(not(windows))]
#[tokio::test]
async fn explicit_project_skill_lazily_authors_writable_setup_and_preserves_changed_content() {
    for change_seed in [false, true] {
        let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_lazily_authors_writable_setup_and_preserves_changed_content");
        let f = project(&s, true);
        let root = setup_root(&f);
        let skills = root.join(".awman/skills");
        // Authoring must work without prior setup scaffolding.
        if skills.exists() {
            std::fs::remove_dir_all(&skills).unwrap();
        }
        let (host, guest) = owned_destination(&root, "skill");
        let before = (
            tree(&primary(&f)),
            tree(&sibling(&f)),
            tree(&s.awman_home().join("skills")),
        );
        let rt = Runtime::new(true);
        rt.watch(host.clone());
        if change_seed {
            *rt.change_seed.lock().unwrap() = Some(host.clone());
        }
        let error = NewCommand::new(
            project_skill(),
            headless(),
            engines(&s, &f.session, rt.clone()),
            f.session.clone(),
        )
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
        assert!(error.to_string().contains(CAPTURED), "{error}");
        let launches = rt.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        let launch = &launches[0];
        assert_eq!(launch.existed, vec![(host.clone(), true)]);
        assert!(launch_text(launch).contains(guest));
        assert_project_mounts(launch);
        if change_seed {
            assert_eq!(
                std::fs::read_to_string(&host).unwrap(),
                "user changed this seed\n"
            );
        } else {
            assert!(!host.exists());
            assert!(!skills.exists(), "unused lazy directories are rolled back");
        }
        assert_eq!(
            (
                tree(&primary(&f)),
                tree(&sibling(&f)),
                tree(&s.awman_home().join("skills"))
            ),
            before
        );
    }
}

#[tokio::test]
async fn explicit_project_skill_refuses_existing_names_and_read_only_workspace() {
    for read_only in [false, true] {
        let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_refuses_existing_names_and_read_only_workspace");
        let f = project(&s, true);
        let root = setup_root(&f);
        let (host, _) = owned_destination(&root, "skill");
        if !read_only {
            write(&host, "existing user content\n");
        }
        let before = tree(&root);
        let rt = Runtime::new(true);
        let mut e = engines(&s, &f.session, rt.clone());
        if read_only {
            e.agent_engine = Arc::new(
                AgentEngine::new(e.overlay_engine.clone(), rt.clone())
                    .with_read_only_workspace(true),
            );
        }
        let error = NewCommand::new(project_skill(), headless(), e, f.session.clone())
            .run_with_frontend(frontend("new"))
            .await
            .unwrap_err();
        if read_only {
            assert!(
                matches!(error, CommandError::AuthoringWorkspaceReadOnly { .. }),
                "{error}"
            );
        } else {
            assert!(matches!(error, CommandError::SeedExists { .. }), "{error}");
        }
        assert_eq!(rt.count(), 0);
        assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tree(&root), before);
    }
}

#[tokio::test]
async fn explicit_project_skill_refuses_stale_pin_and_changed_setup_before_writing() {
    use awman::data::project::{ProjectStore, SetupSource};
    for change_setup in [false, true] {
        let s = crate::support::sandbox("command::project::authoring::explicit_project_skill_refuses_stale_pin_and_changed_setup_before_writing");
        let f = project(&s, true);
        let store = ProjectStore::from_env(&f.env).unwrap();
        if change_setup {
            store
                .update_metadata(f.pin.project_id, &f.pin.config_revision, &mut |m| {
                    m.setup_source = SetupSource::PrimaryRepo;
                    Ok(())
                })
                .unwrap();
        } else {
            store
                .update_settings(f.pin.project_id, &f.pin.config_revision, &mut |doc| {
                    doc["agents"]["stuckTimeout"] = "10m".into();
                    Ok(())
                })
                .unwrap();
        }
        let before = (
            tree(&setup_root(&f)),
            tree(&primary(&f)),
            tree(&sibling(&f)),
        );
        let rt = Runtime::new(true);
        let error = NewCommand::new(
            project_skill(),
            headless(),
            engines(&s, &f.session, rt.clone()),
            f.session.clone(),
        )
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                CommandError::ProjectRevisionConflict { .. }
                    | CommandError::ProjectNeedsApproval { .. }
            ),
            "{error}"
        );
        assert_eq!(rt.count(), 0);
        assert_eq!(rt.image_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            (
                tree(&setup_root(&f)),
                tree(&primary(&f)),
                tree(&sibling(&f))
            ),
            before
        );
    }
}

#[tokio::test]
async fn explicit_project_skill_cancellation_removes_an_unused_seed() {
    let s = crate::support::sandbox(
        "command::project::authoring::explicit_project_skill_cancellation_removes_an_unused_seed",
    );
    let f = project(&s, true);
    let root = setup_root(&f);
    let skills = root.join(".awman/skills");
    if skills.exists() {
        std::fs::remove_dir_all(&skills).unwrap();
    }
    let before = tree(&root);
    let rt = Runtime::new(true);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    NewCommand::new(
        project_skill(),
        headless(),
        engines(&s, &f.session, rt.clone()),
        f.session.clone(),
    )
    .with_cancellation(cancel)
    .run_with_frontend(frontend("new"))
    .await
    .unwrap_err();
    assert_eq!(rt.count(), 0);
    assert!(!skills.exists());
    assert_eq!(tree(&root), before);
}

const KINDS: [&str; 4] = ["spec", "workflow", "skill", "agent"];

fn headless() -> awman::command::project::authoring::AuthoringModes {
    awman::command::project::authoring::AuthoringModes {
        non_interactive: true,
        ..Default::default()
    }
}

fn new_command(kind: &str) -> NewSubcommand {
    match kind {
        "spec" => NewSubcommand::Spec(NewSpecFlags {
            input: input("Release notes"),
            ..Default::default()
        }),
        "workflow" => NewSubcommand::Workflow(NewWorkflowFlags {
            input: input("release-flow"),
            format: "toml".into(),
            ..Default::default()
        }),
        "skill" => NewSubcommand::Skill(NewSkillFlags {
            input: input("release-skill"),
            ..Default::default()
        }),
        "agent" => NewSubcommand::Agent(NewAgentFlags {
            input: input("unused"),
            name: "release-bot".into(),
            ..Default::default()
        }),
        _ => unreachable!(),
    }
}

/// `(host path the seed is written to, guest path the agent opens)` in a
/// project-owned setup folder.
fn owned_destination(root: &Path, kind: &str) -> (PathBuf, &'static str) {
    match kind {
        "spec" => (
            root.join("aspec/work-items/0001-release-notes.md"),
            "/awman/project/aspec/work-items/0001-release-notes.md",
        ),
        "workflow" => (
            root.join(".awman/workflows/release-flow.toml"),
            "/awman/project/.awman/workflows/release-flow.toml",
        ),
        "skill" => (
            root.join(".awman/skills/release-skill/SKILL.md"),
            "/awman/project/.awman/skills/release-skill/SKILL.md",
        ),
        "agent" => (
            root.join(".awman/agents/release-bot.toml"),
            "/awman/project/.awman/agents/release-bot.toml",
        ),
        _ => unreachable!(),
    }
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

const TEMPLATE: &str = "# Work Item: {{kind}}\n\nTitle: x\n\n## Summary\n- summary\n";

#[tokio::test]
async fn project_owned_setup_creates_and_edits_default_primary_work_items() {
    let s = crate::support::sandbox("command::project::authoring::project_owned_setup_creates_and_edits_default_primary_work_items");
    let f = project_default_items(&s, true);
    write(
        &primary(&f).join("aspec/work-items/0000-template.md"),
        TEMPLATE,
    );
    let destination = primary(&f).join("aspec/work-items/0001-release-notes.md");
    let rt = Runtime::new(true);
    rt.watch(destination.clone());
    let error = NewCommand::new(
        new_command("spec"),
        headless(),
        engines(&s, &f.session, rt.clone()),
        f.session.clone(),
    )
    .run_with_frontend(frontend("new"))
    .await
    .unwrap_err();
    assert!(error.to_string().contains(CAPTURED), "{error}");
    {
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().unwrap();
        assert_eq!(launch.existed, [(destination.clone(), true)]);
        assert!(launch_text(launch)
            .contains("/workspace/repos/api/aspec/work-items/0001-release-notes.md"));
    }
    write(&destination, "# Existing item\n");
    let error = EditCommand::new(
        EditSubcommand::Spec(EditSpecFlags {
            common: edit_flags("repo:api:local:1"),
        }),
        engines(&s, &f.session, rt.clone()),
        f.session.clone(),
    )
    .run_with_frontend(frontend("edit"))
    .await
    .unwrap_err();
    assert!(error.to_string().contains(CAPTURED), "{error}");
    let launches = rt.launches.lock().unwrap();
    assert_eq!(launches.len(), 2);
    assert!(launch_text(&launches[1])
        .contains("/workspace/repos/api/aspec/work-items/0001-release-notes.md"));
    assert!(!setup_root(&f).join("aspec/work-items").exists());
}

fn launch_text(launch: &Launch) -> String {
    format!("{:?}", launch.options)
}

fn assert_project_mounts(launch: &Launch) {
    let setup = launch
        .options
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/awman/project"))
        .expect("project setup mounted");
    assert_eq!(
        setup.permission,
        awman::data::config::overlays::OverlayPermission::ReadWrite
    );
    assert!(!launch
        .options
        .overlays
        .iter()
        .any(|m| m.container_path == Path::new("/workspace")));
}

#[cfg(not(windows))]
#[tokio::test]
async fn new_in_a_project_tab_seeds_only_the_project_setup_after_admission() {
    for kind in KINDS {
        let s = crate::support::sandbox(
            "command::project::authoring::new_in_a_project_tab_seeds_only_the_project_setup_after_admission",
        );
        let f = project(&s, true);
        let root = setup_root(&f);
        write(&root.join("aspec/work-items/0000-template.md"), TEMPLATE);
        // Competing artifacts in both bound repositories.
        write(
            &primary(&f).join("aspec/workflows/release-flow.toml"),
            "title = 'repo'\n",
        );
        write(
            &sibling(&f).join(".claude/skills/release-skill/SKILL.md"),
            "sibling\n",
        );
        let before = (tree(&primary(&f)), tree(&sibling(&f)));
        let (host, guest) = owned_destination(&root, kind);
        let rt = Runtime::new(true);
        rt.watch(host.clone());
        let e = engines(&s, &f.session, rt.clone());
        let error = NewCommand::new(new_command(kind), headless(), e, f.session.clone())
            .run_with_frontend(frontend("new"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(CAPTURED), "{kind}: {error}");
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().expect("one admitted launch");
        assert_eq!(
            launch.existed,
            vec![(host.clone(), true)],
            "{kind}: the seed exists in the setup folder when the agent launches"
        );
        let text = launch_text(launch);
        assert!(text.contains(guest), "{kind}: {guest} not in {text}");
        assert!(!text.contains("/workspace/aspec"), "{kind}: {text}");
        assert_project_mounts(launch);
        // The agent never ran: the unchanged seed is gone, nothing else moved.
        assert!(!host.exists(), "{kind}: unused seed kept");
        assert!(authored(&root).is_empty(), "{kind}: {:?}", authored(&root));
        assert_eq!((tree(&primary(&f)), tree(&sibling(&f))), before, "{kind}");
    }
}

#[tokio::test]
async fn new_with_a_primary_repo_setup_authors_the_primary_never_the_sibling() {
    for kind in ["workflow", "skill", "agent"] {
        let s = crate::support::sandbox(
            "command::project::authoring::new_with_a_primary_repo_setup_authors_the_primary_never_the_sibling",
        );
        let f = project(&s, false);
        let (host, guest) = match kind {
            "workflow" => (
                primary(&f).join("aspec/workflows/release-flow.toml"),
                "/workspace/repos/api/aspec/workflows/release-flow.toml",
            ),
            // WI 0160: the launched agent's (codex) first declared setup folder.
            "skill" => (
                primary(&f).join(".codex/skills/release-skill/SKILL.md"),
                "/workspace/repos/api/.codex/skills/release-skill/SKILL.md",
            ),
            _ => (
                primary(&f).join(".awman/agents/release-bot.toml"),
                "/workspace/repos/api/.awman/agents/release-bot.toml",
            ),
        };
        let sibling_before = tree(&sibling(&f));
        let rt = Runtime::new(true);
        rt.watch(host.clone());
        let e = engines(&s, &f.session, rt.clone());
        let error = NewCommand::new(new_command(kind), headless(), e, f.session.clone())
            .run_with_frontend(frontend("new"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(CAPTURED), "{kind}: {error}");
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().unwrap();
        assert_eq!(launch.existed, vec![(host.clone(), true)], "{kind}");
        assert!(launch_text(launch).contains(guest), "{kind}");
        assert!(!host.exists(), "{kind}: unused seed kept");
        assert_eq!(tree(&sibling(&f)), sibling_before, "{kind}");
    }
}

/// Inject one admission failure; `new <kind>` must fail before its seed.
async fn assert_refused_before_seed(
    kind: &str,
    name: &'static str,
    owned: bool,
    rt: Arc<Runtime>,
    inject: impl FnOnce(&Fixture),
    expect: &str,
) {
    let s = crate::support::sandbox(name);
    let f = project(&s, owned);
    let root = setup_root(&f);
    write(&root.join("aspec/work-items/0000-template.md"), TEMPLATE);
    write(
        &primary(&f).join("aspec/work-items/0000-template.md"),
        TEMPLATE,
    );
    let before = (tree(&root), tree(&primary(&f)), tree(&sibling(&f)));
    let context = s.awman_home().join("context");
    let context_before = tree(&context);
    inject(&f);
    let e = engines(&s, &f.session, rt.clone());
    let error = NewCommand::new(new_command(kind), headless(), e, f.session.clone())
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains(expect),
        "{kind}: expected {expect:?}, got {error}"
    );
    assert_eq!(rt.count(), 0, "{kind}: nothing may launch");
    let after = (tree(&root), tree(&primary(&f)), tree(&sibling(&f)));
    assert_eq!(after.0, before.0, "{kind}: setup folder changed");
    assert_eq!(after.1, before.1, "{kind}: primary changed");
    if sibling(&f).exists() {
        assert_eq!(after.2, before.2, "{kind}: sibling changed");
    }
    // No remote/staged draft either.
    let drafts: Vec<_> = tree(&context)
        .into_keys()
        .filter(|p| !context_before.contains_key(p))
        .filter(|p| p.components().any(|c| c.as_os_str() == "scratch"))
        .collect();
    assert!(drafts.is_empty(), "{kind}: drafts {drafts:?}");
}

#[tokio::test]
async fn runtime_without_project_mounts_refuses_before_any_seed() {
    for kind in KINDS {
        assert_refused_before_seed(
            kind,
            "command::project::authoring::runtime_without_project_mounts_refuses_before_any_seed",
            true,
            Runtime::new(false),
            |_| {},
            "recording",
        )
        .await;
    }
}

#[tokio::test]
async fn an_unavailable_sibling_binding_refuses_before_any_seed() {
    for kind in KINDS {
        assert_refused_before_seed(
            kind,
            "command::project::authoring::an_unavailable_sibling_binding_refuses_before_any_seed",
            true,
            Runtime::new(true),
            |f| std::fs::remove_dir_all(sibling(f)).unwrap(),
            "web",
        )
        .await;
    }
}

#[tokio::test]
async fn a_project_lifecycle_lock_refuses_before_any_seed() {
    for kind in KINDS {
        let held: Arc<Mutex<Option<std::fs::File>>> = Default::default();
        let keep = held.clone();
        assert_refused_before_seed(
            kind,
            "command::project::authoring::a_project_lifecycle_lock_refuses_before_any_seed",
            true,
            Runtime::new(true),
            move |f| {
                // A deletion in progress holds the lifecycle lock exclusively.
                let lock = ProjectLeaseStore::from_env(&f.env)
                    .unwrap()
                    .acquire_delete(f.pin.project_id)
                    .unwrap();
                *keep.lock().unwrap() = Some(lock);
            },
            "in use",
        )
        .await;
        drop(held);
    }
}

#[tokio::test]
async fn a_pending_custom_agent_is_refused_before_any_seed() {
    for kind in KINDS {
        let s = crate::support::sandbox(
            "command::project::authoring::a_pending_custom_agent_is_refused_before_any_seed",
        );
        let mut f = project(&s, true);
        let root = setup_root(&f);
        write(&root.join("aspec/work-items/0000-template.md"), TEMPLATE);
        write(
            &root.join(".awman/agents/reviewer.toml"),
            awman::command::commands::new::agent::EXAMPLE_CRUSH,
        );
        f.session
            .add_overrides(ConfigOverrides::new(vec![(
                "agents.default".into(),
                serde_json::json!("reviewer"),
            )]))
            .unwrap();
        let before = tree(&root);
        let rt = Runtime::new(true);
        let e = engines(&s, &f.session, rt.clone());
        let error = NewCommand::new(new_command(kind), headless(), e, f.session.clone())
            .run_with_frontend(frontend("new"))
            .await
            .unwrap_err();
        assert_eq!(rt.count(), 0, "{kind}: {error}");
        assert_eq!(tree(&root), before, "{kind}: {error}");
    }
}

fn edit_flags(reference: &str) -> EditCommonFlags {
    EditCommonFlags {
        reference: reference.into(),
        headless: true,
        prompt: Some("tighten the wording".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn edit_from_a_project_tab_opens_the_setup_copy_never_a_bound_repository() {
    let s = crate::support::sandbox(
        "command::project::authoring::edit_from_a_project_tab_opens_the_setup_copy_never_a_bound_repository",
    );
    let f = project(&s, true);
    let root = setup_root(&f);
    write(
        &root.join(".awman/workflows/release.toml"),
        "title = 'project'\n[[steps]]\nname = 'a'\nprompt = 'b'\n",
    );
    write(
        &root.join(".awman/skills/notes/SKILL.md"),
        "---\nname: notes\ndescription: project notes\n---\n# Notes\n",
    );
    write(
        &root.join("aspec/work-items/0001-release.md"),
        "# Release\n\nbody\n",
    );
    // Same names in both bound repositories must not shadow the setup copy.
    for repo in [primary(&f), sibling(&f)] {
        write(
            &repo.join("aspec/workflows/release.toml"),
            "title = 'repo'\n",
        );
        write(
            &repo.join(".claude/skills/notes/SKILL.md"),
            "---\nname: notes\ndescription: repo\n---\n",
        );
    }
    let before = (tree(&root), tree(&primary(&f)), tree(&sibling(&f)));
    let cases = [
        (
            EditSubcommand::Workflow(EditArtifactFlags {
                common: edit_flags("release"),
                global: false,
            }),
            "/awman/project/.awman/workflows/release.toml",
        ),
        (
            EditSubcommand::Skill(EditArtifactFlags {
                common: edit_flags("notes"),
                global: false,
            }),
            "/awman/project/.awman/skills/notes/SKILL.md",
        ),
        (
            EditSubcommand::Spec(EditSpecFlags {
                common: edit_flags("1"),
            }),
            "/awman/project/aspec/work-items/0001-release.md",
        ),
    ];
    for (sub, guest) in cases {
        let rt = Runtime::new(true);
        let e = engines(&s, &f.session, rt.clone());
        let error = EditCommand::new(sub, e, f.session.clone())
            .run_with_frontend(frontend("edit"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(CAPTURED), "{guest}: {error}");
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().unwrap();
        let text = launch_text(launch);
        assert!(text.contains(guest), "{guest} not in {text}");
        assert!(!text.contains("/workspace/aspec"), "{text}");
        assert!(!text.contains("/workspace/.claude"), "{text}");
        assert_project_mounts(launch);
    }
    assert_eq!(
        (tree(&root), tree(&primary(&f)), tree(&sibling(&f))),
        before
    );
}

#[tokio::test]
async fn edit_refuses_a_sibling_repository_path_before_launch() {
    let s = crate::support::sandbox(
        "command::project::authoring::edit_refuses_a_sibling_repository_path_before_launch",
    );
    let f = project(&s, false);
    let sibling_skill = sibling(&f).join(".claude/skills/notes");
    write(
        &sibling_skill.join("SKILL.md"),
        "---\nname: notes\ndescription: sibling\n---\n",
    );
    let before = tree(&sibling(&f));
    let rt = Runtime::new(true);
    let e = engines(&s, &f.session, rt.clone());
    let error = EditCommand::new(
        EditSubcommand::Skill(EditArtifactFlags {
            common: edit_flags(&sibling_skill.display().to_string()),
            global: false,
        }),
        e,
        f.session.clone(),
    )
    .run_with_frontend(frontend("edit"))
    .await
    .unwrap_err();
    assert!(
        matches!(error, CommandError::Edit(_)),
        "outside the setup source: {error}"
    );
    assert_eq!(rt.count(), 0);
    assert_eq!(tree(&sibling(&f)), before);
}

#[tokio::test]
async fn edit_with_a_primary_repo_setup_opens_the_primary_guest_path() {
    let s = crate::support::sandbox(
        "command::project::authoring::edit_with_a_primary_repo_setup_opens_the_primary_guest_path",
    );
    let f = project(&s, false);
    // WI 0160: codex's setup source is its first declared folder.
    write(
        &primary(&f).join(".codex/skills/notes/SKILL.md"),
        "---\nname: notes\ndescription: primary\n---\n",
    );
    let rt = Runtime::new(true);
    let e = engines(&s, &f.session, rt.clone());
    let error = EditCommand::new(
        EditSubcommand::Skill(EditArtifactFlags {
            common: edit_flags("notes"),
            global: false,
        }),
        e,
        f.session.clone(),
    )
    .run_with_frontend(frontend("edit"))
    .await
    .unwrap_err();
    assert!(error.to_string().contains(CAPTURED), "{error}");
    let launches = rt.launches.lock().unwrap();
    let text = launch_text(launches.last().unwrap());
    assert!(
        text.contains("/workspace/repos/api/.codex/skills/notes/SKILL.md"),
        "{text}"
    );
}

#[tokio::test]
async fn edit_admission_failure_creates_no_stage_for_a_global_artifact() {
    let s = crate::support::sandbox(
        "command::project::authoring::edit_admission_failure_creates_no_stage_for_a_global_artifact",
    );
    let f = project(&s, true);
    write(
        &s.awman_home().join("workflows/shared.toml"),
        "title = 'global'\n[[steps]]\nname = 'a'\nprompt = 'b'\n",
    );
    let context_before = tree(&s.awman_home().join("context"));
    let rt = Runtime::new(false);
    let e = engines(&s, &f.session, rt.clone());
    let error = EditCommand::new(
        EditSubcommand::Workflow(EditArtifactFlags {
            common: edit_flags("shared"),
            global: true,
        }),
        e,
        f.session.clone(),
    )
    .run_with_frontend(frontend("edit"))
    .await
    .unwrap_err();
    assert!(error.to_string().contains("recording"), "{error}");
    assert_eq!(rt.count(), 0);
    assert_eq!(tree(&s.awman_home().join("context")), context_before);
}

#[tokio::test]
async fn custom_defaults_and_opt_out_reach_new_and_edit_before_seed_creation() {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;
    for enabled in [true, false] {
        let s = crate::support::sandbox("command::project::authoring::custom_defaults_and_opt_out_reach_new_and_edit_before_seed_creation");
        let mut f = project(&s, true);
        let root = setup_root(&f);
        let definition = root.join(".awman/agents/pi.toml");
        let body = format!("schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = ['pi']\nnon_interactive = '--print'\n[image]\ninstall = ['true']\n{}", if enabled { "" } else { "[workspace]\nprojects = false\n" });
        write(&definition, &body);
        let agent = AgentName::new("pi").unwrap();
        let untrusted = AgentRegistry::load_untrusted(&f.env, &agent, Some(&root)).unwrap();
        AgentRegistry::record_approval(&f.env, untrusted.definition(), Some(&root)).unwrap();
        f.session
            .add_overrides(ConfigOverrides::new(vec![(
                "agents.default".into(),
                serde_json::json!("pi"),
            )]))
            .unwrap();
        f.session.set_lease_images(LeaseImageBinding {
            project: format!("sha256:{}", "b".repeat(64)),
            agents: [("pi".into(), format!("sha256:{}", "a".repeat(64)))].into(),
        });
        let target = root.join(".awman/workflows/existing.toml");
        write(&target, "[[step]]\nname='existing'\nprompt='unchanged'\n");
        let before = tree(&root);
        let rt = Runtime::new(true);
        let e = engines(&s, &f.session, rt.clone());
        let new_error = NewCommand::new(
            new_command("workflow"),
            headless(),
            e.clone(),
            f.session.clone(),
        )
        .run_with_frontend(frontend("new"))
        .await
        .unwrap_err();
        let edit_error = EditCommand::new(
            EditSubcommand::Workflow(EditArtifactFlags {
                common: edit_flags("existing"),
                global: false,
            }),
            e,
            f.session.clone(),
        )
        .run_with_frontend(frontend("edit"))
        .await
        .unwrap_err();
        for error in [new_error, edit_error] {
            if enabled {
                assert!(error.to_string().contains(CAPTURED), "{error}");
            } else {
                assert_eq!(error.code(), "agent_projects_disabled", "{error}");
            }
        }
        assert_eq!(
            tree(&root),
            before,
            "seeds cleaned after failed build; opt-out writes nothing"
        );
        let launches = rt.launches.lock().unwrap();
        assert_eq!(launches.len(), if enabled { 2 } else { 0 });
        for launch in launches.iter() {
            assert_project_mounts(launch);
            let prompt = launch
                .options
                .seeded_prompt
                .as_deref()
                .expect("custom first prompt");
            assert_eq!(
                prompt.matches("## Project workspace").count(),
                1,
                "{prompt}"
            );
            assert!(prompt.starts_with("## Project workspace"));
            assert!(launch.options.agent_add_dirs.is_empty());
        }
    }
}
