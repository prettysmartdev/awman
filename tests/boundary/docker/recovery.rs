//! A container of a dead daemon that ignores SIGTERM: the next daemon starts
//! without waiting for it, keeps its cleanup pending while it lives, and
//! removes it in the background.
use super::engine::{Cleanup, Engine};
use crate::support;
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::command::daemon_runtime::{DaemonBootstrap, DaemonRuntime};
use awman::data::command_cleanups::CommandCleanupStore;
use awman::data::command_status::CommandStatus;
use awman::data::config::file::{global_config_path, ConfigFile, FileKind};
use awman::data::daemon_state::StopMode;
use awman::data::fs::{api_db::SqliteSessionStore, api_paths::ApiPaths};
use awman::data::ids::{CommandId, WorkerSessionId};
use awman_test_support::wait_for_async;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_that_ignores_sigterm_does_not_hold_the_start_and_is_removed() {
    let mut sandbox = support::sandbox(
        "docker::recovery::a_container_that_ignores_sigterm_does_not_hold_the_start_and_is_removed",
    );
    let engine = Engine::grant(&mut sandbox);
    let base = engine.base_image();
    let env = engine.snapshot();
    let config = ConfigFile::from_value(
        json!({"runtime":{"kind":"docker"},"agents":{"auth":{"refresh":{"enabled":false}}},
            "daemon":{"features":{"squad":{"envPersistence":"none"},
                "worker":{"enabled":true,"push":{"enabled":true}}}}}),
        FileKind::Global,
    )
    .unwrap();
    let file = global_config_path(&env).unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, serde_json::to_vec(&config.to_value()).unwrap()).unwrap();

    // What a daemon leaves that dies while a prompt runs.
    let paths = ApiPaths::from_env(&env).unwrap();
    std::fs::create_dir_all(paths.root()).unwrap();
    let store = Arc::new(SqliteSessionStore::open_from_paths(&paths).unwrap());
    let (session, command) = (WorkerSessionId::new(), CommandId::new());
    store
        .insert_session(
            session.as_str(),
            engine.sandbox.work().to_str().unwrap(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
    store
        .enqueue_command(
            command.as_str(),
            session.as_str(),
            "exec prompt",
            r#"["say hello"]"#,
            paths
                .command_log_path(session.as_str(), command.as_str())
                .to_str()
                .unwrap(),
        )
        .unwrap();
    assert!(store.claim_next_command("worker-dead").unwrap().is_some());
    let cleanup = Cleanup::new(&engine);
    let name = format!("{}0001", command_container_prefix(command.as_str()));
    cleanup.container(&name);
    engine.run_ok(&[
        "run",
        "-d",
        "--label",
        &cleanup.owner_label(),
        "--name",
        &name,
        &base,
        "sh",
        "-c",
        "trap '' TERM; while :; do sleep 1; done",
    ]);

    let started = Instant::now();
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
    // Its SIGTERM grace alone is 10 s.
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    let cleanups = CommandCleanupStore::new(store.clone());
    assert!(engine.container_exists(&name));
    assert!(cleanups.get(&command).unwrap().is_some());
    let row = store.get_command(command.as_str()).unwrap().unwrap();
    assert_eq!(row.status, CommandStatus::Error);
    assert!(row.cleanup_pending);

    wait_for_async("the cleanup is over", Duration::from_secs(90), || async {
        cleanups.get(&command).unwrap().is_none().then_some(())
    })
    .await;
    assert!(!engine.container_exists(&name));
    daemon.shutdown(StopMode::Now).await;
    drop(cleanup);
    sandbox.finish();
}
