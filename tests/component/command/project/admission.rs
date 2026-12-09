//! Production target service and durable worker dequeue, using a recording runtime.
use awman::{
    command::{
        commands::api_server::{CommandCanceller, TokenRegistry},
        daemon_api::worker::WorkerApi,
        project::admission::*,
    },
    data::{
        api_lifecycle_store::CommandLifecycleStore,
        fs::{api_db::SqliteSessionStore, ApiPaths},
        project::admission::{store::AdmissionStore, *},
        session_manager::SessionManager,
    },
};
use std::sync::Arc;

fn fixture(
    s: &awman_test_support::TestSandbox,
) -> (
    WorkerApi,
    awman::data::session::Session,
    awman::command::session_create::SessionCreatePolicy,
    Arc<super::chat_exec::Runtime>,
) {
    let mut f = super::launch_plan::fixture(s, true, false);
    let roots: Vec<_> = f.pin.bindings.iter().map(|b| b.host_root.clone()).collect();
    let config = serde_json::json!({"agents":{"default":"codex","auth":{"mode":"none","refresh":{"enabled":false}}},"daemon":{"features":{"worker":{"enabled":true,"push":{"enabled":true,"workDirs":{"allow":roots}}}}}});
    let path = awman::data::config::file::global_config_path(&f.env).unwrap();
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    f.session.reload_config().unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(s, &f.session, runtime.clone());
    let policy = awman::command::session_create::SessionCreatePolicy::new(roots.clone(), s.work());
    let seed = target_seed(&engines, &policy, f.pin.project_id, None, None).unwrap();
    let store = Arc::new(SqliteSessionStore::open(&s.work()).unwrap());
    let paths = ApiPaths::from_env(&f.env).unwrap();
    let sessions = Arc::new(SessionManager::in_memory(f.env.clone()));
    let id = "sess_12345678901234567890123456789012";
    store
        .insert_session(
            id,
            seed.working_dir().to_str().unwrap(),
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
    sessions.insert_with_key(id, seed.clone()).unwrap();
    let lifecycle = CommandLifecycleStore::open(store.clone()).unwrap();
    let tokens = Arc::new(TokenRegistry::new());
    let api = WorkerApi {
        live_config: Default::default(),
        settings_tx: None,
        canceller: CommandCanceller::new(
            store.clone(),
            lifecycle.clone(),
            tokens.clone(),
            tokens.clone(),
        ),
        store,
        lifecycle_store: lifecycle,
        setup_cancels: tokens,
        paths,
        workdirs: roots,
        workdir_roots: Vec::new(),
        started_at: std::time::Instant::now(),
        setup_stopping: Default::default(),
        task_handles: Default::default(),
        engines,
        sessions,
        event_buses: Default::default(),
        setup_buses: Default::default(),
    };
    (api, seed, policy, runtime)
}
fn service() -> ProjectAdmissions {
    ProjectAdmissions::new(AdmissionCaller {
        principal: "owner".into(),
        local_owner: true,
    })
}
fn request() -> ProjectAdmissionRequest {
    serde_json::from_value(serde_json::json!({"agents":["codex"]})).unwrap()
}
fn enqueue(token: String) -> ProjectEnqueueRequest {
    ProjectEnqueueRequest {
        admission_token: token,
        session_id: "sess_12345678901234567890123456789012".into(),
        prompt: "inspect the project".into(),
    }
}

#[tokio::test]
async fn empty_writable_settings_do_not_admit_late_host_configuration() {
    let s = crate::support::sandbox(
        "command::project::admission::empty_writable_settings_do_not_admit_late_host_configuration",
    );
    let (api, seed, _, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let issued = service().issue(&api, project, request()).await.unwrap();
    std::fs::create_dir_all(s.home().join(".codex")).unwrap();
    std::fs::write(s.home().join(".codex/config.toml"), "model = 'late'\n").unwrap();
    let error = service()
        .enqueue(&api, project, enqueue(issued.admission_token))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_admission_unsupported");
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[cfg(not(windows))]
#[tokio::test]
async fn target_enqueue_restart_dequeue_and_replay_checks_use_the_sealed_plan() {
    let s = crate::support::sandbox("command::project::admission::target_enqueue_restart_dequeue_and_replay_checks_use_the_sealed_plan");
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let response = service().issue(&api, project, request()).await.unwrap();
    assert!(response.admission_token.starts_with("awpa_"));
    let job = service()
        .enqueue(&api, project, enqueue(response.admission_token.clone()))
        .await
        .unwrap();
    let replay = service()
        .enqueue(&api, project, enqueue(response.admission_token))
        .await
        .unwrap_err();
    assert_eq!(replay.code(), "project_admission_replayed");
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    // Reopened session and journal model a restart before the first dequeue.
    let restored = target_seed(&api.engines, &policy, project, None, None).unwrap();
    let admitted = dequeue(&restored, &api.engines, &policy, &cmd)
        .unwrap()
        .unwrap();
    assert_eq!(admitted.snapshot.run_id(), response.run_id);
    admitted
        .recheck_launch(
            &api.engines,
            &awman::data::session::AgentName::new("codex").unwrap(),
        )
        .unwrap();
    assert_eq!(
        dequeue(&restored, &api.engines, &policy, &cmd)
            .err()
            .unwrap()
            .code(),
        "project_admission_replayed"
    );
    let built = awman::command::project::admission::queue::build(
        admitted,
        &cmd,
        api.engines.clone(),
        Default::default(),
        api.paths.command_output_dir(&cmd.session_id, &cmd.id),
        awman::command::dispatch::catalogue::FrontendKind::Daemon {
            feature: awman::data::daemon_state::FeatureName::Worker,
            listener: awman::data::daemon_state::CommandListener::Local,
        },
    )
    .unwrap();
    let error = built
        .run_with_frontend(super::chat_exec::frontend("exec prompt"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("captured project launch"),
        "{error}"
    );
    assert_eq!(runtime.launches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn revoke_forgery_expiry_and_changed_source_are_refused_before_start() {
    let s = crate::support::sandbox("command::project::admission::revoke_forgery_expiry_and_changed_source_are_refused_before_start");
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let response = service().issue(&api, project, request()).await.unwrap();
    let forged = AdmissionToken::from_entropy([42; 32]).expose();
    assert_eq!(
        service()
            .enqueue(&api, project, enqueue(forged))
            .await
            .unwrap_err()
            .code(),
        "project_admission_unknown"
    );
    assert_eq!(
        service()
            .enqueue(
                &api,
                awman::data::project::ProjectId::new(),
                enqueue(response.admission_token.clone())
            )
            .await
            .unwrap_err()
            .code(),
        "project_admission_project_changed"
    );
    let job = service()
        .enqueue(&api, project, enqueue(response.admission_token))
        .await
        .unwrap();
    service()
        .revoke(
            &api,
            project,
            ProjectRevokeRequest {
                revoke_run: response.run_id,
            },
        )
        .unwrap();
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        dequeue(&seed, &api.engines, &policy, &cmd)
            .err()
            .unwrap()
            .code(),
        "project_admission_revoked"
    );
    let mut expired = request();
    expired.queue_deadline = Some(1);
    assert_eq!(
        service()
            .issue(&api, project, expired)
            .await
            .unwrap_err()
            .code(),
        "project_admission_expired"
    );
    let next = service().issue(&api, project, request()).await.unwrap();
    let source = &seed.project().unwrap().bindings[1].host_root;
    let old = source.with_extension("old");
    std::fs::rename(source, &old).unwrap();
    std::fs::create_dir(source).unwrap();
    assert!(service()
        .enqueue(&api, project, enqueue(next.admission_token))
        .await
        .is_err());
    assert!(runtime.launches.lock().unwrap().is_empty());
    assert!(AdmissionStore::from_env(seed.env())
        .unwrap()
        .for_job(&cmd.id)
        .unwrap()
        .is_some());
}
#[tokio::test]
async fn api_key_needs_owner_adoption_and_client_authority_is_not_accepted() {
    let s = crate::support::sandbox("command::project::admission::api_key_needs_owner_adoption_and_client_authority_is_not_accepted");
    let (api, seed, _, runtime) = fixture(&s);
    let error = ProjectAdmissions::new(AdmissionCaller {
        principal: "key:ci".into(),
        local_owner: false,
    })
    .issue(&api, seed.project().unwrap().project_id, request())
    .await
    .unwrap_err();
    assert_eq!(error.code(), "project_admission_adoption_required");
    assert!(serde_json::from_value::<ProjectAdmissionRequest>(
        serde_json::json!({"workdir":"/etc"})
    )
    .is_err());
    assert!(runtime.launches.lock().unwrap().is_empty());
}

mod changed_image;
#[tokio::test]
async fn changed_immutable_image_and_launch_revocation_never_start_an_agent() {
    let s = crate::support::sandbox("command::project::admission::changed_immutable_image_and_launch_revocation_never_start_an_agent");
    let (mut api, seed, policy, runtime) = fixture(&s);
    let image = Arc::new(changed_image::ChangedImage {
        inner: runtime.clone(),
        changed: Default::default(),
    });
    api.engines.runtime = image.clone();
    api.engines.agent_engine = Arc::new(awman::engine::agent::AgentEngine::new(
        api.engines.overlay_engine.clone(),
        image.clone(),
    ));
    let project = seed.project().unwrap().project_id;
    let admitted = service().issue(&api, project, request()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(admitted.admission_token))
        .await
        .unwrap();
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    image
        .changed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(dequeue(&seed, &api.engines, &policy, &cmd).is_err());
    image
        .changed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let run = dequeue(&seed, &api.engines, &policy, &cmd)
        .unwrap()
        .unwrap();
    service()
        .revoke(
            &api,
            project,
            ProjectRevokeRequest {
                revoke_run: admitted.run_id,
            },
        )
        .unwrap();
    assert_eq!(
        run.recheck_launch(
            &api.engines,
            &awman::data::session::AgentName::new("codex").unwrap()
        )
        .unwrap_err()
        .code(),
        "project_admission_revoked"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn persisted_expiry_and_current_root_revocation_fail_before_launch() {
    let s = crate::support::sandbox("command::project::admission::persisted_expiry_and_current_root_revocation_fail_before_launch");
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let admission = service().issue(&api, project, request()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(admission.admission_token))
        .await
        .unwrap();
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    // Advance persisted issue time without sleeping or injecting a process clock.
    let path = awman::data::fs::data_paths::data_home(seed.env())
        .unwrap()
        .join("project-admissions/journal.json");
    let mut journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    journal["records"][0]["record"]["issued_at"] = serde_json::json!(1);
    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert_eq!(
        dequeue(&seed, &api.engines, &policy, &cmd)
            .err()
            .unwrap()
            .code(),
        "project_admission_expired"
    );

    let admission = service().issue(&api, project, request()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(admission.admission_token))
        .await
        .unwrap();
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    let run = dequeue(&seed, &api.engines, &policy, &cmd)
        .unwrap()
        .unwrap();
    let path = awman::data::config::file::global_config_path(seed.env()).unwrap();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["daemon"]["features"]["worker"]["push"]["workDirs"]["allow"] = serde_json::json!([]);
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(run
        .recheck_launch(
            &api.engines,
            &awman::data::session::AgentName::new("codex").unwrap()
        )
        .is_err());
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_keychain_delivery_is_refused_at_issue() {
    let s = crate::support::sandbox(
        "command::project::admission::live_keychain_delivery_is_refused_at_issue",
    );
    let (api, seed, policy, runtime) = fixture(&s);
    let path = awman::data::config::file::global_config_path(seed.env()).unwrap();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["agents"]["auth"]["mode"] = serde_json::json!("keychain");
    let mut engines = api.engines.clone();
    engines.global_config = Arc::new(serde_json::from_value(config).unwrap());
    let seed = target_seed(
        &engines,
        &policy,
        seed.project().unwrap().project_id,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        service()
            .issue_prepared(&seed, &engines, &policy, request())
            .unwrap_err()
            .code(),
        "project_admission_unsupported"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
}

/// Queued skills are not frozen: a selected skill added after the token was
/// issued must stop the job, at dequeue and again at launch.
#[tokio::test]
async fn a_skill_added_after_admission_never_reaches_a_queued_agent() {
    let s = crate::support::sandbox(
        "command::project::admission::a_skill_added_after_admission_never_reaches_a_queued_agent",
    );
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let codex = awman::data::session::AgentName::new("codex").unwrap();
    let skills = awman::data::fs::SkillDirs::from_setup_root(
        seed.env(),
        &seed.project().unwrap().setup_root,
    )
    .unwrap()
    .repo_dir()
    .unwrap();
    let add_skill = || {
        std::fs::create_dir_all(skills.join("late")).unwrap();
        std::fs::write(skills.join("late/SKILL.md"), "added after admission").unwrap();
    };

    let mut commands = Vec::new();
    for _ in 0..2 {
        let issued = service().issue(&api, project, request()).await.unwrap();
        let job = service()
            .enqueue(&api, project, enqueue(issued.admission_token))
            .await
            .unwrap();
        commands.push(
            api.store
                .get_command(job["id"].as_str().unwrap())
                .unwrap()
                .unwrap(),
        );
    }
    // Added after dequeue, before the launch resolves its options.
    let admitted = dequeue(&seed, &api.engines, &policy, &commands[0])
        .unwrap()
        .unwrap();
    add_skill();
    assert_eq!(
        admitted
            .recheck_launch(&api.engines, &codex)
            .unwrap_err()
            .code(),
        "project_admission_unsupported"
    );
    let built = awman::command::project::admission::queue::build(
        admitted,
        &commands[0],
        api.engines.clone(),
        Default::default(),
        api.paths
            .command_output_dir(&commands[0].session_id, &commands[0].id),
        awman::command::dispatch::catalogue::FrontendKind::Daemon {
            feature: awman::data::daemon_state::FeatureName::Worker,
            listener: awman::data::daemon_state::CommandListener::Local,
        },
    )
    .unwrap();
    assert!(built
        .run_with_frontend(super::chat_exec::frontend("exec prompt"))
        .await
        .is_err());
    // Added while the job waited in the queue.
    assert_eq!(
        dequeue(&seed, &api.engines, &policy, &commands[1])
            .err()
            .unwrap()
            .code(),
        "project_admission_unsupported"
    );
    // And a new admission is refused while the directory exists.
    assert_eq!(
        service()
            .issue(&api, project, request())
            .await
            .unwrap_err()
            .code(),
        "project_admission_unsupported"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
}

/// Deliveries that are not frozen into the snapshot refuse admission outright.
#[tokio::test]
async fn unfrozen_environment_and_directory_delivery_is_refused_at_issue() {
    let s = crate::support::sandbox(
        "command::project::admission::unfrozen_environment_and_directory_delivery_is_refused_at_issue",
    );
    let (api, seed, policy, runtime) = fixture(&s);
    let path = awman::data::config::file::global_config_path(seed.env()).unwrap();
    let base: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let directory = format!("dir({}:/mnt/extra:ro)", s.work().display());
    for overlay in ["env(PROJECT_JOB_TOKEN)", "skill(*)", directory.as_str()] {
        let mut config = base.clone();
        config["overlays"] = serde_json::json!([overlay]);
        let mut engines = api.engines.clone();
        engines.global_config = Arc::new(serde_json::from_value(config).unwrap());
        let seed = target_seed(
            &engines,
            &policy,
            seed.project().unwrap().project_id,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            service()
                .issue_prepared(&seed, &engines, &policy, request())
                .unwrap_err()
                .code(),
            "project_admission_unsupported",
            "{overlay}"
        );
    }
    assert!(runtime.launches.lock().unwrap().is_empty());
}

/// Review finding M7: a narrowing visible only in the daemon's live
/// configuration (the engines the job was dequeued with) still narrows the
/// last checkpoint; the configuration on disk cannot widen it back.
#[tokio::test]
async fn a_live_only_narrowing_after_dequeue_refuses_the_launch() {
    use awman::data::config::file::{ConfigFile, FileKind};
    let s = crate::support::sandbox(
        "command::project::admission::a_live_only_narrowing_after_dequeue_refuses_the_launch",
    );
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let admission = service().issue(&api, project, request()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(admission.admission_token))
        .await
        .unwrap();
    let cmd = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    let run = dequeue(&seed, &api.engines, &policy, &cmd)
        .unwrap()
        .unwrap();
    let codex = awman::data::session::AgentName::new("codex").unwrap();
    // The disk configuration still allows every root.
    run.recheck_launch(&api.engines, &codex).unwrap();
    let path = awman::data::config::file::global_config_path(seed.env()).unwrap();
    let mut narrowed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    narrowed["daemon"]["features"]["worker"]["push"]["workDirs"]["allow"] = serde_json::json!([]);
    let mut live = api.engines.clone();
    live.global_config = Arc::new(ConfigFile::from_value(narrowed, FileKind::Global).unwrap());
    assert!(run.recheck_launch(&live, &codex).is_err());
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[cfg(not(windows))]
#[tokio::test]
async fn a_sealed_prompt_job_cannot_be_reinterpreted_as_a_queued_workflow() {
    let s = crate::support::sandbox("command::project::admission::a_sealed_prompt_job_cannot_be_reinterpreted_as_a_queued_workflow");
    let (api, seed, policy, runtime) = fixture(&s);
    let project = seed.project().unwrap().project_id;
    let response = service().issue(&api, project, request()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(response.admission_token))
        .await
        .unwrap();
    let mut command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    let admitted = dequeue(&seed, &api.engines, &policy, &command)
        .unwrap()
        .unwrap();
    command.subcommand = "exec workflow".into();
    let error = awman::command::project::admission::queue::build(
        admitted,
        &command,
        api.engines.clone(),
        Default::default(),
        s.work().join("outputs"),
        awman::command::dispatch::catalogue::FrontendKind::Daemon {
            feature: awman::data::daemon_state::FeatureName::Worker,
            listener: awman::data::daemon_state::CommandListener::Local,
        },
    )
    .err()
    .expect("a prompt-only admission cannot authorize a workflow");
    assert_eq!(error.code(), "project_admission_unsupported");
    assert!(runtime.launches.lock().unwrap().is_empty());
    drop(api);
    s.finish();
}
