//! Launch production commands with two private repos and a recording runtime.
//! No host agent or real container engine is invoked.
use super::launch_plan::fixture;
use awman::{
    command::{
        commands::{
            api_server::event_bus::EventBus,
            chat::ChatCommand,
            exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
            Command,
        },
        dispatch::Engines,
        launch::SessionLaunchFlags,
    },
    data::{
        config::{ConfigOverrides, LaunchMode},
        fs::{ApiPaths, AuthPathResolver},
        session::{AgentHandle, AgentName, Session},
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
use std::sync::{Arc, Mutex};

#[cfg(unix)]
mod matrix;
#[cfg(unix)]
mod skill_delivery;

pub(super) struct Runtime {
    pub name: &'static str,
    pub caps: Capabilities,
    pub launches: Mutex<Vec<ResolvedContainerOptions>>,
}
impl Runtime {
    pub fn new() -> Self {
        Self {
            name: "recording",
            caps: Capabilities {
                arbitrary_host_mounts: true,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            launches: Default::default(),
        }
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
        self.name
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
        Ok(true)
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn inspect_image(&self, _: &str) -> Result<Option<ImageMetadata>, EngineError> {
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
        if let Some(view) = &options.project_workspace {
            options.validate_project_workspace(view)?;
        }
        self.launches.lock().unwrap().push(*options);
        Err(EngineError::Other("captured project launch".into()))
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
pub(super) fn engines(
    s: &awman_test_support::TestSandbox,
    session: &Session,
    runtime: Arc<Runtime>,
) -> Engines {
    let env = session.env().clone();
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::new(session).unwrap());
    Engines {
        runtime: runtime.clone(),
        container_runtime: None,
        sandbox_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth,
            ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, runtime)),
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
pub(super) fn flags() -> SessionLaunchFlags {
    SessionLaunchFlags {
        non_interactive: true,
        plan: false,
        allow_docker: false,
        yolo: Default::default(),
        auto: Default::default(),
        agent: Some("codex".into()),
        model: None,
        launch_mode: None,
        overlay: vec!["context(project),context(repo)".into()],
        agent_flags: None,
        session_worktree: None,
        automation: None,
        ..Default::default()
    }
}
pub(super) fn frontend(command: &str) -> ApiDispatchFrontend {
    let bus = EventBus::new(1024);
    ApiDispatchFrontend::new(command, &[], bus.sender())
}
fn prepared(session: &mut Session) {
    session
        .add_overrides(ConfigOverrides::new(vec![(
            "agents.auth.refresh.enabled".into(),
            serde_json::json!(false),
        )]))
        .unwrap();
    session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
    });
}
fn check(launch: &ResolvedContainerOptions, read_only: bool) {
    assert_eq!(
        launch.working_dir.as_deref(),
        Some(std::path::Path::new("/workspace/repos/api/src"))
    );
    let prompt = &launch
        .system_prompt_inline
        .as_ref()
        .expect("delivered project system prompt")
        .1;
    for path in [
        "/workspace/repos/api",
        "/workspace/repos/web",
        "/awman/project",
        "/awman/project/config.json",
        "/awman/project/Dockerfile.dev",
        "/awman/project/.awman/Dockerfile.codex",
    ] {
        assert!(prompt.contains(path), "missing {path}: {prompt}");
    }
    for path in [
        "/workspace/repos/api",
        "/workspace/repos/web",
        "/awman/project",
    ] {
        let mount = launch
            .overlays
            .iter()
            .find(|m| m.container_path == std::path::Path::new(path))
            .unwrap();
        assert_eq!(
            mount.permission == awman::data::config::overlays::OverlayPermission::ReadOnly,
            read_only
        );
        assert!(launch
            .agent_add_dirs
            .iter()
            .any(|(flag, dir)| flag == "--add-dir" && dir == std::path::Path::new(path)));
    }
    assert!(!launch
        .overlays
        .iter()
        .any(|m| m.container_path == std::path::Path::new("/workspace")));
    for path in [
        "/awman/context/project",
        "/awman/context/repo",
        "/awman/context/repos/web",
    ] {
        let mount = launch
            .overlays
            .iter()
            .find(|m| m.container_path == std::path::Path::new(path))
            .unwrap();
        assert_eq!(
            mount.permission == awman::data::config::overlays::OverlayPermission::ReadOnly,
            read_only
        );
    }
}
#[tokio::test]
async fn chat_delivers_the_pinned_project_prompt_permissions_and_mounts() {
    let s=crate::support::sandbox("command::project::chat_exec::chat_delivers_the_pinned_project_prompt_permissions_and_mounts");
    let mut f = fixture(&s, true, true);
    prepared(&mut f.session);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    let error = ChatCommand::new(flags(), e, f.session)
        .run_with_frontend(Box::new(frontend("chat")))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("captured project launch"),
        "{error}"
    );
    check(rt.launches.lock().unwrap().last().unwrap(), false);
}

#[tokio::test]
async fn authoring_helpers_retain_mount_identity_until_runtime_creation() {
    use awman::command::commands::launch_policy::agent_session::{
        build_instance, AgentSessionRequest,
    };
    use awman::engine::agent::AgentRunOptions;
    let world = super::journeys::World::new(
        "command::project::chat_exec::authoring_helpers_retain_mount_identity_until_runtime_creation",
    );
    let session = world.default_session(&world.api);
    let rt = Arc::new(Runtime::new());
    let engines = engines(&world.s, &session, rt.clone());
    let agent = AgentName::new("codex").unwrap();
    let result = build_instance(
        &engines,
        &session,
        &AgentSessionRequest {
            label: "new spec",
            agent: &agent,
            run_opts: AgentRunOptions {
                non_interactive: true,
                initial_prompt: Some("Write the specification".into()),
                ..Default::default()
            },
            policy: Default::default(),
            definition: awman::engine::agent::AgentRegistry::resolve_for_session(&session, &agent)
                .unwrap(),
        },
        Default::default(),
        &mut frontend("new spec"),
    )
    .await;
    assert!(result.is_err()); // The recording runtime stops at build.
    let launches = rt.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let guard = launches[0]
        .mount_guard
        .as_ref()
        .expect("launch identity guard");
    guard.verify().unwrap();
    let displaced = world.api.with_file_name("displaced-api");
    std::fs::rename(&world.api, &displaced).unwrap();
    std::fs::create_dir(&world.api).unwrap();
    assert!(
        guard.verify().is_err(),
        "a replaced checkout must refuse before create"
    );
}

#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[tokio::test]
async fn project_codex_yolo_chat_reaches_runtime_without_host_thread_history() {
    let s = crate::support::sandbox(
        "command::project::chat_exec::project_codex_yolo_chat_reaches_runtime_without_host_thread_history",
    );
    let mut f = fixture(&s, true, true);
    prepared(&mut f.session);
    put_codex_history(&s);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    for non_interactive in [false, true] {
        let flags = SessionLaunchFlags {
            non_interactive,
            yolo: awman::command::commands::launch_policy::ModeRequest {
                value: true,
                explicit: true,
            },
            ..flags()
        };
        let error = ChatCommand::new(flags, e.clone(), f.session.clone())
            .run_with_frontend(Box::new(frontend("chat")))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("captured project launch"),
            "{error}"
        );
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().unwrap();
        check(launch, false);
        check_codex_settings(launch);
    }
    assert_eq!(rt.launches.lock().unwrap().len(), 2);
}

#[cfg(unix)]
pub(super) fn put_codex_history(s: &awman_test_support::TestSandbox) {
    let settings = s.home().join(".codex");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("config.toml"),
        "approval_policy = 'on-request'\n",
    )
    .unwrap();
    for name in [
        "thread_history_1.sqlite",
        "thread_history_1.sqlite-wal",
        "thread_history_1.sqlite-shm",
    ] {
        std::fs::File::create(settings.join(name))
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
    }
}

#[cfg(unix)]
fn check_codex_settings(launch: &ResolvedContainerOptions) {
    let root = std::path::Path::new("/home/awman/.codex");
    let settings = launch
        .overlays
        .iter()
        .find(|m| m.container_path == root)
        .unwrap();
    let config: toml::Table =
        toml::from_str(&std::fs::read_to_string(settings.host_path.join("config.toml")).unwrap())
            .unwrap();
    assert_eq!(config["approval_policy"].as_str(), Some("on-request"));
    assert!(!settings.host_path.join("sessions").exists());
    assert!(!settings.host_path.join("thread_history_1.sqlite").exists());
    assert!(launch.overlays.iter().all(|m| {
        m.container_path != root.join("config.toml")
            && !m
                .container_path
                .strip_prefix(root)
                .is_ok_and(|p| p.to_string_lossy().starts_with("thread_history_"))
    }));
}

#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[tokio::test]
async fn exec_planning_clamps_every_project_mount_and_context() {
    let s = crate::support::sandbox(
        "command::project::chat_exec::exec_planning_clamps_every_project_mount_and_context",
    );
    let mut f = fixture(&s, true, true);
    prepared(&mut f.session);
    put_codex_history(&s);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    let flags = ExecPromptCommandFlags {
        prompt: Some("inspect all repos".into()),
        work_item: None,
        session: awman::command::launch::SessionLaunchFlags {
            non_interactive: true,
            plan: true,
            allow_docker: false,
            yolo: Default::default(),
            auto: Default::default(),
            agent: Some("codex".into()),
            model: None,
            launch_mode: None,
            overlay: vec!["context(project),context(repo)".into()],
            agent_flags: None,
            session_worktree: None,
            automation: None,
            ..Default::default()
        },
        ..Default::default()
    };
    // Retain the overlay engine while inspecting its staged settings after
    // the recording runtime deliberately refuses the launch.
    let error = ExecPromptCommand::new(flags, e.clone(), f.session)
        .run_with_frontend(Box::new(frontend("exec prompt")))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("captured project launch"),
        "{error}"
    );
    let launches = rt.launches.lock().unwrap();
    let launch = launches.last().unwrap();
    check(launch, true);
    check_codex_settings(launch);
}
#[tokio::test]
async fn acp_refuses_unproven_directory_support_before_runtime_or_task_delivery() {
    let s=crate::support::sandbox("command::project::chat_exec::acp_refuses_unproven_directory_support_before_runtime_or_task_delivery");
    let f = fixture(&s, true, false);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    let mut flags = flags();
    flags.agent = Some("opencode".into());
    flags.launch_mode = Some(LaunchMode::Acp);
    let error = ChatCommand::new(flags, e, f.session)
        .run_with_frontend(Box::new(frontend("chat")))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("project") || error.to_string().contains("additional director"),
        "{error}"
    );
    assert!(rt.launches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn queued_job_reuses_target_snapshot_contexts_image_and_mount_map() {
    use awman::{
        command::{project::session::BindingAuthorizer, worker::project},
        data::workspace::WorkspaceAccess,
    };
    let s=crate::support::sandbox("command::project::chat_exec::queued_job_reuses_target_snapshot_contexts_image_and_mount_map");
    let mut f = fixture(&s, true, true);
    prepared(&mut f.session);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    let mut intent = f.pin.launch_ref(String::new());
    intent.admission_token = None;
    let agent = AgentName::new("codex").unwrap();
    let admitted = project::admit(
        &f.session,
        &intent,
        &BindingAuthorizer::LocalOwner,
        &e,
        std::slice::from_ref(&agent),
        WorkspaceAccess::ReadWrite,
        LaunchMode::Stdio,
    )
    .unwrap();
    let spec = awman::data::worker::JobSpec {
        command: vec!["exec".into(), "prompt".into()],
        args: vec![],
        interaction: awman::data::config::daemon::Interaction::Headless,
        workspace: awman::data::worker::JobWorkspace::Local {
            workdir: f.session.working_dir().into(),
        },
    };
    let job = admitted.job_spec(spec);
    let original = admitted.snapshot.plan().to_persisted();
    drop(admitted);
    // A changed Git origin cannot move the admitted repository context store.
    std::fs::write(f.pin.bindings[1].host_root.join(".git/config"), "[core]\nrepositoryformatversion = 0\n[remote \"origin\"]\nurl = https://example.test/new/repo.git\n").unwrap();
    let resumed = project::resume(
        &f.session,
        &job,
        &BindingAuthorizer::LocalOwner,
        &e,
        &[agent],
    )
    .unwrap();
    assert_eq!(original, resumed.snapshot.plan().to_persisted());
    // Queued project jobs are always `exec prompt`.
    let flags = ExecPromptCommandFlags {
        prompt: Some("inspect all repos".into()),
        session: flags(),
        ..Default::default()
    };
    let error = ExecPromptCommand::new(flags, e, f.session)
        .with_admitted_project(resumed)
        .run_with_frontend(Box::new(frontend("exec prompt")))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("captured project launch"),
        "{error}"
    );
    check(rt.launches.lock().unwrap().last().unwrap(), false);
}

#[test]
fn remote_target_preflight_requires_the_persistent_project_setup_mount() {
    use awman::{
        command::{project::session::BindingAuthorizer, worker::project},
        data::workspace::WorkspaceAccess,
    };
    let s=crate::support::sandbox("command::project::chat_exec::remote_target_preflight_requires_the_persistent_project_setup_mount");
    let f = fixture(&s, true, false);
    let rt = Arc::new(Runtime::new());
    let e = engines(&s, &f.session, rt.clone());
    let mut intent = f.pin.launch_ref(String::new());
    intent.admission_token = None;
    std::fs::remove_dir_all(f.pin.setup_root.path()).unwrap();
    let error = project::admit(
        &f.session,
        &intent,
        &BindingAuthorizer::LocalOwner,
        &e,
        &[AgentName::new("codex").unwrap()],
        WorkspaceAccess::ReadWrite,
        LaunchMode::Stdio,
    )
    .err()
    .expect("missing setup must refuse");
    assert!(
        error.to_string().contains("project") || error.to_string().contains("No such file"),
        "{error}"
    );
    assert!(rt.launches.lock().unwrap().is_empty());
    assert!(f.pin.bindings.iter().all(|b| b.host_root.is_dir()));
}

#[tokio::test]
async fn chat_fake_docker_receives_all_mounts_cwd_and_agent_permissions() {
    let mut s=crate::support::sandbox("command::project::chat_exec::chat_fake_docker_receives_all_mounts_cwd_and_agent_permissions");
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let mut f = fixture(&s, true, true);
    prepared(&mut f.session);
    f.session
        .add_overrides(ConfigOverrides::new(vec![(
            "runtime.kind".into(),
            serde_json::json!("docker"),
        )]))
        .unwrap();
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker
        .on(&["image", "inspect"])
        .stdout("HOME=/home/awman\n");
    docker
        .on(&["run"])
        .stderr("fake project launch stop\n")
        .exit(42);
    docker.on(&["stop"]);
    docker.on(&["rm"]);
    let engines = Engines::build(&f.session).unwrap();
    let _ = ChatCommand::new(flags(), engines, f.session)
        .run_with_frontend(Box::new(frontend("chat")))
        .await;
    let calls = docker.calls();
    let run = calls
        .iter()
        .find(|c| c.argv.first().is_some_and(|a| a == "run"))
        .expect("production docker launch");
    for path in [
        "/workspace/repos/api",
        "/workspace/repos/web",
        "/awman/project",
    ] {
        assert!(
            run.argv
                .iter()
                .any(|arg| arg.ends_with(&format!(":{path}"))),
            "mount {path}: {:?}",
            run.argv
        );
        assert!(
            run.argv
                .windows(2)
                .any(|a| a[0] == "--add-dir" && a[1] == path),
            "directory permission {path}: {:?}",
            run.argv
        );
    }
    assert!(run
        .argv
        .windows(2)
        .any(|a| (a[0] == "-w" || a[0] == "--workdir") && a[1] == "/workspace/repos/api/src"));
    assert!(
        run.argv
            .iter()
            .any(|arg| arg.contains("/awman/project/config.json")),
        "project prompt not delivered: {:?}",
        run.argv
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_cancellation_stops_and_reaps_interactive_and_headless_launches() {
    use std::time::Duration;
    for (agent, launch_mode, non_interactive) in [
        ("codex", LaunchMode::Stdio, false),
        ("codex", LaunchMode::Stdio, true),
        ("cline", LaunchMode::Acp, false),
        ("cline", LaunchMode::Acp, true),
    ] {
        let world = super::journeys::World::new(
            "command::project::chat_exec::chat_cancellation_stops_and_reaps_interactive_and_headless_launches",
        );
        let mut session = world.default_session(&world.api);
        prepared(&mut session);
        session.set_lease_images(LeaseImageBinding {
            project: format!("sha256:{}", "b".repeat(64)),
            agents: [(agent.into(), format!("sha256:{}", "a".repeat(64)))].into(),
        });
        world.docker.on(&["run"]).hold_until_released();
        let mut flags = flags();
        flags.agent = Some(agent.into());
        flags.launch_mode = Some(launch_mode);
        flags.non_interactive = non_interactive;
        flags.overlay.clear();
        let cancel = tokio_util::sync::CancellationToken::new();
        flags.cancel = cancel.clone();
        let command = ChatCommand::new(flags, Engines::build(&session).unwrap(), session);
        let task = tokio::spawn(command.run_with_frontend(Box::new(frontend("chat"))));
        let docker = world.docker.clone();
        tokio::task::spawn_blocking(move || docker.wait_until_held(Duration::from_secs(5)))
            .await
            .unwrap();
        cancel.cancel();
        let docker = world.docker.clone();
        let stopped = tokio::task::spawn_blocking(move || {
            awman_test_support::wait_for(
                "chat cancellation reaches runtime stop",
                Duration::from_secs(5),
                || {
                    docker
                        .calls()
                        .into_iter()
                        .find(|call| call.argv.first().is_some_and(|arg| arg == "stop"))
                },
            )
        })
        .await;
        // The fake CLI does not implement Docker's daemon: its run process
        // exits only when released. Model that exit after observing stop,
        // including when the assertion fails, so no held child is stranded.
        world.docker.release();
        stopped.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), task).await;
        let outcome = result
            .expect("chat must observe command cancellation")
            .unwrap();
        match outcome {
            Ok(outcome) => assert_ne!(outcome.exit_code, 0),
            Err(error) => assert!(
                matches!(
                    error,
                    awman::command::error::CommandError::RuntimeWaitFailed(_)
                ),
                "{error}"
            ),
        }
        let calls = world.docker.calls();
        assert!(calls
            .iter()
            .any(|call| call.argv.first().is_some_and(|arg| arg == "stop")));
        assert!(calls
            .iter()
            .any(|call| call.argv.first().is_some_and(|arg| arg == "rm")));
    }
}

/// WI 0142 §2: options resolve from the definition admission judged. A
/// custom definition edited (and even re-approved) after admission is never
/// combined with the admitted policy: the build step's entry point
/// (`resolve_agent_options_for`) uses the admitted snapshot, while a fresh
/// resolution by name would see the edit (and an unapproved edit refuses).
#[tokio::test]
async fn an_admitted_definition_snapshot_survives_an_edit_before_option_resolution() {
    use awman::engine::agent::{registry::AgentRegistry, AgentRunOptions};
    use awman::engine::container::options::YoloMode;
    let world = super::journeys::World::new(
        "command::project::chat_exec::an_admitted_definition_snapshot_survives_an_edit_before_option_resolution",
    );
    let session = world.default_session(&world.api);
    let rt = Arc::new(Runtime::new());
    let engines = engines(&world.s, &session, rt);
    let agent = AgentName::new("reviewer").unwrap();
    let path = world.api.join(".awman/agents/reviewer.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let write = |yolo: &str| {
        std::fs::write(
            &path,
            format!(
                "schema = 1\ndisplay_name = \"Reviewer\"\n[run]\ncommand = [\"reviewer\"]\n\
                 [modes]\nyolo = [\"{yolo}\"]\n[image]\ninstall = [\"true\"]\n"
            ),
        )
        .unwrap();
    };
    let approve = || {
        let untrusted =
            AgentRegistry::load_untrusted(&world.env, &agent, Some(&world.api)).unwrap();
        AgentRegistry::record_approval(&world.env, untrusted.definition(), Some(&world.api))
            .unwrap();
    };
    write("--admitted");
    approve();
    let admitted = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let run = AgentRunOptions {
        non_interactive: true,
        initial_prompt: Some("review".into()),
        yolo: Some(YoloMode::Enabled),
        yolo_authorized: true,
        ..Default::default()
    };
    let mode_flags = |resolved: awman::engine::agent_runtime::ResolvedAgentOptions| match resolved {
        ResolvedAgentOptions::Container(options) => options.agent_mode_flags,
        _ => panic!("container options expected"),
    };
    let from_snapshot = || {
        engines.agent_engine.resolve_agent_options_for(
            &session,
            &agent,
            &admitted,
            &run,
            &Default::default(),
        )
    };

    // Edited without approval: a second resolution refuses; the admitted
    // snapshot still builds what was admitted.
    write("--edited");
    assert!(engines
        .agent_engine
        .resolve_agent_options(&session, &agent, &run, &Default::default())
        .is_err());
    assert!(mode_flags(from_snapshot().unwrap()).contains(&"--admitted".to_string()));

    // Edited and re-approved: a second resolution would combine the old
    // policy with the new definition; the snapshot never does.
    approve();
    let by_name = engines
        .agent_engine
        .resolve_agent_options(&session, &agent, &run, &Default::default())
        .unwrap();
    assert!(mode_flags(by_name).contains(&"--edited".to_string()));
    let snapshot = mode_flags(from_snapshot().unwrap());
    assert!(snapshot.contains(&"--admitted".to_string()), "{snapshot:?}");
    assert!(!snapshot.contains(&"--edited".to_string()), "{snapshot:?}");
}
