use crate::support::{
    self,
    backend::{Backend, BackendKind},
};
use awman::command::commands::daemon::actions::Request;
use std::time::Duration;

/// Guards: 585680c3, f23e75a4, 9eac9cda. Readiness requires an authenticated request to
/// the exact owned endpoint. Two simultaneous daemons must stay disjoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regression_585680c3_f23e75a4_9eac9cda_two_ready_daemons_have_distinct_state() {
    let a = support::sandbox(
        "daemon::lifecycle::regression_585680c3_f23e75a4_9eac9cda_two_ready_daemons_have_distinct_state",
    );
    let b =
        support::sandbox("daemon::lifecycle::regression_585680c3_f23e75a4_9eac9cda_second_owner");
    for sandbox in [&a, &b] {
        let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
        awman_test_support::fakes::docker_cli_baseline(&docker);
    }
    let first = Backend::start(BackendKind::Daemon, &a).await;
    let second = Backend::start(BackendKind::Daemon, &b).await;
    assert_ne!(first.endpoint(), second.endpoint());
    assert_ne!(first.pid(), second.pid());
    for (sandbox, backend) in [(&a, &first), (&b, &second)] {
        let status = support::awman(sandbox)
            .args(["daemon", "status"])
            .envs(&backend.env())
            .deadline(Duration::from_secs(10))
            .run();
        status.assert_success();
        let status = backend
            .client()
            .call(&Request::get("/v1/status"))
            .await
            .unwrap();
        assert_eq!(status["pid"].as_u64(), backend.pid().map(u64::from));
    }
    first.shutdown().await;
    let status = second
        .client()
        .call(&Request::get("/v1/status"))
        .await
        .unwrap();
    assert_eq!(status["pid"].as_u64(), second.pid().map(u64::from));
    second.shutdown().await;
    a.finish();
    b.finish();
}

/// WI 0156 upgrade path: an install that used the web app keeps its config and
/// state files. The daemon starts, says once what it ignores, never binds the
/// old browser listener, and deletes the stale files it can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_web_app_install_upgrades_to_a_working_daemon() {
    let sandbox =
        support::sandbox("daemon::lifecycle::a_web_app_install_upgrades_to_a_working_daemon");
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    let env = support::env_snapshot(&sandbox);
    let config = awman::data::config::file::global_config_path(&env).unwrap();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        serde_json::json!({
            "runtime": {"kind": "docker"},
            "agents": {"auth": {"refresh": {"enabled": false}}},
            "daemon": {
                "features": {
                    "engine": {"enabled": true},
                    "squad": {"envPersistence": "none"},
                },
                "network": {"listeners": {"loopback": {
                    "enabled": true,
                    "listen": "127.0.0.1:9877",
                    "transport": "loopback_http",
                    "features": ["engine"],
                    "allowedOrigins": ["https://awman.prettysmart.dev"],
                }}},
            },
        })
        .to_string(),
    )
    .unwrap();
    let paths = awman::data::fs::DataPaths::from_env(&env).unwrap().daemon();
    awman::data::fs::private_files::create_private_dir(paths.root()).unwrap();
    let [grants, contexts] = paths.retired_web_state_files();
    std::fs::write(&grants, b"not json: nothing reads this any more").unwrap();
    // A directory cannot be removed as a file, and must not stop the start.
    std::fs::create_dir(&contexts).unwrap();

    // A plain command loads the same file several times and warns once.
    let shown = support::awman(&sandbox)
        .args(["config", "show"])
        .deadline(Duration::from_secs(20))
        .run();
    shown.assert_success();
    let warnings = shown.stderr_text();
    assert_eq!(
        warnings.matches("the web app has been removed").count(),
        1,
        "{warnings}"
    );

    let mut daemon = support::awman(&sandbox)
        .args(["daemon", "start"])
        .ready(awman_test_support::Ready::FileExists(
            paths.server_meta_file(),
        ))
        .spawn();
    let client = awman::command::commands::daemon::client::DaemonClient::connect(&env)
        .unwrap()
        .with_timeout(Duration::from_secs(5));
    let status = client.call(&Request::get("/v1/status")).await.unwrap();
    // An enabled listener would be listed here, bound or not.
    assert_eq!(
        status["listeners"]["network"],
        serde_json::json!({}),
        "{status}"
    );
    assert!(!grants.exists(), "the stale grant store was left behind");
    assert!(contexts.is_dir());

    daemon.interrupt();
    assert_eq!(
        daemon.wait(Duration::from_secs(10)),
        awman_test_support::Exit::Code(0)
    );
    let stderr = daemon.stderr_so_far();
    assert_eq!(
        stderr
            .matches("the web app has been removed; ignoring daemon.network.listeners.loopback")
            .count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("launch_contexts.json"), "{stderr}");
    sandbox.finish();
}
