//! A live-command fixture must cross startup recovery before arranging state
//! that would otherwise correctly be classified as an interrupted command.
use crate::support;
use awman::command::daemon_runtime::{DaemonBootstrap, DaemonRuntime};
use awman::data::command_status::CommandStatus;
use awman::data::config::file::{global_config_path, ConfigFile, FileKind};
use awman::data::daemon_state::StopMode;
use awman::data::ids::{CommandId, WorkerSessionId};
use awman_test_support::{fakes::docker_cli_baseline, wait_for_async};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn a_live_command_arranged_after_recovery_is_not_recovered_as_interrupted() {
    let sandbox = support::sandbox(
        "daemon::recovery_readiness::a_live_command_arranged_after_recovery_is_not_recovered_as_interrupted",
    );
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    docker_cli_baseline(&docker);
    let env = support::env_snapshot(&sandbox);
    let config = ConfigFile::from_value(
        json!({"runtime":{"kind":"docker"},"agents":{"auth":{"refresh":{"enabled":false}}},
            "daemon":{"features":{"engine":{"enabled":false},"squad":{"enabled":false},
                "worker":{"enabled":true,"push":{"enabled":true}}}}}),
        FileKind::Global,
    )
    .unwrap();
    let file = global_config_path(&env).unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, serde_json::to_vec(&config.to_value()).unwrap()).unwrap();
    let (daemon, claim) = DaemonRuntime::bootstrap(DaemonBootstrap {
        env,
        set: Default::default(),
        push_frontend_factory: awman::frontend::api::ApiFrontendFactory,
        terminal_hub: Arc::new(awman::engine::daemon::core::TerminalHub::new(
            Default::default(),
        )),
        engine_presentation: Arc::new(awman::command::instance::frontend::PlainPresentation),
    })
    .await
    .unwrap();
    claim.finish();
    let pull = daemon.pull_handle().unwrap();
    // On this current-thread runtime the newly spawned pool cannot run until
    // we yield. This makes the original fixture's ordering deterministic.
    assert!(!pull.initial_recovery_complete());
    wait_for_async(
        "initial worker recovery",
        Duration::from_secs(10),
        || async { pull.initial_recovery_complete().then_some(()) },
    )
    .await;
    let worker = daemon.worker();
    let store = &worker.store;
    let session = WorkerSessionId::new();
    let command = CommandId::new();
    store
        .insert_session(
            session.as_str(),
            sandbox.work().to_str().unwrap(),
            &awman_time::Utc::now().to_rfc3339(),
        )
        .unwrap();
    store
        .with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE sessions SET setup_status = 'cloning_repository'",
                [],
            )?)
        })
        .unwrap();
    let log = worker
        .paths
        .command_log_path(session.as_str(), command.as_str());
    store
        .enqueue_command(
            command.as_str(),
            session.as_str(),
            "exec prompt",
            r#"["say hello"]"#,
            log.to_str().unwrap(),
        )
        .unwrap();
    store
        .with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE commands SET status = 'running', worker_id = 'worker-stuck'",
                [],
            )?)
        })
        .unwrap();
    tokio::task::yield_now().await;
    let status = store.get_command(command.as_str()).unwrap().unwrap().status;
    daemon.shutdown(StopMode::Now).await;
    drop(pull);
    drop(daemon);
    sandbox.finish();
    assert_eq!(status, CommandStatus::Running);
}
