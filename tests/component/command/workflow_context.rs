//! Context propagation through the production dynamic command and launch policy.
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::{
    commands::{
        exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
        Command,
    },
    dispatch::Engines,
};
use awman::data::session::Session;
use awman::data::{
    config::flags::PrerequisiteFlags,
    fs::{ApiPaths, AuthPathResolver},
    session::{AgentHandle, SessionOpenOptions, SessionType},
    WorkflowStateStore,
};
use awman::engine::error::EngineError;
use awman::engine::{
    agent::AgentEngine,
    agent_runtime::{
        execution::AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
    },
    auth::AuthEngine,
    container::options::OverlayPermission,
    git::GitEngine,
    overlay::OverlayEngine,
};
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::{
    fixtures::{ConfigTree, RepoBuilder},
    TestSandbox,
};
use serde_json::json;
use std::sync::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

struct Runtime {
    launches: Mutex<Vec<PathBuf>>,
    repair_first: bool,
    container: Arc<awman::engine::container::ContainerRuntime>,
}
impl AgentRuntimeEngine for Runtime {
    fn runtime_kind(&self) -> Option<awman::data::config::runtime::RuntimeKind> {
        self.container.runtime_kind()
    }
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
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        Ok(true)
    }
    /// This runtime cannot read image metadata: a repository launch keeps
    /// its installed images with a warning (a project-owned or pinned run
    /// would fail closed as unverifiable).
    fn inspect_image(
        &self,
        _: &str,
    ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: "docker",
            operation: "image inspection",
        })
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn build_image(
        &self,
        _: &awman::engine::container::BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        panic!("refusal must precede image build")
    }
    fn runtime_name(&self) -> &'static str {
        "test"
    }
    fn display_name(&self) -> &'static str {
        "refusal sentinel"
    }
    fn capabilities(&self) -> &Capabilities {
        static CAPS: Capabilities = Capabilities {
            image_acquisition: ImageAcquisition::Build,
            per_launch_vm_settings: false,
        };
        &CAPS
    }
    fn is_available(&self) -> bool {
        true
    }
    fn build(
        &self,
        options: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        let context = options
            .overlays
            .iter()
            .find(|o| o.container_path == Path::new("/awman/context/workflow"))
            .expect("workflow context mount");
        assert_eq!(context.permission, OverlayPermission::ReadWrite);
        let (prompt_file, _, _) = options
            .system_prompt_file
            .as_ref()
            .expect("workflow system instructions");
        let prompt = std::fs::read_to_string(prompt_file).unwrap();
        assert!(
            prompt.contains("read any files left by previous steps"),
            "{prompt}"
        );
        assert!(prompt.contains("Write your outputs, notes"), "{prompt}");
        assert!(!prompt.contains("one-shot"), "{prompt}");
        let mut launches = self.launches.lock().unwrap();
        if launches.is_empty() && self.repair_first {
            std::fs::write(context.host_path.join("workflow.toml"), "invalid = [").unwrap();
        } else if launches.len() == usize::from(self.repair_first) {
            assert!(prompt.contains("Dynamic workflow planning"), "{prompt}");
            assert!(prompt.contains("Work item: #7"), "{prompt}");
            std::fs::write(context.host_path.join("workflow.toml"), "title = 'Context regression'\nagent = 'claude'\n[[steps]]\nname = 'read-notes'\nprompt = 'Read leader notes'\n").unwrap();
            std::fs::write(context.host_path.join("leader-notes.md"), "shared plan").unwrap();
        } else {
            assert!(prompt.contains("read-notes (step 1 of 1)"), "{prompt}");
            assert_eq!(
                std::fs::read_to_string(context.host_path.join("leader-notes.md")).unwrap(),
                "shared plan"
            );
            std::fs::write(context.host_path.join("step-notes.md"), "shared result").unwrap();
        }
        launches.push(context.host_path.clone());
        self.container.build(options)
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("runtime must not be reached")
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("runtime must not be reached")
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("runtime must not be reached")
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        panic!("runtime must not be reached")
    }
    fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
        panic!("runtime must not be reached")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("runtime must not be reached")
    }
}

fn engines(s: &TestSandbox, session: &Session, repair_first: bool) -> (Engines, Arc<Runtime>) {
    let env = session.env().clone();
    let container = awman::engine::container::ContainerRuntime::docker_handle(env.clone());
    let runtime = Arc::new(Runtime {
        launches: Mutex::new(Vec::new()),
        repair_first,
        container: container.clone(),
    });
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
    (
        Engines {
            runtime: runtime.clone(),
            container_runtime: Some(container),
            git_engine: Arc::new(GitEngine::with_env(env.clone())),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(AuthEngine::with_paths(
                auth,
                ApiPaths::from_env(&env).unwrap(),
            )),
            agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
            workflow_state_store: Arc::new(WorkflowStateStore::new(session)),
            credential_monitor: None,
            global_config: Arc::new(Default::default()),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        },
        runtime,
    )
}
fn workflow_flags(reference: &str, dynamic: bool) -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        workflow: (!dynamic).then(|| "workflow.toml".into()),
        work_item: Some(reference.into()),
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree: false,
        yolo: false,
        yolo_authorized: false,
        auto: true,
        auto_explicit: false,
        agent: Some("claude".into()),
        model: None,
        launch_mode: None,
        overlay: vec![],
        agent_flags: None,
        max_concurrent: None,
        dynamic,
        leader: None,
        on_dirty_merge_target: None,
        on_merge_failure: None,
        on_existing_worktree: None,
        prerequisites: Box::new(PrerequisiteFlags {
            check_only: false,
            ..Default::default()
        }),
        squad_task_prerequisites: None,
        overlay_source: awman::data::config::overlays::OverlaySource::Cli,
    }
}

#[test]
fn dynamic_leader_and_generated_steps_share_context_and_instructions() {
    run_scenario(dynamic_context_scenario);
}

#[test]
fn dynamic_leader_repair_and_step_each_attach_their_own_status_feed() {
    run_scenario(dynamic_window_scenario);
}

fn run_scenario<F: std::future::Future<Output = ()> + 'static>(scenario: fn() -> F) {
    // Match the API command worker's stack for the full workflow future.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(scenario());
        })
        .unwrap()
        .join()
        .unwrap();
}

fn fixture(id: &'static str) -> (TestSandbox, Session) {
    let mut s = crate::support::sandbox(id);
    let root = s.root().to_path_buf();
    for key in ["TMPDIR", "TEMP", "TMP"] {
        s.env_mut().set(key, &root);
    }
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    docker.on(&["image", "inspect"]).stdout("[]\n");
    docker.on(&["run"]).stdout("completed\n");
    docker.on(&["rm"]);
    docker.on(&["stop"]);
    let repo = RepoBuilder::new(&s, "project")
        .file(
            "aspec/work-items/0007-seven.md",
            "# Shared context\n\nPreserve notes.",
        )
        .file(".awman/Dockerfile.claude", "FROM scratch\n")
        .init();
    ConfigTree::new()
        .global(json!({"agents":{"auth":{"refresh":{"enabled":false}}}}))
        .repo(json!({"workItems":{"source":"local"}}))
        .write(&s, Some(repo.path()));
    let env = awman::data::config::env::EnvSnapshot::from_full_env(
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
    let mut session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        SessionOpenOptions {
            env: Some(env),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_session_type(SessionType::Remote {
        repo_url: "https://example.invalid/project.git".into(),
        branch: "main".into(),
        cloned_path: repo.path().to_path_buf(),
    });
    (s, session)
}

async fn dynamic_context_scenario() {
    let (s, session) = fixture("command::workflow_context::dynamic_leader_and_generated_steps_share_context_and_instructions");
    let (engines, runtime) = engines(&s, &session, false);
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let outcome = ExecWorkflowCommand::new(workflow_flags("7", true), engines, session)
        .run_with_frontend(Box::new(frontend))
        .await;
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
    }
    assert!(!output.contains("workflow state will be empty"), "{output}");
    assert_eq!(outcome.unwrap().exit_code, Some(0), "{output}");
    let launches = runtime.launches.lock().unwrap();
    assert_eq!(launches.len(), 2, "{output}");
    assert_eq!(launches[0], launches[1]);
    assert_eq!(
        std::fs::read_to_string(launches[0].join("step-notes.md")).unwrap(),
        "shared result"
    );
    drop(launches);
    s.finish();
}

async fn dynamic_window_scenario() {
    use awman::command::instance::feeds::ContainerSlotEvent;
    use awman::data::config::runtime::RuntimeKind;

    let (s, session) = fixture("command::workflow_context::dynamic_leader_repair_and_step_each_attach_their_own_status_feed");
    let (engines, _) = engines(&s, &session, true);
    let h =
        super::launch_metadata::Harness::new("exec workflow --dynamic --work-item 7 --headless");
    let outcome = ExecWorkflowCommand::new(workflow_flags("7", true), engines, session)
        .run_with_frontend(Box::new(h.frontend))
        .await
        .unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    let mut launches = Vec::new();
    let mut attached = Vec::new();
    for event in h.feeds.container.events.lock().unwrap().drain(..) {
        match event {
            ContainerSlotEvent::LaunchDescribed { launch }
            | ContainerSlotEvent::SequentialLaunched { launch, .. } => {
                assert_eq!(launch.facts.subject.label(), Some("claude"));
                assert_eq!(launch.facts.runtime, Some(RuntimeKind::Docker));
                launches.push((launch.launch_id, launch.facts.step.unwrap()));
            }
            ContainerSlotEvent::EngineAttached {
                launch_id,
                stuck: Some(_),
                ..
            } => attached.push(launch_id),
            _ => {}
        }
    }
    assert_eq!(
        launches
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>(),
        ["leader", "leader-repair-1", "read-notes"]
    );
    assert_eq!(
        attached,
        launches.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    );
    assert_ne!(attached[0], attached[1]);
    assert_ne!(attached[1], attached[2]);
    s.finish();
}
