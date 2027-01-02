//! Squad admission without a container runtime handle must refuse before any
//! runtime method is reached.
use crate::support;
use awman::{
    command::{
        commands::squad::{
            gateway::{CreateTask, LocalTaskGateway, TaskGateway},
            runtime_guard::require_container_tier,
        },
        dispatch::Engines,
    },
    data::{
        fs::{ApiPaths, AuthPathResolver, MountScope, SquadPaths, TaskStore, TaskWorkspace},
        session::{AgentHandle, Session},
        WorkflowStateStore,
    },
    engine::{
        agent::AgentEngine,
        agent_runtime::{
            execution::AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities,
            ImageAcquisition,
        },
        auth::AuthEngine,
        error::EngineError,
        git::GitEngine,
        overlay::OverlayEngine,
        squad::{
            env_state::{DaemonEnvState, Salt},
            SchedulerStatus,
        },
    },
};
use std::sync::{Arc, Mutex};

struct ForbiddenRuntime;
impl AgentRuntimeEngine for ForbiddenRuntime {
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
        panic!("refusal must precede image lookup")
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        panic!("refusal must precede image inspection")
    }
    fn build_image(
        &self,
        _: &awman::engine::container::BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        panic!("refusal must precede image build")
    }
    fn runtime_name(&self) -> &'static str {
        "no-container-handle"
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
        panic!("refusal must precede runtime probing")
    }
    fn build(
        &self,
        _: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("refusal must precede runtime launch")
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
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("runtime must not be reached")
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("runtime must not be reached")
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        panic!("runtime must not be reached")
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        panic!("runtime must not be reached")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("runtime must not be reached")
    }
}

#[tokio::test]
async fn runtime_refusal_precedes_task_allocation_and_every_runtime_call() {
    let sandbox = support::sandbox(
        "squad::refusal::runtime_refusal_precedes_task_allocation_and_every_runtime_call",
    );
    let env = support::env_snapshot(&sandbox);
    let runtime = Arc::new(ForbiddenRuntime);
    let auth_paths = AuthPathResolver::at_home(sandbox.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth_paths.clone()));
    let engines = Engines {
        runtime: runtime.clone(),
        container_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth_paths,
            ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, runtime)),
        workflow_state_store: Arc::new(WorkflowStateStore::at_git_root(sandbox.work())),
        credential_monitor: None,
        global_config: Arc::new(Default::default()),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    };
    let error = require_container_tier(&engines).unwrap_err().to_string();
    assert_eq!(error, "squad needs a container runtime handle for the runtime \"no-container-handle\", and this engine bundle was not given one.");
    let store = Arc::new(TaskStore::open(std::path::Path::new(":memory:")).unwrap());
    store.migrate().unwrap();
    let now = awman_time::Utc::now();
    let existing = awman::data::fs::task_store::Task {
        id: awman::data::ids::TaskId::new(),
        name: "existing-task".into(),
        description: "created before the runtime switch".into(),
        repo_scope: sandbox.work(),
        mount_scope: MountScope::Directory,
        overlays: vec![],
        interval_secs: 60,
        status: awman::data::fs::task_store::TaskStatus::Paused,
        agent: None,
        model: None,
        backoff_until: None,
        created_at: now,
        updated_at: now,
        last_run_at: None,
        trigger_requested_at: None,
        last_run_status: None,
        last_run_phase: None,
        building_image: None,
        unmet_env: vec![],
        prerequisites: None,
    };
    store.create(&existing).unwrap();
    let before = store.list().unwrap();

    let state = Arc::new(DaemonEnvState::with_payload(
        Box::new(awman::data::fs::daemon_env::NoStore),
        awman::data::fs::daemon_env::EnvPersistence::None,
        Salt::random(),
    ));
    let gateway = LocalTaskGateway::new(
        store.clone(),
        engines,
        Arc::new(Mutex::new(SchedulerStatus::default())),
        SquadPaths::from_root(sandbox.awman_home()),
        state,
    )
    .with_env(env);
    let refused = gateway
        .create(CreateTask {
            name: "refused".into(),
            description: "untrusted task".into(),
            workspace: TaskWorkspace::Default,
            mount_scope: MountScope::Directory,
            interval_secs: 60,
            agent: None,
            model: None,
            overlays: vec![],
            agents_to_models: Default::default(),
            prerequisites: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused.to_string(), error);
    assert_eq!(
        store.list().unwrap(),
        before,
        "runtime refusal must preserve every field of existing tasks"
    );
    assert!(!sandbox.awman_home().join("squad/tasks/refused").exists());
    drop(gateway);
    drop(store);
    sandbox.finish();
}

/// Squad reviews aw as `exec workflow` does, as leader or in the pool of a
/// generated workflow: a setup nobody approved is refused before any image
/// work, container or host agent, and an approved one goes on to its images.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn aw_as_leader_or_in_the_pool_is_refused_before_any_image_or_container() {
    use awman::command::commands::squad::evaluation::LocalTaskEvaluator;
    use awman::data::config::{ConfigFile, FileKind};
    use awman::engine::squad::evaluator::{EvaluationOutcome, EvaluationRequest, NoRunProgress};
    use awman::engine::squad::TaskEvaluator;
    let mut s = support::sandbox(
        "squad::refusal::aw_as_leader_or_in_the_pool_is_refused_before_any_image_or_container",
    );
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let docker = s.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker.on(&["build"]).exit(1);
    let host_aw = s.install_fake(support::fake_cli_exe(), "aw");
    std::fs::write(
        s.awman_home().join("config.json"),
        r#"{"agents":{"auth":{"mode":"none"}}}"#,
    )
    .unwrap();
    let env = support::env_snapshot(&s);
    let engines = awman::command::dispatch::Engines::for_env(env.clone()).unwrap();
    let store = Arc::new(awman::data::fs::TaskStore::open(&s.work().join("resident.db")).unwrap());
    let evaluator = LocalTaskEvaluator::new(
        engines.clone(),
        env.clone(),
        super::resident::start(engines, env.clone(), store).1,
    );
    let manifest = "[aw]\nmanifest = 1\n";
    let built = || {
        docker.calls().iter().any(|c| {
            c.argv
                .first()
                .is_some_and(|a| ["run", "build", "create", "pull"].contains(&a.as_str()))
        })
    };
    for (leader, manifest, approved, reason) in [
        ("codex", None, false, "aw has no manifest"),
        ("codex", Some(manifest), false, "awman ready --agent aw"),
        ("aw", None, false, "aw has no manifest"),
        ("aw", Some(manifest), false, "awman ready --agent aw"),
        // Its images are prepared next; the fake's build fails.
        ("aw", Some(manifest), true, "build"),
    ] {
        let name = format!("{leader}-{}-{approved}", manifest.is_some());
        let root = s.work().join(&name);
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        for agent in ["aw", "codex"] {
            std::fs::write(
                root.join(format!(".awman/Dockerfile.{agent}")),
                "FROM scratch\n",
            )
            .unwrap();
        }
        if let Some(text) = manifest {
            std::fs::write(root.join("aw.toml"), text).unwrap();
        }
        if approved {
            crate::command::aw_manifest::approve(
                &crate::command::aw_manifest::engine(&s),
                &Session::open_at_directory_root(
                    root.clone(),
                    awman::data::session::SessionOpenOptions {
                        env: Some(env.clone()),
                        ..Default::default()
                    },
                )
                .unwrap(),
                &mut Default::default(),
            );
        }
        let config = s.work().join(format!("{name}.json"));
        std::fs::write(
            &config,
            serde_json::json!({"workflows":{"dynamic":{"agentsToModels":{"aw":["m"]}}}})
                .to_string(),
        )
        .unwrap();
        let task_dir = s.awman_home().join(format!("squad/tasks/{name}/workspace"));
        std::fs::create_dir_all(&task_dir).unwrap();
        let run_log_dir = s.work().join(format!("{name}-logs"));
        std::fs::create_dir_all(&run_log_dir).unwrap();
        let mut task =
            super::prerequisites::task(&name, &root, awman::data::fs::MountScope::Directory);
        task.agent = Some(leader.into());
        let outcome = evaluator
            .evaluate(EvaluationRequest {
                task_config: Box::new(ConfigFile::load(&config, FileKind::Task).unwrap()),
                cancel: tokio_util::sync::CancellationToken::new(),
                task,
                run_id: awman::data::ids::RunId::new(),
                task_dir,
                run_log_dir,
                guidance: None,
                progress: Arc::new(NoRunProgress),
            })
            .await;
        let EvaluationOutcome::Failed { error, .. } = &outcome else {
            panic!("{name}: the run must fail")
        };
        assert!(error.contains(reason), "{name}: {error}");
        assert_eq!(built(), approved, "{name}: {:?}", docker.calls());
    }
    assert!(host_aw.calls().is_empty());
}
