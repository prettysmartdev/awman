//! The disk fills up while a workflow runs: the run ends with an error that
//! says so, its status says so too, no container is left, and the last good
//! checkpoint still resumes.
use super::*;
use crate::data::message::MessageLevel;
use crate::data::workflow_definition::SetupStep;
use crate::data::workflow_state::PhaseStepStatus;
use crate::data::workflow_state_store::test_disk::Disk;

const NO_SPACE: &str = "no space left on device";

/// What a user would see.
#[derive(Default)]
struct Seen {
    state: Option<WorkflowState>,
    steps: Vec<(String, WorkflowStepStatus)>,
    warnings: Vec<String>,
    outcomes: Vec<WorkflowOutcome>,
    groups_finished: usize,
}
struct Watching(Arc<Mutex<Seen>>);
impl UserMessageSink for Watching {
    fn write_message(&mut self, message: UserMessage) {
        if message.level == MessageLevel::Warning {
            self.0.lock().unwrap().warnings.push(message.text);
        }
    }
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for Watching {
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        _: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        Ok(NextAction::LaunchNext)
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn yolo_countdown_tick(
        &mut self,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(YoloTickOutcome::Cancel)
    }
    fn report_step_status(&mut self, step: &WorkflowStep, status: WorkflowStepStatus) {
        let mut seen = self.0.lock().unwrap();
        seen.steps.push((step.name.clone(), status));
    }
    fn report_workflow_state(&mut self, state: &WorkflowState) {
        self.0.lock().unwrap().state = Some(state.clone());
    }
    fn report_workflow_completed(&mut self, outcome: &WorkflowOutcome) {
        self.0.lock().unwrap().outcomes.push(outcome.clone());
    }
    fn report_parallel_group_finished(&mut self) {
        self.0.lock().unwrap().groups_finished += 1;
    }
}

struct Run {
    sandbox: TestSandbox,
    trace: Arc<Mutex<Trace>>,
    seen: Arc<Mutex<Seen>>,
    engine: WorkflowEngine,
    started: tokio::sync::mpsc::UnboundedReceiver<String>,
    disk: Disk,
}
impl Run {
    async fn new(test: &'static str, hold: bool, parallel: bool) -> Self {
        let sandbox = TestSandbox::for_test(TestCase::component(test));
        let trace = Arc::new(Mutex::new(Trace::default()));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (mut engine, started) = engine(&sandbox, trace.clone(), hold, 0, parallel, false).await;
        engine.frontend = Box::new(Watching(seen.clone()));
        // The checkpoint that the disk still held before it filled up.
        engine.persist().unwrap();
        let disk = engine.state_store.disk.clone();
        Self {
            sandbox,
            trace,
            seen,
            engine,
            started,
            disk,
        }
    }
    fn reported(&self, step: &str) -> Option<StepState> {
        let seen = self.seen.lock().unwrap();
        seen.state.as_ref()?.status_of(step).cloned()
    }
    fn saved(&self) -> WorkflowState {
        WorkflowStateStore::at_git_root(self.sandbox.work())
            .load(None, "execution-contract")
            .expect("the checkpoint is whole")
            .expect("the checkpoint exists")
    }
}

fn says_no_space(state: Option<StepState>) -> bool {
    matches!(state, Some(StepState::Failed { error_message: Some(reason), .. })
        if reason.contains(NO_SPACE))
}

#[tokio::test]
async fn an_unsaved_step_result_ends_the_run_and_the_checkpoint_resumes() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::an_unsaved_step_result_ends_the_run_and_the_checkpoint_resumes",
        false,
        false,
    )
    .await;
    // Both saves of the launch fit, the one of the result does not.
    run.disk.full_after(2);
    let error = run.engine.run_to_completion().await.unwrap_err();
    assert!(error.is_storage_full(), "{error:?}");
    assert!(error.to_string().contains(NO_SPACE), "{error}");
    assert_eq!(run.trace.lock().unwrap().launched, ["build"]);
    // The user sees what happened, a resume what was saved.
    assert_eq!(run.reported("build"), Some(StepState::Succeeded));
    assert!(matches!(
        run.saved().status_of("build"),
        Some(StepState::Running { .. })
    ));

    run.disk.free();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut resumed, _) = engine(&run.sandbox, trace.clone(), false, 0, false, true).await;
    assert_eq!(
        resumed.run_to_completion().await.unwrap(),
        WorkflowOutcome::Completed
    );
    assert_eq!(trace.lock().unwrap().launched, ["build", "lint", "publish"]);
    run.sandbox.finish();
}

#[tokio::test]
async fn a_step_that_cannot_be_recorded_is_not_launched() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::a_step_that_cannot_be_recorded_is_not_launched",
        false,
        false,
    )
    .await;
    run.disk.full_after(0);
    let error = run.engine.run_to_completion().await.unwrap_err();
    assert!(error.to_string().contains(NO_SPACE), "{error}");
    assert!(run.trace.lock().unwrap().launched.is_empty());
    assert!(says_no_space(run.reported("build")));
    assert_eq!(
        run.seen.lock().unwrap().steps.last(),
        Some(&(
            "build".to_string(),
            WorkflowStepStatus::Failed { exit_code: -1 }
        ))
    );
    assert_eq!(run.saved().status_of("build"), Some(&StepState::Pending));
    run.sandbox.finish();
}

#[tokio::test]
async fn a_container_that_cannot_be_recorded_is_stopped() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::a_container_that_cannot_be_recorded_is_stopped",
        true,
        false,
    )
    .await;
    run.disk.full_after(1);
    let error = tokio::time::timeout(Duration::from_secs(5), run.engine.run_to_completion())
        .await
        .expect("the run must not wait for the container's own exit")
        .unwrap_err();
    assert!(error.to_string().contains(NO_SPACE), "{error}");
    assert_eq!(run.trace.lock().unwrap().launched, ["build"]);
    assert_eq!(run.trace.lock().unwrap().stopped, ["build"]);
    assert!(says_no_space(run.reported("build")));
    run.sandbox.finish();
}

#[tokio::test]
async fn a_parallel_group_leaves_no_member_running() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::a_parallel_group_leaves_no_member_running",
        true,
        true,
    )
    .await;
    // Two saves for each of the two launches; none for the first result.
    run.disk.full_after(4);
    let trace = run.trace.clone();
    let mut started = std::mem::replace(&mut run.started, tokio::sync::mpsc::unbounded_channel().1);
    let finish_build = async move {
        started.recv().await.unwrap();
        started.recv().await.unwrap();
        let held = trace.lock().unwrap().held[0].clone();
        held.send(0).unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run.engine.run_to_completion(), finish_build)
    })
    .await
    .expect("the run must not wait for the other member");
    let error = result.unwrap_err();
    assert!(error.to_string().contains(NO_SPACE), "{error}");
    assert_eq!(run.trace.lock().unwrap().stopped, ["lint"]);
    assert_eq!(run.reported("build"), Some(StepState::Succeeded));
    assert!(says_no_space(run.reported("lint")));
    assert_eq!(run.seen.lock().unwrap().groups_finished, 1);
    run.sandbox.finish();
}

#[tokio::test]
async fn a_cancel_still_cancels() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::a_cancel_still_cancels",
        true,
        false,
    )
    .await;
    let token = CancellationToken::new();
    run.engine.set_cancellation(token.clone());
    run.disk.full_after(2);
    let mut started = std::mem::replace(&mut run.started, tokio::sync::mpsc::unbounded_channel().1);
    let cancel = async move {
        started.recv().await.unwrap();
        token.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run.engine.run_to_completion(), cancel)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), WorkflowOutcome::Cancelled);
    assert_eq!(run.trace.lock().unwrap().stopped, ["build"]);
    let seen = run.seen.lock().unwrap();
    assert_eq!(seen.outcomes, [WorkflowOutcome::Cancelled]);
    assert!(
        seen.warnings.iter().any(|text| text.contains(NO_SPACE)),
        "{:?}",
        seen.warnings
    );
    drop(seen);
    run.sandbox.finish();
}

#[tokio::test]
async fn a_phase_step_that_cannot_be_recorded_does_not_start() {
    let mut run = Run::new(
        "engine::workflow::contracts::disk_full::a_phase_step_that_cannot_be_recorded_does_not_start",
        false,
        false,
    )
    .await;
    // The phase begins; its first step cannot be marked as running.
    run.disk.full_after(1);
    let error = run
        .engine
        .run_phase(
            PhaseKind::Setup,
            &[SetupStep::RunShell {
                command: "true".into(),
                env: None,
            }],
            &[true],
            &[],
            |_| panic!("no container may start"),
        )
        .unwrap_err();
    assert!(error.to_string().contains(NO_SPACE), "{error}");
    let seen = run.seen.lock().unwrap();
    let status = &seen.state.as_ref().unwrap().setup_step_states[0].status;
    assert!(
        matches!(status, PhaseStepStatus::Failed { error } if error.contains(NO_SPACE)),
        "{status:?}"
    );
    drop(seen);
    run.sandbox.finish();
}
