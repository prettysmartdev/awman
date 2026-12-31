//! The workflow's state can no longer be saved once a setup or teardown step
//! starts. The production command must return why, not a generic failure or, for
//! a teardown, a success.
use super::*;
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::commands::squad::evaluation::LocalTaskEvaluator;
use awman::data::config::daemon::Interaction;
use awman::data::execution_event::{EventPayload, ExecutionEvent};
use awman::data::fs::api_command_log::EventLog;
use awman::engine::container::ContainerRuntime;
use awman::engine::squad::evaluator::{EvaluationRequest, NoRunProgress};

/// Puts a file in the place of the state directory when `phase` starts its
/// first step. The bus calls its log inside `emit`, so this comes before the
/// engine's next save.
struct BreakStateAt {
    phase: &'static str,
    state_dir: PathBuf,
}
impl EventLog for BreakStateAt {
    fn append(&mut self, event: &ExecutionEvent) -> std::io::Result<()> {
        let starts = matches!(&event.payload, EventPayload::WorkflowPhaseTransition { phase, .. }
            if phase == self.phase);
        if starts && self.state_dir.is_dir() {
            std::fs::remove_dir_all(&self.state_dir)?;
            std::fs::write(&self.state_dir, "")?;
        }
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run a workflow with one step in each phase; returns the command's error.
async fn failure_when_unsaved_from(phase: &'static str, test: &'static str) -> String {
    let mut sandbox = support::sandbox(test);
    let private_root = sandbox.root().to_path_buf();
    for key in ["TMPDIR", "TEMP", "TMP"] {
        sandbox.env_mut().set(key, &private_root);
    }
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker
        .on(&["image", "inspect"])
        .stdout("/home/awman\n")
        .exit(0);
    docker.on(&["run"]).exit(0);
    docker
        .on(&["run", "-d"])
        .stdout("owned-phase-container\n")
        .exit(0);
    docker.on(&["exec"]).exit(0);
    let env = env_with_token(&sandbox);
    let runtime = Arc::new(ContainerRuntime::docker_in(env.clone()));
    let mut engines = engines(&sandbox, &env);
    engines.runtime = runtime.clone();
    engines.container_runtime = Some(runtime.clone());
    engines.agent_engine = Arc::new(AgentEngine::new(engines.overlay_engine.clone(), runtime));

    let root = sandbox.work().join("plain");
    std::fs::create_dir_all(root.join(".awman")).unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    std::fs::write(root.join(".awman/Dockerfile.codex"), "FROM scratch\n").unwrap();
    let plan = TaskPrerequisitePlan::captured(root.clone(), MountScope::Directory);
    let session = session_for(&plan, &engines, &env);
    let run_dir = sandbox.work().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let workflow_path = run_dir.join("workflow.toml");
    std::fs::write(
        &workflow_path,
        r#"
title = "unsaved-state"
[[setup]]
type = "run_shell"
command = "prepare"
[[steps]]
name = "work"
agent = "codex"
prompt = "work"
[[teardown]]
type = "run_shell"
command = "clean"
"#,
    )
    .unwrap();
    let bus = Arc::new(EventBus::new(2048));
    bus.set_log_writer(Ok(Box::new(BreakStateAt {
        phase,
        state_dir: WorkflowStateStore::at_git_root(run_dir.clone()).dir(),
    })));
    let evaluator = LocalTaskEvaluator::new(
        engines.clone(),
        env.clone(),
        Arc::new(WorkflowFrontends { bus: bus.clone() }),
    );
    let request = EvaluationRequest {
        task_config: Box::default(),
        cancel: tokio_util::sync::CancellationToken::new(),
        task: task("unsaved", &root, MountScope::Directory),
        run_id: awman::data::ids::RunId::new(),
        task_dir: root.clone(),
        run_log_dir: run_dir.clone(),
        guidance: None,
        progress: Arc::new(NoRunProgress),
    };
    let interaction = awman::command::interaction::InteractionDecision {
        interaction: Interaction::Headless,
        pty_size: None,
    };
    let command =
        evaluator.workflow_command(&request, session.clone(), &workflow_path, interaction);
    let error = evaluator
        .run_workflow_command(&request, &session, command, interaction)
        .await
        .expect_err("a run whose state is lost is not a success")
        .to_string();
    bus.close_output_drains();
    sandbox.finish();
    error
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_setup_names_its_cause() {
    let error = failure_when_unsaved_from(
        "setup",
        "squad::prerequisites::unsaved_state::a_failed_setup_names_its_cause",
    )
    .await;
    assert!(error.contains("setup phase failed"), "{error}");
    assert!(error.contains("io error at"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_teardown_is_not_a_success() {
    let error = failure_when_unsaved_from(
        "teardown",
        "squad::prerequisites::unsaved_state::a_failed_teardown_is_not_a_success",
    )
    .await;
    assert!(error.contains("io error at"), "{error}");
}
