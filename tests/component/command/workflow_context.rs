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

mod tab_parity;

struct Runtime {
    launches: Mutex<Vec<PathBuf>>,
    repair_first: bool,
    verdict_file: Mutex<Option<(PathBuf, String)>>,
    scheduled_verdict: Option<bool>,
    resident: Mutex<Option<std::sync::Weak<awman::command::instance::host::EngineInstanceHost>>>,
    parity_release: Mutex<Option<PathBuf>>,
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
        if self.parity_release.lock().unwrap().is_some() {
            "docker"
        } else {
            "test"
        }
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
        if let Some(release) = self.parity_release.lock().unwrap().as_ref() {
            assert!(options.interactive, "parity runs must use a PTY");
            let mut launches = self.launches.lock().unwrap();
            // The leader, first sequential step and parallel group each have
            // their own release. Both peers in the final group share one gate.
            if launches.len() < 3 {
                match std::fs::remove_file(release) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => panic!("{error}"),
                }
            }
            if launches.is_empty() {
                std::fs::write(
                    context.host_path.join("workflow.toml"),
                    tab_parity::WORKFLOW,
                )
                .unwrap();
                if let Some(proceed) = self.scheduled_verdict {
                    let run = options
                        .overlays
                        .iter()
                        .find(|o| o.container_path == Path::new("/awman/squad/run"))
                        .expect("run mount");
                    std::fs::write(
                        run.host_path.join("verdict.json"),
                        json!({
                            "triggered": proceed,
                            "reason": "parity verdict"
                        })
                        .to_string(),
                    )
                    .unwrap();
                }
            }
            launches.push(context.host_path.clone());
            return self.container.build(options);
        }
        if let Some(proceed) = self.scheduled_verdict {
            assert!(options.interactive, "every scheduled agent must have a PTY");
            let host = self
                .resident
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap();
            let snapshot = host.snapshot(&host.resident_id().unwrap()).unwrap();
            let index = snapshot.squad.unwrap();
            assert_eq!(snapshot.running_jobs, 1);
            assert_eq!(index.runs.len(), 1);
            assert_eq!(index.runs[0].tab_id, snapshot.tabs[1].tab_id);
            assert_eq!(
                index.runs[0].session_id,
                snapshot.tabs[1].session.session_id
            );
            assert!(snapshot.tabs[1].closing.is_none());
            assert!(snapshot.pending_dialogs.is_empty());
            let mut launches = self.launches.lock().unwrap();
            if launches.is_empty() {
                let run = options
                    .overlays
                    .iter()
                    .find(|o| o.container_path == Path::new("/awman/squad/run"))
                    .expect("run mount");
                std::fs::write(
                    run.host_path.join("verdict.json"),
                    json!({"triggered":proceed,"reason":"scheduled verdict"}).to_string(),
                )
                .unwrap();
                std::fs::write(context.host_path.join("workflow.toml"), "title = 'Scheduled verdict'\nagent = 'claude'\n[[steps]]\nname = 'generated'\nprompt = 'Run the generated step'\n").unwrap();
            } else {
                assert!(proceed, "declined verdict started a generated step");
                assert_eq!(launches[0], context.host_path);
            }
            launches.push(context.host_path.clone());
            drop(launches);
            return self.container.build(options);
        }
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
            if let Some((path, verdict)) = &*self.verdict_file.lock().unwrap() {
                std::fs::write(path, verdict).unwrap();
            }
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
    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        if self.scheduled_verdict.is_some() || self.parity_release.lock().unwrap().is_some() {
            return Ok(AgentStats {
                name: handle.name.clone(),
                cpu_percent: 0.0,
                memory_mb: 1.0,
            });
        }
        panic!("runtime must not be reached")
    }
    fn stop(&self, handle: &AgentHandle) -> Result<(), EngineError> {
        if self.scheduled_verdict.is_some() || self.parity_release.lock().unwrap().is_some() {
            return self.container.stop(handle);
        }
        panic!("runtime must not be reached")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("runtime must not be reached")
    }
}

fn engines(
    s: &TestSandbox,
    session: &Session,
    scheduled_verdict: Option<bool>,
) -> (Engines, Arc<Runtime>) {
    engines_with_repair(s, session, scheduled_verdict, false)
}

fn engines_with_repair(
    s: &TestSandbox,
    session: &Session,
    scheduled_verdict: Option<bool>,
    repair_first: bool,
) -> (Engines, Arc<Runtime>) {
    let env = session.env().clone();
    let container = awman::engine::container::ContainerRuntime::docker_handle(env.clone());
    let runtime = Arc::new(Runtime {
        launches: Mutex::new(Vec::new()),
        repair_first,
        verdict_file: Mutex::new(None),
        scheduled_verdict,
        resident: Mutex::default(),
        parity_release: Mutex::default(),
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
        stored_prerequisite_policy: None,
        overlay_source: awman::data::config::overlays::OverlaySource::Cli,
    }
}

#[test]
fn dynamic_leader_and_generated_steps_share_context_and_instructions() {
    // Match the API command worker's stack for the full workflow future.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(dynamic_context_scenario(
                    "command::workflow_context::dynamic_leader_and_generated_steps_share_context_and_instructions",
                    None,
                ));
        })
        .unwrap()
        .join()
        .unwrap();
}

fn fixture(test: &'static str) -> (TestSandbox, Session) {
    let mut s = crate::support::sandbox(test);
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

async fn dynamic_context_scenario(test: &'static str, gate: Option<bool>) {
    let (s, session) = fixture(test);
    let (engines, runtime) = engines(&s, &session, None);
    let verdict_path = s.work().join("verdict.json");
    let raw_verdict = match gate {
        Some(proceed) => {
            json!({"triggered": proceed, "reason": "deterministic verdict"}).to_string()
        }
        None => "not a verdict".into(),
    };
    *runtime.verdict_file.lock().unwrap() = Some((verdict_path.clone(), raw_verdict));
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let mut command = ExecWorkflowCommand::new(workflow_flags("7", true), engines, session);
    if gate.is_some() {
        command = command.with_leader_verdict_gate(
            awman::command::commands::exec_workflow::LeaderVerdictGate {
                verdict_file: verdict_path,
                proceed_refusal: None,
            },
        );
    }
    let outcome = command.run_with_frontend(Box::new(frontend)).await;
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
    }
    assert!(!output.contains("workflow state will be empty"), "{output}");
    let outcome = outcome.unwrap_or_else(|error| panic!("{error}: {output}"));
    assert_eq!(outcome.exit_code, Some(0), "{output}");
    assert_eq!(outcome.leader_verdict.as_ref().map(|v| v.proceed), gate);
    if gate.is_some() {
        assert_eq!(
            outcome.leader_verdict.unwrap().reason.as_deref(),
            Some("deterministic verdict")
        );
        assert!(output.contains("deterministic verdict"), "{output}");
    }
    let launches = runtime.launches.lock().unwrap();
    if gate == Some(false) {
        assert_eq!(launches.len(), 1, "{output}");
        drop(launches);
        s.finish();
        return;
    }
    assert_eq!(launches.len(), 2, "{output}");
    assert_eq!(launches[0], launches[1]);
    assert_eq!(
        std::fs::read_to_string(launches[0].join("step-notes.md")).unwrap(),
        "shared result"
    );
    drop(launches);
    s.finish();
}

#[test]
fn declined_leader_verdict_finishes_without_launching_generated_steps() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
                .block_on(dynamic_context_scenario(
                    "command::workflow_context::declined_leader_verdict_finishes_without_launching_generated_steps",
                    Some(false),
                ));
        })
        .unwrap().join().unwrap();
}

#[test]
fn positive_leader_verdict_continues_with_the_same_context() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
                .block_on(dynamic_context_scenario(
                    "command::workflow_context::positive_leader_verdict_continues_with_the_same_context",
                    Some(true),
                ));
        })
        .unwrap().join().unwrap();
}

#[test]
fn scheduled_decline_records_not_triggered_and_reason() {
    scheduled_verdict_scenario(
        "command::workflow_context::scheduled_decline_records_not_triggered_and_reason",
        false,
        false,
    );
}

#[test]
fn scheduled_proceed_executes_generated_workflow_in_same_context() {
    scheduled_verdict_scenario(
        "command::workflow_context::scheduled_proceed_executes_generated_workflow_in_same_context",
        true,
        false,
    );
}

#[test]
fn scheduled_close_cancels_the_live_leader() {
    scheduled_verdict_scenario(
        "command::workflow_context::scheduled_close_cancels_the_live_leader",
        true,
        true,
    );
}

fn scheduled_verdict_scenario(test: &'static str, proceed: bool, close: bool) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(16 * 1024 * 1024)
                .build()
                .unwrap()
                .block_on(scheduled_verdict_run(test, proceed, close));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn scheduled_verdict_run(test: &'static str, proceed: bool, close: bool) {
    use awman::command::commands::squad::evaluation::LocalTaskEvaluator;
    use awman::data::fs::{MountScope, RunStatus, SquadPaths, Task, TaskStatus, TaskStore};
    use awman::data::instance_snapshot::RunEndWire;
    use awman::engine::squad::SquadScheduler;

    let mut s = crate::support::sandbox(test);
    let root = s.root().to_path_buf();
    for key in ["TMPDIR", "TEMP", "TMP"] {
        s.env_mut().set(key, &root);
    }
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    docker.on(&["image", "inspect"]).stdout("[]\n");
    if close {
        docker.on(&["run"]).hold_until_released();
    } else {
        docker.on(&["run"]).stdout("completed\n");
    }
    docker.on(&["rm"]);
    docker.on(&["stop"]);
    let repo = RepoBuilder::new(&s, "project")
        .file(".awman/Dockerfile.claude", "FROM scratch\n")
        .init();
    ConfigTree::new()
        .global(json!({"agents":{"auth":{"refresh":{"enabled":false}}}}))
        .write(&s, Some(repo.path()));
    let env = crate::support::env_snapshot(&s);
    let session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (engines, runtime) = engines(&s, &session, Some(proceed));
    let store = Arc::new(TaskStore::open(&s.work().join("tasks.db")).unwrap());
    store.migrate().unwrap();
    let now = chrono::Utc::now();
    let task = Task {
        id: awman::data::ids::TaskId::new(),
        name: "scheduled-verdict".into(),
        description: "Evaluate and decide".into(),
        repo_scope: repo.path().to_owned(),
        mount_scope: MountScope::GitRoot,
        overlays: vec![],
        interval_secs: 60,
        status: TaskStatus::Active,
        agent: Some("claude".into()),
        model: None,
        backoff_until: None,
        created_at: now,
        updated_at: now,
        last_run_at: None,
        trigger_requested_at: None,
        last_run_status: None,
        last_run_phase: None,
        unmet_env: vec![],
        prerequisites: None,
    };
    store.create(&task).unwrap();
    let (host, frontends) =
        crate::squad::resident::start(engines.clone(), env.clone(), store.clone());
    *runtime.resident.lock().unwrap() = Some(Arc::downgrade(&host));
    let paths = SquadPaths::from_env(&env).unwrap();
    let task_dir = paths.task_dir(&task.name).unwrap();
    let scheduler = SquadScheduler::new(
        store.clone(),
        paths,
        Arc::new(LocalTaskEvaluator::new(
            engines,
            env.clone(),
            frontends.clone(),
        )),
        env,
    );
    let closer = if close {
        let host = host.clone();
        let id = frontends.id().clone();
        Some(tokio::task::spawn_blocking(move || {
            docker.wait_until_held(std::time::Duration::from_secs(10));
            let leader = host.snapshot(&id).unwrap().tabs.remove(1);
            let result = host.close_tab(&id, &leader.tab_id);
            docker.release();
            result.unwrap();
        }))
    } else {
        None
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), scheduler.evaluate_due())
        .await
        .expect("scheduled run must never wait for a viewer");
    let runs = store.runs_for(&task.name, 10).unwrap();
    assert_eq!(runs.len(), 1);
    if let Some(closer) = closer {
        closer.await.unwrap();
        assert_eq!(runs[0].status, RunStatus::Canceled);
        assert_eq!(runtime.launches.lock().unwrap().len(), 1);
        assert_eq!(host.snapshot(frontends.id()).unwrap().tabs.len(), 1);
        frontends.stop();
        drop(scheduler);
        drop(frontends);
        crate::squad::resident::close_store(store);
        s.finish();
        return;
    }
    assert_eq!(
        runs[0].status,
        if proceed {
            RunStatus::WorkflowExecuted
        } else {
            RunStatus::NotTriggered
        },
        "{:?}",
        runs[0].error
    );
    assert_eq!(runs[0].reason.as_deref(), Some("scheduled verdict"));
    assert_eq!(runs[0].workflow_state_path.is_some(), proceed);
    let snapshot = host.snapshot(frontends.id()).unwrap();
    assert_eq!(snapshot.running_jobs, 0);
    let index = snapshot.squad.unwrap();
    assert_eq!(index.runs.len(), 1);
    assert_eq!(index.runs[0].run_id, runs[0].id);
    let tab = &snapshot.tabs[1];
    assert_eq!(index.runs[0].tab_id, tab.tab_id);
    assert_eq!(
        tab.kind,
        awman::data::frontend_protocol::TabKindWire::Normal
    );
    assert!(tab.closable && !tab.submittable);
    let closing = tab.closing.as_ref().unwrap();
    assert_eq!(
        closing.reason,
        if proceed {
            RunEndWire::Completed
        } else {
            RunEndWire::Declined
        }
    );
    assert_eq!(closing.remaining_secs, 30);
    assert!(
        tab.status_log
            .iter()
            .any(|l| l.text.contains("scheduled verdict")),
        "{:?}",
        tab.status_log
    );
    let now = std::time::Instant::now();
    host.pump_at(now + std::time::Duration::from_secs(10));
    assert_eq!(
        host.tab(frontends.id(), &tab.tab_id)
            .unwrap()
            .closing
            .unwrap()
            .remaining_secs,
        20
    );
    host.pump_at(now + std::time::Duration::from_secs(31));
    // The launch logs survive the tab and the last viewer. Check for
    // output from each PTY, including a fast leader-to-step handoff.
    let paths = awman::data::fs::SquadRunPaths::new(&task_dir, &runs[0].id).unwrap();
    let logs: Vec<_> = std::fs::read_dir(paths.log_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .filter(|p| std::fs::read_to_string(p).unwrap().contains("completed"))
        .collect();
    assert_eq!(logs.len(), if proceed { 2 } else { 1 }, "{logs:?}");
    let ended = host.snapshot(frontends.id()).unwrap();
    assert_eq!(ended.tabs.len(), 1);
    assert!(ended.squad.unwrap().runs.is_empty());
    assert_eq!(
        runtime.launches.lock().unwrap().len(),
        if proceed { 2 } else { 1 }
    );
    frontends.stop();
    drop(scheduler);
    drop(frontends);
    crate::squad::resident::close_store(store);
    s.finish();
}

#[test]
fn dynamic_leader_repair_and_step_each_attach_their_own_status_feed() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(dynamic_window_scenario());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn dynamic_window_scenario() {
    use awman::command::instance::feeds::ContainerSlotEvent;
    use awman::data::config::runtime::RuntimeKind;

    let (s, session) = fixture("command::workflow_context::dynamic_leader_repair_and_step_each_attach_their_own_status_feed");
    let (engines, _) = engines_with_repair(&s, &session, None, true);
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
