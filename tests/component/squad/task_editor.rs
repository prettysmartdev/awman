use crate::support;
use awman::command::{
    commands::squad::gateway::{LocalTaskGateway, TaskGateway, UpdateTask},
    dispatch::Engines,
};
use awman::data::{
    config::env::EnvSnapshot,
    fs::{DataPaths, SquadPaths, TaskStatus, TaskStore},
    squad_task_editor::*,
};
use awman::engine::squad::{env_state::DaemonEnvState, SchedulerStatus};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

pub(crate) fn configure(sandbox: &awman_test_support::TestSandbox) -> EnvSnapshot {
    let env = support::env_snapshot(sandbox);
    let path = awman::data::config::file::global_config_path(&env).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        serde_json::json!({
            "runtime":{"kind":"docker"},
            "agents":{"auth":{"refresh":{"enabled":false}}},
            "daemon":{"features":{"squad":{"enabled":true,"envPersistence":"none"}}},
            "workflows":{"dynamic":{"agentsToModels":{"claude":["global-model"]}}}
        })
        .to_string(),
    )
    .unwrap();
    env
}

fn saved(outcome: TaskSaveOutcome) -> (awman::data::fs::Task, TaskEditorBaseline) {
    match outcome {
        TaskSaveOutcome::Saved { task, baseline } => (task, *baseline),
        other => panic!("save was refused: {other:?}"),
    }
}

fn save(candidate: TaskEditorCandidate) -> TaskEditorSave {
    TaskEditorSave {
        save_id: TaskSaveId::new(),
        candidate,
    }
}

/// The same production gateway contract runs in-process and over the daemon
/// listener. SQLite's trigger provides a real transaction failure after the
/// gateway publishes its pool file.
pub(crate) async fn journey(gateway: &dyn TaskGateway, paths: &SquadPaths, db: &Path) {
    let new = gateway.editor_open(&TaskEditorTarget::New).await.unwrap();
    let mut candidate = candidate_from_baseline(&new);
    candidate.create.as_mut().unwrap().name = "editor-task".into();
    candidate.description = Change::Set("Multiline\n説明".into());
    candidate.interval = Change::Set("2s".into());
    candidate.overlays = Change::Set(vec!["invalid".into()]);
    candidate.pool = OverrideEdit::Set(vec![TaskPoolAgent {
        agent: "claude".into(),
        models: vec![],
    }]);
    let preview = gateway.editor_preview(&candidate).await.unwrap();
    assert!(!preview.ok);
    for field in [
        TaskEditorField::Interval,
        TaskEditorField::Overlay(0),
        TaskEditorField::Pool(0),
    ] {
        assert!(
            preview.issues.iter().any(|issue| issue.field == field),
            "{:?}",
            preview.issues
        );
    }
    assert!(matches!(
        gateway.editor_save(&save(candidate.clone())).await.unwrap(),
        TaskSaveOutcome::Refused { .. }
    ));
    assert!(gateway
        .list()
        .await
        .unwrap()
        .iter()
        .all(|task| task.name != "editor-task"));
    assert!(!paths.task_dir("editor-task").unwrap().exists());

    candidate.interval = Change::Set("6h".into());
    candidate.pool = OverrideEdit::Set(vec![TaskPoolAgent {
        agent: "claude".into(),
        models: vec!["one".into(), "two".into()],
    }]);
    candidate.overlays = Change::Set(vec!["env(FOO)".into(), "env(BAR)".into()]);
    assert!(gateway.editor_preview(&candidate).await.unwrap().ok);
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    conn.execute_batch("CREATE TRIGGER fail_editor_create BEFORE INSERT ON squad_tasks BEGIN SELECT RAISE(ABORT, 'injected create failure'); END;").unwrap();
    let failed_create = save(candidate.clone());
    let TaskSaveOutcome::Refused { issues } = gateway.editor_save(&failed_create).await.unwrap()
    else {
        panic!("the injected INSERT failure must refuse creation");
    };
    assert!(
        issues
            .iter()
            .any(|issue| issue.message.contains("injected create failure")),
        "{issues:?}"
    );
    assert!(gateway.list().await.unwrap().is_empty());
    assert!(!paths.task_config_file("editor-task").unwrap().exists());
    assert!(matches!(
        gateway
            .editor_reconcile(&TaskSaveProbe {
                save_id: failed_create.save_id,
                target: TaskEditorTarget::New
            })
            .await
            .unwrap(),
        TaskSaveReconciliation::NotApplied {
            deleted: false,
            baseline: None
        }
    ));
    conn.execute_batch("DROP TRIGGER fail_editor_create;")
        .unwrap();
    let create = save(candidate);
    let (task, baseline) = saved(gateway.editor_save(&create).await.unwrap());
    assert_eq!(baseline.overlays, ["env(FOO)", "env(BAR)"]);
    let replay = saved(gateway.editor_save(&create).await.unwrap()).0;
    assert_eq!(replay.id, task.id);
    let probe = TaskSaveProbe {
        save_id: create.save_id.clone(),
        target: TaskEditorTarget::New,
    };
    assert!(
        matches!(gateway.editor_reconcile(&probe).await.unwrap(), TaskSaveReconciliation::Applied { task: applied, .. } if applied.id == task.id)
    );
    gateway
        .set_status(&task.name, TaskStatus::Paused)
        .await
        .unwrap();
    let current = gateway.editor_open(&baseline.target).await.unwrap();
    assert_eq!(current.revision, baseline.revision);
    assert_eq!(current.agent.own, None);
    let file = paths.task_config_file(&task.name).unwrap();
    let before = std::fs::read(&file).unwrap();

    // Schedule-only updates ignore the revision; UI edits an unrelated field.
    let mut edit = candidate_from_baseline(&baseline);
    edit.description = Change::Set("changed description".into());
    let (_, current) = saved(gateway.editor_save(&save(edit)).await.unwrap());
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(current.pool.own, baseline.pool.own);
    assert_eq!(current.agent.own, None);
    assert_eq!(current.model.own, None);

    let mut stale = candidate_from_baseline(&current);
    stale.description = Change::Set("candidate retained".into());
    gateway
        .update(
            &task.name,
            UpdateTask {
                interval_secs: Some(3600),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let preview = gateway.editor_preview(&stale).await.unwrap();
    assert!(!preview.ok);
    let fresh = preview.refreshed_baseline.unwrap();
    assert_eq!(fresh.interval_secs, 3600);
    assert!(matches!(
        gateway.editor_save(&save(stale.clone())).await.unwrap(),
        TaskSaveOutcome::Conflict { .. }
    ));
    rebase(&mut stale, &fresh);

    // Hand edits of any field in config.json also invalidate the revision.
    std::fs::write(&file, r#"{"workflows":{"dynamic":{"defaultLeader":"claude::one","agentsToModels":{"claude":["one","two"]}}}}"#).unwrap();
    let preview = gateway.editor_preview(&stale).await.unwrap();
    assert!(!preview.ok);
    let fresh = preview.refreshed_baseline.unwrap();
    rebase(&mut stale, &fresh);
    stale.pool = OverrideEdit::Inherit;
    assert!(gateway.editor_preview(&stale).await.unwrap().ok);

    let before_file = std::fs::read(&file).unwrap();
    let before_row = gateway.get(&task.name).await.unwrap();
    conn.execute_batch("CREATE TRIGGER fail_editor_commit BEFORE UPDATE OF definition_save_id ON squad_tasks BEGIN SELECT RAISE(ABORT, 'injected row failure'); END;").unwrap();
    let attempted = save(stale.clone());
    let TaskSaveOutcome::Refused { issues } = gateway.editor_save(&attempted).await.unwrap() else {
        panic!("the injected UPDATE failure must refuse editing");
    };
    assert!(
        issues
            .iter()
            .any(|issue| issue.message.contains("injected row failure")),
        "{issues:?}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before_file);
    assert_eq!(
        gateway.get(&task.name).await.unwrap().description,
        before_row.description
    );
    assert!(matches!(
        gateway
            .editor_reconcile(&TaskSaveProbe {
                save_id: attempted.save_id,
                target: fresh.target.clone()
            })
            .await
            .unwrap(),
        TaskSaveReconciliation::NotApplied { deleted: false, .. }
    ));
    let pending: i64 = conn
        .query_row("SELECT count(*) FROM squad_task_saves", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(pending, 0);
    conn.execute_batch("DROP TRIGGER fail_editor_commit;")
        .unwrap();
    let (_, baseline) = saved(gateway.editor_save(&save(stale)).await.unwrap());
    assert!(baseline.pool.own.is_none());
    let file_value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        file_value["workflows"]["dynamic"],
        serde_json::json!({"defaultLeader":"claude::one"})
    );

    // A damaged task file still participates in the revision. A row-only
    // edit leaves the raw file alone, but a pool edit cannot overwrite it.
    let valid_file = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"{").unwrap();
    let damaged = gateway.editor_open(&baseline.target).await.unwrap();
    assert!(damaged.config_error.is_some());
    let mut draft = candidate_from_baseline(&damaged);
    draft.pool = OverrideEdit::Inherit;
    let preview = gateway.editor_preview(&draft).await.unwrap();
    assert!(preview
        .issues
        .iter()
        .any(|issue| issue.code == TaskEditorIssueCode::ConfigFileInvalid));
    draft.pool = OverrideEdit::Keep;
    draft.description = Change::Set("row-only repair".into());
    saved(gateway.editor_save(&save(draft)).await.unwrap());
    assert_eq!(std::fs::read(&file).unwrap(), b"{");
    std::fs::write(&file, valid_file).unwrap();

    let mut deleted = candidate_from_baseline(&baseline);
    deleted.description = Change::Set("must not resurrect".into());
    gateway.delete(&task.name).await.unwrap();
    assert!(matches!(
        gateway.editor_save(&save(deleted.clone())).await.unwrap(),
        TaskSaveOutcome::Deleted
    ));
    assert!(gateway.list().await.unwrap().is_empty());
    let recreated = saved(
        gateway
            .editor_save(&save(create.candidate.clone()))
            .await
            .unwrap(),
    )
    .0;
    assert_ne!(task.id, recreated.id);
    gateway
        .set_status(&recreated.name, TaskStatus::Paused)
        .await
        .unwrap();
    assert!(matches!(
        gateway.editor_save(&save(deleted)).await.unwrap(),
        TaskSaveOutcome::Deleted
    ));
    gateway.delete(&recreated.name).await.unwrap();

    // `squad remove` may keep the directory. A new task with the same name
    // starts from its own answers, not the removed task's settings.
    let file = paths.task_config_file("reused-name").unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let leftover = r#"{"overlays":["env(REMOVED_TASK_SECRET)"],"workflows":{"dynamic":{"defaultLeader":"claude::old"}}}"#;
    for pool in [
        OverrideEdit::Keep,
        OverrideEdit::Set(vec![TaskPoolAgent {
            agent: "claude".into(),
            models: vec!["one".into()],
        }]),
    ] {
        std::fs::write(&file, leftover).unwrap();
        let mut fresh =
            candidate_from_baseline(&gateway.editor_open(&TaskEditorTarget::New).await.unwrap());
        fresh.create.as_mut().unwrap().name = "reused-name".into();
        fresh.description = Change::Set("fresh".into());
        fresh.pool = pool;
        conn.execute_batch("CREATE TRIGGER fail_reuse BEFORE INSERT ON squad_tasks BEGIN SELECT RAISE(ABORT, 'injected reuse failure'); END;").unwrap();
        assert!(matches!(
            gateway.editor_save(&save(fresh.clone())).await.unwrap(),
            TaskSaveOutcome::Refused { .. }
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), leftover);
        conn.execute_batch("DROP TRIGGER fail_reuse;").unwrap();
        let own_pool = matches!(fresh.pool, OverrideEdit::Set(_));
        saved(gateway.editor_save(&save(fresh)).await.unwrap());
        if own_pool {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(
                value,
                serde_json::json!({"workflows":{"dynamic":{"agentsToModels":{"claude":["one"]}}}})
            );
        } else {
            assert!(!file.exists());
        }
        gateway.delete("reused-name").await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_editor_conflict_replay_and_rollback() {
    let sandbox = support::sandbox("squad::task_editor::local_editor_conflict_replay_and_rollback");
    let env = configure(&sandbox);
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    let engines = Engines::for_env(env.clone()).unwrap();
    let paths = SquadPaths::from_env(&env).unwrap();
    let db = DataPaths::from_env(&env).unwrap().db_path();
    let store = Arc::new(TaskStore::open(&db).unwrap());
    store.migrate().unwrap();
    let gateway = LocalTaskGateway::new(
        store.clone(),
        engines,
        Arc::new(Mutex::new(SchedulerStatus::default())),
        paths.clone(),
        Arc::new(DaemonEnvState::without_store()),
    )
    .with_env(env);
    journey(&gateway, &paths, &db).await;
    let mut draft =
        candidate_from_baseline(&gateway.editor_open(&TaskEditorTarget::New).await.unwrap());
    draft.create.as_mut().unwrap().name = "running-task".into();
    draft.description = Change::Set("original".into());
    let (task, baseline) = saved(gateway.editor_save(&save(draft)).await.unwrap());
    let now = awman_time::Utc::now();
    store.request_trigger(&task.name, now).unwrap();
    store.set_backoff(&task.name, Some(now)).unwrap();
    let run_id = store.start_run(&task.id, None, now).unwrap();
    let admitted = store.running_run_for(&task.id).unwrap().unwrap();
    let mut draft = candidate_from_baseline(&baseline);
    draft.description = Change::Set("future".into());
    let preview = gateway.editor_preview(&draft).await.unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    let (edited, baseline) = saved(gateway.editor_save(&save(draft)).await.unwrap());
    assert!(baseline.running);
    assert_eq!(edited.description, "future");
    assert_eq!(store.running_run_for(&task.id).unwrap().unwrap(), admitted);
    assert_eq!(admitted.id, run_id);
    gateway.delete(&task.name).await.unwrap();
    drop(gateway);
    // Windows cannot remove the sandbox while the database is still open.
    drop(store);
    sandbox.finish();
}

/// An edit answers for what it changes. An inherited pool or default leader
/// without a Dockerfile in the task's repository never blocks another field,
/// for the editor and `squad edit` alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_task_edit_ignores_agents_it_does_not_set() {
    let sandbox = support::sandbox(
        "squad::task_editor::a_repository_task_edit_ignores_agents_it_does_not_set",
    );
    let env = configure(&sandbox);
    let config = awman::data::config::file::global_config_path(&env).unwrap();
    let mut global: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    global["agents"]["default"] = "codex".into();
    std::fs::write(&config, global.to_string()).unwrap();
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    let repo = awman_test_support::fixtures::RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "repo")
        .file(".awman/Dockerfile.claude", "FROM scratch\n")
        .init();
    let root = std::fs::canonicalize(repo.path()).unwrap();
    let store = Arc::new(TaskStore::open(&DataPaths::from_env(&env).unwrap().db_path()).unwrap());
    store.migrate().unwrap();
    let gateway = LocalTaskGateway::new(
        store,
        Engines::for_env(env.clone()).unwrap(),
        Arc::new(Mutex::new(SchedulerStatus::default())),
        SquadPaths::from_env(&env).unwrap(),
        Arc::new(DaemonEnvState::without_store()),
    )
    .with_env(env);
    let mut draft =
        candidate_from_baseline(&gateway.editor_open(&TaskEditorTarget::New).await.unwrap());
    let create = draft.create.as_mut().unwrap();
    create.name = "repo-task".into();
    create.workspace = awman::data::fs::TaskWorkspace::Custom(root.clone());
    draft.description = Change::Set("original".into());
    let (task, baseline) = saved(gateway.editor_save(&save(draft)).await.unwrap());
    assert!(task.uses_worktree());

    std::fs::remove_file(root.join(".awman/Dockerfile.claude")).unwrap();
    let mut draft = candidate_from_baseline(&baseline);
    draft.description = Change::Set("edited".into());
    let preview = gateway.editor_preview(&draft).await.unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    saved(gateway.editor_save(&save(draft.clone())).await.unwrap());
    gateway
        .update(
            &task.name,
            UpdateTask {
                description: Some("scripted".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let current = gateway.editor_open(&baseline.target).await.unwrap();
    let mut draft = candidate_from_baseline(&current);
    draft.agent = OverrideEdit::Set("claude".into());
    draft.pool = OverrideEdit::Set(vec![TaskPoolAgent {
        agent: "claude".into(),
        models: vec!["one".into()],
    }]);
    let preview = gateway.editor_preview(&draft).await.unwrap();
    for field in [TaskEditorField::Agent, TaskEditorField::Pool(0)] {
        assert!(
            preview.issues.iter().any(|issue| issue.field == field),
            "{:?}",
            preview.issues
        );
    }
    drop(gateway);
    sandbox.finish();
}
