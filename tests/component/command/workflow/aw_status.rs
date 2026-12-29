//! aw's recorded OSC 7501 output through the production workflow path: a fake
//! `docker run` prints the bytes on a real PTY, and the container bridge, the
//! status tracker and the workflow engine decide what they mean. The engine
//! and its response table are the ones every frontend, the daemon and squad
//! share; only the frontend's answers are the test's.
use crate::command::automation_admission::aw_chunks;
use awman::command::commands::api_server::owned_runtime::CommandOwnedRuntime;
use awman::data::{
    message::{UserMessage, UserMessageSink},
    program_status::{EffectiveStatus, ProgramState},
    session::{AgentHandle, Session, SessionOpenOptions},
    workflow_definition::{Workflow, WorkflowFormat, WorkflowStep},
    workflow_state::{CountdownKind, StepState, WorkflowState},
};
use awman::engine::daemon::core::{TerminalHub, TerminalHubConfig};
use awman::engine::{
    agent_runtime::{
        execution::{AgentExecution, CancelHandle},
        session::stop_cancelled_agent,
        AgentFrontend, AgentIo, AgentProgress, AgentRuntimeEngine, AgentStatus,
    },
    container::{
        options::{ContainerName, ContainerOption, Entrypoint, ImageRef, ResolvedContainerOptions},
        ContainerRuntime,
    },
    error::EngineError,
    workflow::{
        actions::*,
        factory::{AgentExecutionFactory, WorkflowRuntimeContext},
        frontend::WorkflowFrontend,
        WorkflowEngine, WorkflowEngineDeps, WorkflowSpec,
    },
};
use awman_test_support::{wait_for_async, TestSandbox};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The agent's terminal: a PTY of fixed size whose output is discarded.
struct Terminal(Option<AgentIo>);
impl Terminal {
    fn new() -> Self {
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        Self(Some(AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: Some((80, 24)),
        }))
    }
}
impl UserMessageSink for Terminal {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl AgentFrontend for Terminal {
    fn report_status(&mut self, _: AgentStatus) {}
    fn report_progress(&mut self, _: AgentProgress) {}
    fn take_io(&mut self) -> AgentIo {
        self.0.take().unwrap()
    }
}

struct Containers {
    /// Wrapped as every command wraps it: the terminal hub drains the agent's
    /// output, so a status report printed just before exit is seen before the
    /// exit code is.
    runtime: Arc<dyn AgentRuntimeEngine>,
    env: awman::data::config::env::EnvSnapshot,
    launched: Arc<Mutex<Vec<String>>>,
}
#[async_trait::async_trait]
impl AgentExecutionFactory for Containers {
    async fn execution_for_step(
        &self,
        step: &WorkflowStep,
        _: &Session,
        _: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        self.launched.lock().unwrap().push(step.name.clone());
        let options = ResolvedContainerOptions::resolve_in(
            [
                ContainerOption::Image(ImageRef::new("aw-status:fixture")),
                ContainerOption::Name(ContainerName::new(format!("aw-{}", step.name))),
                ContainerOption::Entrypoint(Entrypoint::new([step.name.as_str()])),
                ContainerOption::Interactive(true),
            ],
            &self.env,
        )
        .unwrap();
        self.runtime
            .build(options)?
            .run_with_frontend(Box::new(Terminal::new()))
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        Ok(None)
    }
    async fn stop_agent(
        &self,
        handle: &AgentHandle,
        interrupt: Option<CancelHandle>,
    ) -> Result<(), EngineError> {
        stop_cancelled_agent(self.runtime.clone(), handle.clone(), interrupt, None).await
    }
}

/// What the engine told the frontend.
#[derive(Default)]
struct Seen {
    reported: Vec<ProgramState>,
    countdowns: Vec<CountdownKind>,
}

/// Lets every countdown expire at once and takes the next step whenever the
/// board offers it, so only the engine can hold a step back.
struct Frontend {
    seen: Arc<Mutex<Seen>>,
    attended: bool,
}
impl UserMessageSink for Frontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for Frontend {
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        Ok(if actions.can_launch_next {
            NextAction::LaunchNext
        } else if actions.can_finish_workflow {
            NextAction::FinishWorkflow
        } else {
            NextAction::Abort
        })
    }
    fn yolo_countdown_started(&mut self, _: &str, kind: CountdownKind) {
        self.seen.lock().unwrap().countdowns.push(kind);
    }
    fn yolo_countdown_tick(
        &mut self,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(YoloTickOutcome::AdvanceNow)
    }
    fn report_agent_status(&mut self, _: &str, status: Option<&EffectiveStatus>) {
        if let Some(status) = status {
            self.seen.lock().unwrap().reported.push(status.state);
        }
    }
    fn supports_interactive_recovery(&self) -> bool {
        self.attended
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

struct Scenario {
    stream: &'static str,
    /// How many of the stream's chunks the first step prints.
    chunks: usize,
    /// The step's exit code, or `None` when aw stays alive in its chat.
    exit: Option<i32>,
    /// A user is present and approved everything (`--yolo`).
    attended: bool,
    /// Cancel the workflow once this state was reported.
    cancel_at: Option<ProgramState>,
}

struct Ended {
    outcome: WorkflowOutcome,
    first: Option<StepState>,
    launched: Vec<String>,
    seen: Seen,
    stopped: bool,
}

/// Run `first` (aw, printing the scenario's bytes) then `second`.
async fn run(s: TestSandbox, scenario: Scenario) -> Ended {
    let mut s = s;
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    // Stopping a container ends the `docker run` attached to it.
    let released = docker.dir().join("release");
    for args in [&["stop"][..], &["kill"], &["rm"]] {
        docker.on(args).touch(&released);
    }
    docker.on(&["ps"]);
    let output = aw_chunks(scenario.stream)[..scenario.chunks].concat();
    let first = docker
        .on(&["run"])
        .ending_with(&["first"])
        .console_vt()
        .stdout(std::str::from_utf8(&output).unwrap());
    drop(match scenario.exit {
        Some(code) => first.exit(code),
        None => first.hold_after_output(),
    });
    docker.on(&["run"]).ending_with(&["second"]).stdout("ok\n");

    let env = crate::support::env_snapshot(&s);
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let workflow = Workflow::parse(
        "title = 'aw status'\nagent = 'aw'\n[[steps]]\nname = 'first'\nprompt = 'work'\n[[steps]]\nname = 'second'\nprompt = 'next'\ndepends_on = ['first']\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    let launched = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(workflow).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(Frontend {
                seen: seen.clone(),
                attended: scenario.attended,
            }),
            agent_factory: Box::new(Containers {
                runtime: Arc::new(
                    CommandOwnedRuntime::new(
                        ContainerRuntime::docker_handle(env.clone()),
                        awman::data::ids::CommandId::new().as_str(),
                    )
                    .with_hub(Arc::new(TerminalHub::new(TerminalHubConfig::default()))),
                ),
                env,
                launched: launched.clone(),
            }),
        },
    )
    .unwrap();
    engine.set_yolo(scenario.attended);
    let cancel = CancellationToken::new();
    engine.set_cancellation(cancel.clone());
    let task = tokio::spawn(async move {
        let outcome = engine.run_to_completion().await.unwrap();
        (outcome, engine.state().status_of("first").cloned())
    });
    let mut cancelled_before_countdown = false;
    if let Some(state) = scenario.cancel_at {
        wait_for_async("aw's reported state", Duration::from_secs(10), || {
            let reported = seen.lock().unwrap().reported.contains(&state);
            async move { reported.then_some(()) }
        })
        .await;
        // The report was handled and left the step running.
        cancelled_before_countdown =
            seen.lock().unwrap().countdowns.is_empty() && !task.is_finished();
        cancel.cancel();
    }
    assert_eq!(cancelled_before_countdown, scenario.cancel_at.is_some());
    let (outcome, first) = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("the workflow ended")
        .unwrap();
    let stopped = docker
        .calls()
        .iter()
        .any(|c| c.argv.first().is_some_and(|a| a == "stop" || a == "kill"));
    docker.release();
    docker.wait_for_calls(docker.calls().len(), Duration::from_secs(5));
    let launched = launched.lock().unwrap().clone();
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    Ended {
        outcome,
        first,
        launched,
        seen,
        stopped,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aw_done_after_work_completes_the_step_through_its_countdown() {
    for (stream, chunks) in [
        // Without the final chunk: aw is still in its chat.
        ("startup-idle-then-turn-done-then-clean-exit", 4),
        ("permission-block-then-resume", 5),
    ] {
        let ended = run(
            crate::support::sandbox("command::workflow::aw_status::aw_done_after_work_completes_the_step_through_its_countdown"),
            Scenario {
                stream,
                chunks,
                exit: None,
                attended: false,
                cancel_at: None,
            },
        )
        .await;
        assert_eq!(ended.outcome, WorkflowOutcome::Completed, "{stream}");
        assert_eq!(ended.first, Some(StepState::Succeeded), "{stream}");
        assert_eq!(ended.launched, ["first", "second"], "{stream}");
        assert_eq!(ended.seen.countdowns, [CountdownKind::AgentDone]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aw_blocked_or_error_fails_the_step_whatever_its_exit_code() {
    for (stream, chunks, exit, countdown) in [
        // Unattended and alive: the existing blocked countdown stops it.
        (
            "question-block-never-answered",
            3,
            None,
            Some(CountdownKind::AgentBlocked),
        ),
        ("question-block-never-answered", 3, Some(0), None),
        ("permission-block-then-resume", 3, Some(0), None),
        ("turn-error-then-failed-exit", 3, Some(0), None),
        ("turn-error-then-failed-exit", 3, Some(1), None),
    ] {
        let ended = run(
            crate::support::sandbox("command::workflow::aw_status::aw_blocked_or_error_fails_the_step_whatever_its_exit_code"),
            Scenario {
                stream,
                chunks,
                exit,
                attended: false,
                cancel_at: None,
            },
        )
        .await;
        assert!(
            matches!(ended.outcome, WorkflowOutcome::Failed { .. }),
            "{stream} {exit:?}: {:?}",
            ended.outcome
        );
        assert!(
            matches!(ended.first, Some(StepState::Failed { .. })),
            "{stream} {exit:?}: {:?}",
            ended.first
        );
        assert!(
            ended.launched.iter().all(|step| step == "first"),
            "{stream} {exit:?}: advanced past a problem: {:?}",
            ended.launched
        );
        assert!(!ended.seen.countdowns.contains(&CountdownKind::AgentDone));
        if let Some(kind) = countdown {
            assert!(ended.seen.countdowns.contains(&kind), "{stream}");
        }
    }
}

/// Cancellation stops the owned container and is reported as cancelled from
/// every state in which aw stays alive. None of these states ends the step on
/// its own: startup idle precedes any work, `--yolo` waits for the user on a
/// block, and an error is left for repair.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_aw_stops_its_container_and_is_never_a_success() {
    for (stream, chunks, state) in [
        (
            "startup-idle-then-turn-done-then-clean-exit",
            1,
            ProgramState::Idle,
        ),
        (
            "startup-idle-then-turn-done-then-clean-exit",
            2,
            ProgramState::Working,
        ),
        ("permission-block-then-resume", 3, ProgramState::Blocked),
        ("turn-error-then-failed-exit", 3, ProgramState::Error),
    ] {
        let ended = run(
            crate::support::sandbox("command::workflow::aw_status::cancelling_aw_stops_its_container_and_is_never_a_success"),
            Scenario {
                stream,
                chunks,
                exit: None,
                attended: true,
                cancel_at: Some(state),
            },
        )
        .await;
        assert_eq!(ended.outcome, WorkflowOutcome::Cancelled, "{state}");
        assert_eq!(ended.first, Some(StepState::Cancelled), "{state}");
        assert_eq!(ended.launched, ["first"], "{state}");
        assert!(ended.stopped, "{state}: the container was not stopped");
    }
}

/// With its status switched off, or in `-p`, aw writes no record: the engine
/// learns nothing from similar text and the exit code alone decides.
#[tokio::test(flavor = "multi_thread")]
async fn suppressed_aw_status_leaves_the_exit_code_in_charge() {
    for (exit, success) in [(0, true), (1, false)] {
        let ended = run(
            crate::support::sandbox(
                "command::workflow::aw_status::suppressed_aw_status_leaves_the_exit_code_in_charge",
            ),
            Scenario {
                stream: "suppressed-no-records",
                chunks: 3,
                exit: Some(exit),
                attended: false,
                cancel_at: None,
            },
        )
        .await;
        assert!(ended.seen.reported.is_empty());
        assert_eq!(
            ended.outcome == WorkflowOutcome::Completed,
            success,
            "exit {exit}: {:?} {:?}",
            ended.outcome,
            ended.first
        );
        assert_eq!(ended.launched.contains(&"second".to_string()), success);
    }
}
