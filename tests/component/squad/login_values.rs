//! A squad task's agents, the leader and a step of its workflow, get the same
//! output protection as any other: both are launched by `exec workflow`.
use super::prerequisites::WorkflowFrontends;
use crate::command::project::journeys::World;
use crate::security::login_values::{LOGINS, TOKEN};
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::commands::squad::evaluation::LocalTaskEvaluator;
use awman::command::dispatch::Engines;
use awman::data::fs::{MountScope, Task, TaskStatus};
use awman::data::ids::{RunId, TaskId};
use awman::engine::squad::evaluator::NoRunProgress;
use awman::engine::squad::{EvaluationOutcome, EvaluationRequest, TaskEvaluator};
use std::{sync::Arc, time::Duration};

#[tokio::test(flavor = "multi_thread")]
async fn a_printed_login_is_hidden_for_the_leader_and_for_a_workflow_step() {
    let w = World::new(
        "squad::login_values::a_printed_login_is_hidden_for_the_leader_and_for_a_workflow_step",
    );
    let login = LOGINS.iter().find(|login| login.agent == "codex").unwrap();
    login.log_in(&w.s);
    let (task_dir, run_log_dir) = (w.s.work().join("task"), w.s.work().join("run"));
    for dir in [&task_dir, &run_log_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let now = awman_time::Utc::now();
    let request = EvaluationRequest {
        task_config: Box::default(),
        cancel: Default::default(),
        task: Task {
            id: TaskId::new(),
            name: "logins".into(),
            description: "Say what you are signed in with".into(),
            repo_scope: w.api.clone(),
            mount_scope: MountScope::GitRoot,
            overlays: vec![],
            interval_secs: 60,
            status: TaskStatus::Active,
            agent: Some("codex".into()),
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
        },
        run_id: RunId::new(),
        task_dir: task_dir.clone(),
        run_log_dir: run_log_dir.clone(),
        guidance: None,
        progress: Arc::new(NoRunProgress),
    };
    let bus = Arc::new(EventBus::new(4096));
    let mut events = bus.subscribe_log();
    let evaluator = LocalTaskEvaluator::new(
        Engines::for_env(w.env.clone()).unwrap(),
        w.env.clone(),
        Arc::new(WorkflowFrontends { bus: bus.clone() }),
    );
    let line = format!("{}\n", login.printed());
    let run = w.docker.on(&["run"]);
    run.stdout(&line).stderr(&line).hold_until_released();
    let docker = w.docker.clone();
    let leader = tokio::task::spawn_blocking(move || {
        docker.wait_until_held(Duration::from_secs(30));
        let verdict = r#"{"triggered":true,"reason":"go"}"#;
        std::fs::write(run_log_dir.join("verdict.json"), verdict).unwrap();
        let workflow = "agent = 'codex'\n[[step]]\nname = 'only'\nprompt = 'print it again'\n";
        std::fs::write(task_dir.join("workflow.toml"), workflow).unwrap();
        docker.release();
    });
    let outcome = evaluator.evaluate(request).await;
    leader.await.unwrap();
    bus.close_output_drains();
    assert!(bus.wait_output_drained(Duration::from_secs(5)).await);
    let mut seen = String::new();
    while let Ok(event) = events.try_recv() {
        seen.push_str(&serde_json::to_string(&event).unwrap());
    }
    if let EvaluationOutcome::Failed { error, .. } = &outcome {
        panic!("{error}\n{seen}");
    }
    assert!(matches!(
        outcome,
        EvaluationOutcome::WorkflowExecuted { .. }
    ));
    login.assert_hidden(&seen);
    let launches = w.docker.calls().into_iter().filter(|call| {
        let files = "awman.output-secret-files=";
        call.argv[0] == "run" && call.argv.iter().any(|arg| arg.starts_with(files))
    });
    assert_eq!(launches.count(), 2, "the leader and the step");
    assert!(seen.matches(&login.seen()).count() >= 2, "{seen}");
    crate::support::no_secrets::assert_absent(&w.s.awman_home(), &[TOKEN]);
}
