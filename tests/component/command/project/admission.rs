//! Production target service and durable worker dequeue, using a recording runtime.
use awman::{
    command::{
        commands::api_server::{CommandCanceller, TokenRegistry},
        daemon_api::worker::WorkerApi,
        project::admission::*,
        session_leases::{LeaseParts, SessionLeases},
    },
    data::{
        api_lifecycle_store::CommandLifecycleStore,
        fs::{api_db::SqliteSessionStore, ApiPaths},
        project::admission::{store::AdmissionStore, *},
        session_manager::SessionManager,
    },
};
use std::sync::{atomic::AtomicBool, Arc};

fn fixture(
    s: &awman_test_support::TestSandbox,
) -> (
    WorkerApi,
    awman::data::session::Session,
    awman::command::session_create::SessionCreatePolicy,
    Arc<super::chat_exec::Runtime>,
) {
    fixture_for(s, false)
}
fn fixture_for(
    s: &awman_test_support::TestSandbox,
    docker_adapter: bool,
) -> (
    WorkerApi,
    awman::data::session::Session,
    awman::command::session_create::SessionCreatePolicy,
    Arc<super::chat_exec::Runtime>,
) {
    fixture_with_setup(s, docker_adapter, true, None)
}
fn fixture_with_setup(
    s: &awman_test_support::TestSandbox,
    docker_adapter: bool,
    project_owned: bool,
    setup_dir: Option<&str>,
) -> (
    WorkerApi,
    awman::data::session::Session,
    awman::command::session_create::SessionCreatePolicy,
    Arc<super::chat_exec::Runtime>,
) {
    let mut f = super::launch_plan::fixture(s, project_owned, false);
    let roots: Vec<_> = f.pin.bindings.iter().map(|b| b.host_root.clone()).collect();
    let mut config = serde_json::json!({"agents":{"default":"codex","auth":{"mode":"none","refresh":{"enabled":false}}},"daemon":{"features":{"worker":{"enabled":true,"push":{"enabled":true,"workDirs":{"allow":roots}}}}}});
    if let Some(dir) = setup_dir {
        config["skills"] = serde_json::json!({"setupDir": dir});
    }
    let path = awman::data::config::file::global_config_path(&f.env).unwrap();
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    f.session.reload_config().unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = if docker_adapter {
        awman::command::dispatch::Engines::for_env(f.env.clone()).unwrap()
    } else {
        super::chat_exec::engines(s, &f.session, runtime.clone())
    };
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
    let canceller = CommandCanceller::new(
        store.clone(),
        lifecycle.clone(),
        tokens.clone(),
        tokens.clone(),
    );
    let leases = SessionLeases::new(LeaseParts {
        store: store.clone(),
        lifecycle_store: lifecycle.clone(),
        lifecycle: awman::command::commands::api_server::ApiSessionLifecycle::new(
            store.clone(),
            engines.clone(),
            sessions.clone(),
            paths.clone(),
        ),
        canceller: canceller.clone(),
        setups: tokens.clone(),
        engines: engines.clone(),
        paths: paths.clone(),
    })
    .unwrap();
    let api = WorkerApi {
        live_config: Default::default(),
        settings_tx: None,
        canceller,
        leases,
        store,
        lifecycle_store: lifecycle,
        setup_cancels: tokens,
        paths,
        workdirs: roots,
        workdir_roots: Vec::new(),
        started_at: std::time::Instant::now(),
        setup_stopping: Default::default(),
        snapshots: Default::default(),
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

#[tokio::test]
async fn queued_antigravity_with_only_onboarding_state_is_still_refused() {
    let s = crate::support::sandbox(
        "command::project::admission::queued_antigravity_with_only_onboarding_state_is_still_refused",
    );
    let (api, seed, _, runtime) = fixture(&s);
    let onboarding = s
        .home()
        .join(".gemini/antigravity-cli/cache/onboarding.json");
    std::fs::create_dir_all(onboarding.parent().unwrap()).unwrap();
    std::fs::write(&onboarding, r#"{"onboardingComplete":true}"#).unwrap();
    let request = serde_json::from_value(serde_json::json!({"agents":["antigravity"]})).unwrap();
    let error = service()
        .issue(&api, seed.project().unwrap().project_id, request)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_admission_unsupported", "{error}");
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
    // Cancellation during revalidation must not consume the one-shot job.
    let stopped = dequeue(
        &restored,
        &api.engines,
        &policy,
        &cmd,
        &AtomicBool::new(true),
    );
    assert!(matches!(
        stopped,
        Err(awman::command::error::CommandError::Aborted)
    ));
    let admitted = dequeue(
        &restored,
        &api.engines,
        &policy,
        &cmd,
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    assert_eq!(admitted.snapshot.run_id(), response.run_id);
    admitted
        .recheck_launch(
            &api.engines,
            &awman::data::session::AgentName::new("codex").unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(
        dequeue(
            &restored,
            &api.engines,
            &policy,
            &cmd,
            &AtomicBool::new(false)
        )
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
        dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false))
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
    assert!(dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false)).is_err());
    image
        .changed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let run = dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false))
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
            &awman::data::session::AgentName::new("codex").unwrap(),
            &AtomicBool::new(false)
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
        dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false))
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
    let run = dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false))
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
            &awman::data::session::AgentName::new("codex").unwrap(),
            &AtomicBool::new(false)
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
            .issue_prepared(&seed, &engines, &policy, request(), &AtomicBool::new(false))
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
    for (owned, configured, folder) in [
        (true, None, ".awman/skills"),
        (false, None, ".codex/skills"),
        (false, None, ".agents/skills"),
        (false, Some("team/skills"), "team/skills"),
    ] {
        let s = crate::support::sandbox(
        "command::project::admission::a_skill_added_after_admission_never_reaches_a_queued_agent",
    );
        let (api, seed, policy, runtime) = fixture_with_setup(&s, false, owned, configured);
        let project = seed.project().unwrap().project_id;
        let codex = awman::data::session::AgentName::new("codex").unwrap();
        // Expected paths are independent of the selector being protected.
        let skills = seed.project().unwrap().setup_root.path().join(folder);
        let assert_refused = |error: awman::command::error::CommandError| {
            assert_eq!(
                error.code(),
                "project_admission_unsupported",
                "{owned}/{folder}: {error}"
            );
            assert!(
                error
                    .to_string()
                    .contains("queued project skills require frozen delivery"),
                "{owned}/{folder}: {error}"
            );
        };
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
        let admitted = dequeue(
            &seed,
            &api.engines,
            &policy,
            &commands[0],
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        add_skill();
        assert_refused(
            admitted
                .recheck_launch(&api.engines, &codex, &AtomicBool::new(false))
                .unwrap_err(),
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
        assert_refused(
            built
                .run_with_frontend(super::chat_exec::frontend("exec prompt"))
                .await
                .unwrap_err(),
        );
        // Added while the job waited in the queue.
        assert_refused(
            dequeue(
                &seed,
                &api.engines,
                &policy,
                &commands[1],
                &AtomicBool::new(false),
            )
            .err()
            .unwrap(),
        );
        // And a new admission is refused while the directory exists.
        assert_refused(service().issue(&api, project, request()).await.unwrap_err());
        // Folder presence itself is unfrozen, including an empty selection.
        std::fs::remove_dir_all(&skills).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        assert_refused(service().issue(&api, project, request()).await.unwrap_err());
        assert!(runtime.launches.lock().unwrap().is_empty());
    }
}

/// WI 0160: a skill folder the agent merely discovers in a bound repository
/// is not awman's delivery, so it never refuses a queued job: issue,
/// enqueue, dequeue and the launch recheck proceed, even when the folder
/// appears after admission; with nothing delivered it is no collision. The selected
/// (frozen) source keeps its admission rule (see the test above).
#[tokio::test]
async fn a_discovered_repository_skill_folder_never_refuses_a_queued_job() {
    let s = crate::support::sandbox(
        "command::project::admission::a_discovered_repository_skill_folder_never_refuses_a_queued_job",
    );
    let (api, seed, policy, runtime) = fixture(&s);
    let pin = seed.project().unwrap().clone();
    let codex = awman::data::session::AgentName::new("codex").unwrap();
    let put = |folder: &std::path::Path, name: &str| {
        std::fs::create_dir_all(folder.join(name)).unwrap();
        std::fs::write(folder.join(name).join("SKILL.md"), "SENTINEL-BODY-0160").unwrap();
    };
    for binding in &pin.bindings {
        put(&binding.host_root.join(".agents/skills"), "discovered");
    }
    let issued = service()
        .issue(&api, pin.project_id, request())
        .await
        .unwrap();
    let job = service()
        .enqueue(&api, pin.project_id, enqueue(issued.admission_token))
        .await
        .unwrap();
    let command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    // A further folder appears while the job waits.
    for binding in &pin.bindings {
        put(&binding.host_root.join(".codex/skills"), "late");
    }
    let admitted = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    admitted
        .recheck_launch(&api.engines, &codex, &AtomicBool::new(false))
        .unwrap();
    // The recording runtime exercises delivery without real platform mounts.
    // Compare the owned output in the same canonical spelling as the mount
    // resolver (including Windows' verbatim path prefix).
    let output = api
        .paths
        .command_output_dir(&command.session_id, &command.id);
    std::fs::create_dir_all(&output).unwrap();
    let output = output.canonicalize().unwrap();
    let built = awman::command::project::admission::queue::build(
        admitted,
        &command,
        api.engines.clone(),
        Default::default(),
        output,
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
    let launches = runtime.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    // A queued job delivers no skills, so a discovered folder shares no
    // delivered name: it is visible, never a collision and never a refusal.
    assert!(
        launches[0].skill_warnings.is_empty(),
        "{:#?}",
        launches[0].skill_warnings
    );
    for binding in &pin.bindings {
        for folder in [".agents/skills", ".codex/skills"] {
            assert!(binding.host_root.join(folder).is_dir());
        }
    }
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
                .issue_prepared(&seed, &engines, &policy, request(), &AtomicBool::new(false))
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
    let run = dequeue(&seed, &api.engines, &policy, &cmd, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    let codex = awman::data::session::AgentName::new("codex").unwrap();
    // The disk configuration still allows every root.
    run.recheck_launch(&api.engines, &codex, &AtomicBool::new(false))
        .unwrap();
    let path = awman::data::config::file::global_config_path(seed.env()).unwrap();
    let mut narrowed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    narrowed["daemon"]["features"]["worker"]["push"]["workDirs"]["allow"] = serde_json::json!([]);
    let mut live = api.engines.clone();
    live.global_config = Arc::new(ConfigFile::from_value(narrowed, FileKind::Global).unwrap());
    assert!(run
        .recheck_launch(&live, &codex, &AtomicBool::new(false))
        .is_err());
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
    let admitted = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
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

#[cfg(not(windows))]
#[tokio::test]
async fn custom_queue_launch_delivers_the_admitted_context_and_rejects_an_opt_out_edit() {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;
    let s = crate::support::sandbox("command::project::admission::custom_queue_launch_delivers_the_admitted_context_and_rejects_an_opt_out_edit");
    let (api, seed, policy, runtime) = fixture(&s);
    let root = seed.project().unwrap().setup_root.path();
    let path = root.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = "schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = ['pi']\nnon_interactive = '--print'\n[image]\ninstall = ['true']\n";
    let pi = AgentName::new("pi").unwrap();
    let approve = |body: &str| {
        std::fs::write(&path, body).unwrap();
        let untrusted = AgentRegistry::load_untrusted(seed.env(), &pi, Some(root)).unwrap();
        AgentRegistry::record_approval(seed.env(), untrusted.definition(), Some(root)).unwrap();
    };
    approve(body);
    let req = || serde_json::from_value(serde_json::json!({"agents":["pi"]})).unwrap();
    let project = seed.project().unwrap().project_id;
    let issued = service().issue(&api, project, req()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(issued.admission_token))
        .await
        .unwrap();
    let command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    let admitted = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    let built = awman::command::project::admission::queue::build(
        admitted,
        &command,
        api.engines.clone(),
        Default::default(),
        api.paths
            .command_output_dir(&command.session_id, &command.id),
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
    {
        let launches = runtime.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        let prompt = launches[0].seeded_prompt.as_deref().unwrap();
        assert!(prompt.starts_with("## Project workspace"), "{prompt}");
        assert_eq!(prompt.matches("## Project workspace").count(), 1);
        assert!(prompt.contains("inspect the project"));
    }
    // A separately queued run must revalidate the exact custom definition.
    let issued = service().issue(&api, project, req()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(issued.admission_token))
        .await
        .unwrap();
    let command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    approve(&format!("{body}[workspace]\nprojects = false\n"));
    let error = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
    .err()
    .unwrap();
    assert_eq!(error.code(), "project_remote_mismatch", "{error}");
    assert!(error.to_string().contains("definition differs"), "{error}");
    assert_eq!(runtime.launches.lock().unwrap().len(), 1);
    let error = service().issue(&api, project, req()).await.unwrap_err();
    assert_eq!(error.code(), "agent_projects_disabled", "{error}");
}

#[cfg(not(windows))]
#[tokio::test]
async fn squad_custom_leader_uses_the_target_admitted_project_view() {
    use awman::{
        command::commands::squad::{evaluation::LocalTaskEvaluator, project},
        data::{
            fs::{MountScope, SquadPaths, Task, TaskStatus},
            ids::{RunId, TaskId},
            session::AgentName,
        },
        engine::{
            agent::registry::AgentRegistry,
            squad::{EvaluationOutcome, EvaluationRequest, TaskEvaluator},
        },
    };
    let mut s = crate::support::sandbox(
        "command::project::admission::squad_custom_leader_uses_the_target_admitted_project_view",
    );
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker.on(&["image", "inspect"]).stdout(&format!(
        r#"[{{"Id":"sha256:{}","Config":{{"Labels":{{}}}},"Size":1}}]"#,
        "a".repeat(64)
    ));
    docker
        .on(&["image", "inspect", "--format"])
        .stdout("HOME=/home/awman\n");
    docker.on(&["run"]).hold_until_released();
    docker
        .on(&["run", "--rm", "--network", "none"])
        .stdout("HOME=/home/awman\n");
    let (api, seed, _, _) = fixture_for(&s, true);
    let root = seed.project().unwrap().setup_root.path();
    let path = root.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "schema=1\ndisplay_name='Pi'\n[run]\ncommand=['pi']\nnon_interactive='--print'\n[modes]\nyolo=['--yolo']\n[image]\ninstall=['true']\n").unwrap();
    std::fs::write(
        root.join(".awman/Dockerfile.pi"),
        "FROM scratch\nRUN true\n",
    )
    .unwrap();
    let pi = AgentName::new("pi").unwrap();
    let untrusted = AgentRegistry::load_untrusted(seed.env(), &pi, Some(root)).unwrap();
    AgentRegistry::record_approval(seed.env(), untrusted.definition(), Some(root)).unwrap();
    let now = awman_time::Utc::now();
    let task = Task {
        id: TaskId::new(),
        name: "custom-project".into(),
        description: "SQUAD_TASK_SENTINEL".into(),
        repo_scope: seed.git_root().into(),
        mount_scope: MountScope::GitRoot,
        overlays: vec![],
        interval_secs: 60,
        status: TaskStatus::Active,
        agent: Some("pi".into()),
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
    let paths = SquadPaths::from_env(seed.env()).unwrap();
    let config = paths.task_config_file(&task.name).unwrap();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        config,
        r#"{"workflows":{"dynamic":{"agentsToModels":{"pi":["model"]}}}}"#,
    )
    .unwrap();
    // Match the scheduler's local task session, rather than an API seed's
    // process-bound global layer, before freezing its admission.
    let mut task_seed =
        awman::command::commands::squad::task_policy::TaskPrerequisitePlan::for_task(&task)
            .open_session(&api.engines, Some(seed.env().clone()))
            .unwrap();
    task_seed
        .set_task_config(
            awman::data::config::ConfigFile::load(
                &paths.task_config_file(&task.name).unwrap(),
                awman::data::config::FileKind::Task,
            )
            .unwrap(),
        )
        .unwrap();
    // Squad owns a task admission, not a reusable API command token.
    let mut reference = seed.project().unwrap().launch_ref("unused".into());
    reference.admission_token = None;
    let admitted = awman::command::worker::project::admit(
        &task_seed,
        &reference,
        &awman::command::project::session::BindingAuthorizer::LocalOwner,
        &api.engines,
        std::slice::from_ref(&pi),
        awman::data::workspace::WorkspaceAccess::ReadWrite,
        awman::data::config::LaunchMode::Stdio,
    )
    .unwrap();
    // The leader launches exactly the immutable image the job was admitted with.
    let admitted_image = admitted.image_tag(&pi).unwrap();
    project::save(seed.env(), &task.id, &admitted.job_spec(serde_json::from_value(serde_json::json!({
        "command":["exec","prompt"], "args":["inspect"], "interaction":"headless", "workspace":{"kind":"local", "workdir": seed.git_root()}
    })).unwrap())).unwrap();
    let task_dir = s.work().join("task-workspace");
    let run_log_dir = s.work().join("run-logs");
    std::fs::create_dir_all(&task_dir).unwrap();
    std::fs::create_dir_all(&run_log_dir).unwrap();
    let evaluator = LocalTaskEvaluator::new(
        api.engines.clone(),
        seed.env().clone(),
        crate::squad::resident::start(
            api.engines.clone(),
            seed.env().clone(),
            Arc::new(awman::data::fs::TaskStore::open(&s.work().join("resident.db")).unwrap()),
        )
        .1,
    );
    let request = EvaluationRequest {
        task_config: Box::new(task_seed.effective_config().layers().task.clone().unwrap()),
        cancel: tokio_util::sync::CancellationToken::new(),
        task,
        run_id: RunId::new(),
        task_dir: task_dir.clone(),
        run_log_dir: run_log_dir.clone(),
        guidance: None,
        progress: Arc::new(awman::engine::squad::evaluator::NoRunProgress),
    };
    let feed = {
        let docker = docker.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                docker.wait_until_held(std::time::Duration::from_secs(10));
                std::fs::write(run_log_dir.join("verdict.json"), r#"{"triggered":true,"reason":"run the custom workflow"}"#).unwrap();
                std::fs::write(task_dir.join("workflow.toml"), "agent='pi'\n[[step]]\nname='generated'\nprompt='must not run in a named project squad'\n").unwrap();
                docker.release();
            }).await
        }
    };
    let (result, delivered) = tokio::join!(evaluator.evaluate(request), feed);
    if let EvaluationOutcome::Failed { error, .. } = &result {
        assert!(delivered.is_ok(), "leader did not start: {error}");
    } else {
        delivered.unwrap();
    }
    let EvaluationOutcome::Failed { error, .. } = result else {
        panic!("a triggered named-project workflow must refuse")
    };
    let expected = awman::command::error::CommandError::SquadProjectWorkflowUnsupported {
        task: "custom-project".into(),
    };
    assert_eq!(error, expected.to_string());
    let calls = docker.calls();
    let launches: Vec<_> = calls
        .iter()
        .filter(|c| c.argv.first().is_some_and(|v| v == "run") && c.argv.iter().any(|v| v == "pi"))
        .collect();
    assert_eq!(launches.len(), 1, "only the leader launched");
    let prompt = launches[0]
        .argv
        .iter()
        .find(|v| v.starts_with("## Project workspace"))
        .expect("leader first prompt");
    assert_eq!(prompt.matches("## Project workspace").count(), 1);
    assert!(prompt.contains("SQUAD_TASK_SENTINEL"));
    assert!(prompt.contains("/workspace/repos/web"));
    assert!(!launches[0].argv.iter().any(|v| v == "--add-dir"));
    assert!(
        launches[0].argv.iter().any(|v| v == &admitted_image),
        "leader must launch the admitted image {admitted_image}: {:?}",
        launches[0].argv
    );
}

/// `settings.host_paths` and queued jobs (WI 0161): with `[]` the definition
/// delivers no host settings, so a queued job is admitted although the host
/// directory holds settings; selecting a host file is refused at issue as
/// any live host configuration is; a job admitted with one selection and
/// dequeued after the selection changed is refused, never launched.
#[tokio::test]
async fn host_paths_decide_queued_admission_and_a_changed_selection_is_refused() {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;
    let s = crate::support::sandbox("command::project::admission::host_paths_decide_queued_admission_and_a_changed_selection_is_refused");
    let (api, seed, policy, runtime) = fixture(&s);
    std::fs::create_dir_all(s.home().join(".pi/agent")).unwrap();
    std::fs::write(s.home().join(".pi/agent/settings.json"), "{}\n").unwrap();
    let root = seed.project().unwrap().setup_root.path();
    let path = root.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = |paths: &str| {
        format!("schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = ['pi']\nnon_interactive = '--print'\n[settings]\nhost_dir = '.pi/agent'\nhost_paths = {paths}\n[image]\ninstall = ['true']\n")
    };
    let pi = AgentName::new("pi").unwrap();
    let approve = |paths: &str| {
        std::fs::write(&path, body(paths)).unwrap();
        let untrusted = AgentRegistry::load_untrusted(seed.env(), &pi, Some(root)).unwrap();
        AgentRegistry::record_approval(seed.env(), untrusted.definition(), Some(root)).unwrap();
    };
    let req = || serde_json::from_value(serde_json::json!({"agents":["pi"]})).unwrap();
    let project = seed.project().unwrap().project_id;

    // A selected host file is live host configuration: refused at issue.
    approve("['settings.json']");
    let error = service().issue(&api, project, req()).await.unwrap_err();
    assert_eq!(error.code(), "project_admission_unsupported", "{error}");

    // Nothing selected: admitted and queued. Windows named-project execution
    // remains unsupported; supported hosts launch with the admitted view.
    approve("[]");
    let issued = service().issue(&api, project, req()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(issued.admission_token))
        .await
        .unwrap();
    let command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    let admitted = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    let built = awman::command::project::admission::queue::build(
        admitted,
        &command,
        api.engines.clone(),
        Default::default(),
        api.paths
            .command_output_dir(&command.session_id, &command.id),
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
    #[cfg(windows)]
    {
        assert_eq!(error.code(), "project_remote_mismatch", "{error}");
        assert!(
            error
                .to_string()
                .contains("unsealed project mount delivery is unsupported at /awman/output"),
            "{error}"
        );
    }
    #[cfg(not(windows))]
    assert!(
        error.to_string().contains("captured project launch"),
        "{error}"
    );
    let expected_launches = usize::from(!cfg!(windows));
    assert_eq!(runtime.launches.lock().unwrap().len(), expected_launches);

    // Queued with `[]`, then the selection changes (and is approved): the
    // frozen definition differs, so the job is refused before any launch.
    let issued = service().issue(&api, project, req()).await.unwrap();
    let job = service()
        .enqueue(&api, project, enqueue(issued.admission_token))
        .await
        .unwrap();
    let command = api
        .store
        .get_command(job["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    // Keep the changed-definition check independent of live host delivery.
    // Windows conservatively treats any existing settings directory as input,
    // even when the newly selected file is absent.
    std::fs::remove_dir_all(s.home().join(".pi/agent")).unwrap();
    approve("['models.json']");
    let error = dequeue(
        &seed,
        &api.engines,
        &policy,
        &command,
        &AtomicBool::new(false),
    )
    .err()
    .expect("a changed selection is refused");
    assert_eq!(error.code(), "project_remote_mismatch", "{error}");
    assert!(error.to_string().contains("definition differs"), "{error}");
    assert_eq!(runtime.launches.lock().unwrap().len(), expected_launches);
}

/// aw needs no exception in queued admission: absent setup and unreviewed
/// repository setup are refused as everywhere, and host setup, which a queued
/// job would deliver live, is refused like any other host configuration.
#[cfg(unix)]
#[tokio::test]
async fn queued_aw_jobs_never_carry_missing_unreviewed_or_live_host_setup() {
    let s = crate::support::sandbox(
        "command::project::admission::queued_aw_jobs_never_carry_missing_unreviewed_or_live_host_setup",
    );
    let (api, seed, _, runtime) = fixture(&s);
    let pin = seed.project().unwrap();
    let request = || serde_json::from_value(serde_json::json!({"agents":["aw"]})).unwrap();
    let error =
        |api, project| async move { service().issue(api, project, request()).await.unwrap_err() };
    assert_eq!(error(&api, pin.project_id).await.code(), "aw_setup_missing");
    let host = s.home().join(".aw/manifests/default.toml");
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    std::fs::write(&host, "[aw]\nmanifest = 1\n").unwrap();
    assert_eq!(
        error(&api, pin.project_id).await.code(),
        "project_admission_unsupported"
    );
    std::fs::remove_dir_all(s.home().join(".aw")).unwrap();
    std::fs::write(
        pin.bindings[0].host_root.join("aw.toml"),
        "[aw]\nmanifest = 1\n",
    )
    .unwrap();
    assert_eq!(
        error(&api, pin.project_id).await.code(),
        "aw_manifest_untrusted"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
}
