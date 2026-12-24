use super::scenarios;
use crate::support::{
    self,
    backend::{Backend, BackendKind},
};

#[tokio::test(flavor = "multi_thread")]
async fn status_advertises_api_init() {
    let s = support::sandbox("command::daemon::status_advertises_api_init");
    let _host_agents = scenarios::prepare(&s);
    let backend = Backend::start(BackendKind::Daemon, &s).await;
    let status = backend
        .client()
        .call(&awman::command::commands::daemon::actions::Request::get(
            "/v1/status",
        ))
        .await
        .unwrap();
    let capabilities = status["capabilities"].as_array().unwrap();
    assert_eq!(
        capabilities
            .iter()
            .filter(|value| **value == "api_init")
            .count(),
        1,
        "{status}"
    );
    backend.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn catalogue_explains_each_command_before_execution() {
    let s = support::sandbox("command::daemon::catalogue_explains_each_command_before_execution");
    let host_agents = scenarios::prepare(&s);
    let backend = Backend::start(BackendKind::Daemon, &s).await;
    scenarios::catalogue_explains_each_command_before_execution(&backend, &s).await;
    scenarios::assert_no_host_agents(&host_agents);
    backend.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn config_edits_are_durable_and_invalid_values_are_atomic() {
    let s =
        support::sandbox("command::daemon::config_edits_are_durable_and_invalid_values_are_atomic");
    let host_agents = scenarios::prepare(&s);
    let backend = Backend::start(BackendKind::Daemon, &s).await;
    scenarios::config_edits_are_durable_and_invalid_values_are_atomic(&backend, &s).await;
    scenarios::assert_no_host_agents(&host_agents);
    backend.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_preflight_is_read_only_and_missing_work_is_typed() {
    let s = support::sandbox(
        "command::daemon::workflow_preflight_is_read_only_and_missing_work_is_typed",
    );
    let host_agents = scenarios::prepare(&s);
    let backend = Backend::start(BackendKind::Daemon, &s).await;
    scenarios::workflow_preflight_is_read_only_and_missing_work_is_typed(&backend, &s).await;
    scenarios::assert_no_host_agents(&host_agents);
    backend.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_workspace_refusals_are_typed_and_precede_launch() {
    let s = support::sandbox(
        "command::daemon::read_only_workspace_refusals_are_typed_and_precede_launch",
    );
    let host_agents = scenarios::prepare(&s);
    let backend = Backend::start(BackendKind::Daemon, &s).await;
    scenarios::read_only_workspace_refusals_are_typed_and_precede_launch(&backend, &s).await;
    scenarios::assert_no_host_agents(&host_agents);
    backend.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_task_editor_uses_authoritative_daemon_definition() {
    use awman::command::commands::squad::client::DaemonSquadClient;
    use awman::data::fs::{DataPaths, SquadPaths};
    let sandbox =
        support::sandbox("command::daemon::squad_task_editor_uses_authoritative_daemon_definition");
    let env = crate::squad::task_editor::configure(&sandbox);
    let paths = SquadPaths::from_env(&env).unwrap();
    let db = DataPaths::from_env(&env).unwrap().db_path();
    // Simulate stopping after publishing a new configuration and before
    // inserting the task row. Startup must roll it back.
    let store = awman::data::fs::TaskStore::open(&db).unwrap();
    store.migrate().unwrap();
    let interrupted_file = paths.task_config_file("interrupted").unwrap();
    std::fs::create_dir_all(interrupted_file.parent().unwrap()).unwrap();
    store
        .begin_definition_save(&awman::data::fs::task_store::TaskSaveJournal {
            save_id: awman::data::squad_task_editor::TaskSaveId::new(),
            task_name: "interrupted".into(),
            kind: awman::data::fs::task_store::TaskSaveKind::Create,
            prior_config: None,
        })
        .unwrap();
    std::fs::write(
        &interrupted_file,
        r#"{"workflows":{"dynamic":{"agentsToModels":{"claude":["candidate"]}}}}"#,
    )
    .unwrap();
    drop(store);
    let backend = Backend::start(BackendKind::Daemon, &sandbox).await;
    assert!(
        !interrupted_file.exists(),
        "daemon startup did not undo the interrupted create"
    );
    let gateway = DaemonSquadClient::new(backend.client().clone());
    crate::squad::task_editor::journey(&gateway, &paths, &db).await;
    backend.shutdown().await;
    sandbox.finish();
}
