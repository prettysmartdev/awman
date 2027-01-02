//! Workflow execution contracts: persistence, recovery, dependency barriers and
//! cancellation through the production scheduler. No agent runs on the host.
use super::*;
use crate::data::program_status::{EffectiveStatus, ProgramState};
use crate::data::{
    config::env::EnvSnapshot,
    message::{UserMessage, UserMessageSink},
    session::SessionOpenOptions,
    workflow_state::WorkflowPhase,
};
use crate::engine::agent_runtime::execution::ExecutionBackend;
use awman_test_support::{TestCase, TestSandbox};
use std::collections::HashMap;
use std::sync::{mpsc, Condvar, Mutex};

/// Holds every interrupt on its thread, as a slow runtime CLI does, until the
/// test opens it.
#[derive(Clone)]
struct StopGate {
    arrived: tokio::sync::mpsc::UnboundedSender<String>,
    open: Arc<(Mutex<bool>, Condvar)>,
}
impl StopGate {
    fn pass(&self, name: &str) {
        let _ = self.arrived.send(name.into());
        let (open, changed) = &*self.open;
        let (_open, wait) = changed
            .wait_timeout_while(open.lock().unwrap(), Duration::from_secs(5), |open| !*open)
            .unwrap();
        assert!(!wait.timed_out(), "the test never opened the stop gate");
    }
    fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
}

struct Running {
    error: Option<EngineError>,
    exit: mpsc::Receiver<i32>,
    cancel: mpsc::Sender<i32>,
    cancelled: Arc<Mutex<HashSet<String>>>,
    name: String,
    stop_gate: Option<StopGate>,
}
impl ExecutionBackend for Running {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        let code = self
            .exit
            .recv_timeout(Duration::from_secs(5))
            .expect("scenario releases or cancels each execution");
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(AgentExitInfo {
            exit_code: code,
            signal: None,
            started_at: chrono::Utc::now(),
            ended_at: chrono::Utc::now(),
        })
    }
    fn cancel(&self) -> Result<(), EngineError> {
        self.cancelled.lock().unwrap().insert(self.name.clone());
        let _ = self.cancel.send(KILLED_EXIT_CODE);
        Ok(())
    }
    fn cancel_handle(&self) -> CancelHandle {
        let cancel = self.cancel.clone();
        let cancelled = self.cancelled.clone();
        let name = self.name.clone();
        let stop_gate = self.stop_gate.clone();
        CancelHandle::new(move || {
            if let Some(gate) = &stop_gate {
                gate.pass(&name);
            }
            cancelled.lock().unwrap().insert(name.clone());
            let _ = cancel.send(KILLED_EXIT_CODE);
            Ok(())
        })
    }
}
#[derive(Default)]
struct Trace {
    launched: Vec<String>,
    /// Every step the factory was asked to launch, as given.
    steps: Vec<WorkflowStep>,
    contexts: Vec<WorkflowRuntimeContext>,
    stopped: Vec<String>,
    exits: VecDeque<i32>,
    wait_errors: VecDeque<Option<EngineError>>,
    held: Vec<mpsc::Sender<i32>>,
    reports: HashMap<String, Arc<tokio::sync::broadcast::Sender<StuckEvent>>>,
    cancelled: Arc<Mutex<HashSet<String>>>,
    stop_gate: Option<StopGate>,
    /// Steps whose agent cannot be stopped.
    unstoppable: HashSet<String>,
}
struct Runtime {
    trace: Arc<Mutex<Trace>>,
    hold: bool,
    started: tokio::sync::mpsc::UnboundedSender<String>,
}
#[async_trait::async_trait]
impl AgentExecutionFactory for Runtime {
    async fn execution_for_step(
        &self,
        step: &WorkflowStep,
        _: &Session,
        runtime: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        let (tx, rx) = mpsc::channel();
        let mut t = self.trace.lock().unwrap();
        t.launched.push(step.name.clone());
        t.steps.push(step.clone());
        t.contexts.push(runtime.clone());
        if self.hold {
            t.held.push(tx.clone());
        } else {
            tx.send(t.exits.pop_front().unwrap_or(0)).unwrap();
        }
        let (stuck, _) = tokio::sync::broadcast::channel(8);
        let stuck = Arc::new(stuck);
        t.reports.insert(step.name.clone(), stuck.clone());
        let _ = self.started.send(step.name.clone());
        Ok(AgentExecution::new(
            AgentHandle {
                id: step.name.clone(),
                name: format!("awman-{}", step.name),
                image_tag: "contract/runtime".into(),
                started_at: chrono::Utc::now(),
            },
            Box::new(Running {
                error: t.wait_errors.pop_front().flatten(),
                exit: rx,
                cancel: tx,
                cancelled: t.cancelled.clone(),
                name: step.name.clone(),
                stop_gate: t.stop_gate.clone(),
            }),
            stuck,
            None,
        ))
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        Ok(None)
    }
    async fn stop_agent(
        &self,
        handle: &AgentHandle,
        interrupt: Option<crate::engine::agent_runtime::execution::CancelHandle>,
    ) -> Result<(), EngineError> {
        if self.trace.lock().unwrap().unstoppable.contains(&handle.id) {
            return Err(EngineError::Other("the runtime did not answer".into()));
        }
        if let Some(interrupt) = interrupt {
            tokio::task::spawn_blocking(move || interrupt.cancel())
                .await
                .unwrap()?;
        }
        self.trace.lock().unwrap().stopped.push(handle.id.clone());
        Ok(())
    }
}
struct Frontend {
    retries: usize,
    failures: Option<Arc<Mutex<Vec<StepFailureContext>>>>,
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
        if let (Some(failures), Some(failure)) = (&self.failures, &actions.step_failure) {
            assert!(!actions.can_dismiss);
            assert!(!actions.can_finish_workflow);
            assert!(actions.can_restart_current_step);
            failures.lock().unwrap().push(failure.clone());
        }
        if self.retries > 0 {
            if actions.step_failure.is_some() && actions.can_restart_current_step {
                self.retries -= 1;
                return Ok(NextAction::RestartCurrentStep);
            }
            if let Some(step) = &actions.retry_failed_step {
                self.retries -= 1;
                return Ok(NextAction::RetryFailedStep {
                    step_name: step.clone(),
                });
            }
        }
        Ok(if actions.can_launch_next {
            NextAction::LaunchNext
        } else if actions.can_finish_workflow {
            NextAction::FinishWorkflow
        } else {
            NextAction::Abort
        })
    }
    fn supports_interactive_recovery(&self) -> bool {
        true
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
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}
fn environment(s: &TestSandbox) -> EnvSnapshot {
    EnvSnapshot::from_full_env(
        s.env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    )
}
fn definition(parallel: bool) -> Workflow {
    Workflow {
        title: Some("execution-contract".into()),
        agent: Some("claude".into()),
        model: None,
        setup: vec![],
        teardown: vec![],
        teardown_on_failure: false,
        overlays: None,
        steps: [
            ("build", vec![]),
            ("lint", if parallel { vec![] } else { vec!["build"] }),
            ("publish", vec!["build", "lint"]),
        ]
        .into_iter()
        .map(|(name, deps)| WorkflowStep {
            settings_profile: None,
            name: name.into(),
            depends_on: deps.into_iter().map(str::to_string).collect(),
            prompt_template: "contract task".into(),
            agent: None,
            model: None,
            overlays: None,
            abort_on_failure: false,
            read_only_workspace: false,
            repo: None,
            repos: None,
        })
        .collect(),
    }
}
async fn engine(
    s: &TestSandbox,
    trace: Arc<Mutex<Trace>>,
    hold: bool,
    retries: usize,
    parallel: bool,
    resume: bool,
) -> (WorkflowEngine, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(s)),
            ..Default::default()
        },
    )
    .unwrap();
    let (started, rx) = tokio::sync::mpsc::unbounded_channel();
    let spec = WorkflowSpec::new(definition(parallel)).with_work_item_context(None);
    let deps = WorkflowEngineDeps {
        frontend: Box::new(Frontend {
            retries,
            failures: None,
        }),
        agent_factory: Box::new(Runtime {
            trace,
            hold,
            started,
        }),
    };
    let engine = if resume {
        WorkflowEngine::resume(&session, spec, deps).await
    } else {
        WorkflowEngine::new(&session, spec, deps)
    }
    .unwrap();
    (engine, rx)
}
#[tokio::test]
async fn persisted_execution_resumes_without_repeating_completed_steps() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::persisted_execution_resumes_without_repeating_completed_steps"));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut first, _) = engine(&s, trace.clone(), false, 0, false, false).await;
    let step = first.step_once().await.unwrap();
    assert_eq!(step.step_name, "build");
    assert_eq!(step.status, WorkflowStepStatus::Succeeded);
    drop(first);
    let (mut resumed, _) = engine(&s, trace.clone(), false, 0, false, true).await;
    assert_eq!(
        resumed.run_to_completion().await.unwrap(),
        WorkflowOutcome::Completed
    );
    assert_eq!(trace.lock().unwrap().launched, ["build", "lint", "publish"]);
    let saved = WorkflowStateStore::at_git_root(s.work())
        .load(None, "execution-contract")
        .unwrap()
        .unwrap();
    for step in ["build", "lint", "publish"] {
        assert_eq!(saved.status_of(step), Some(&StepState::Succeeded));
    }
    s.finish();
}
#[tokio::test]
async fn resume_rewind_preserves_completed_parallel_branches() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::resume_rewind_preserves_completed_parallel_branches",
    ));
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut workflow = definition(false);
    workflow.steps = [
        ("plan-a", vec![]),
        ("implement-a", vec!["plan-a"]),
        ("review-a", vec!["implement-a"]),
        ("plan-b", vec![]),
        ("implement-b", vec!["plan-b"]),
        ("join", vec!["review-a", "implement-b"]),
    ]
    .into_iter()
    .map(|(name, deps)| WorkflowStep {
        settings_profile: None,
        name: name.into(),
        depends_on: deps.into_iter().map(str::to_string).collect(),
        ..workflow.steps[0].clone()
    })
    .collect();
    let dag = WorkflowDag::build(&workflow.steps).unwrap();
    let store = WorkflowStateStore::at_git_root(s.work());
    let mut saved = WorkflowState::new(
        "execution-contract".into(),
        &workflow.steps,
        compute_workflow_hash(&workflow),
        None,
    );
    // Both branches reached review; one was interrupted while the other's
    // implementation was deliberately skipped. Its lower stages occur AFTER
    // review-a in the DFS listing used by both resume prompts.
    for name in ["plan-a", "implement-a", "plan-b"] {
        saved.set_status(name, StepState::Succeeded);
    }
    saved.set_status("implement-b", StepState::Skipped);
    saved.set_status("review-a", StepState::Running { container_id: None });
    saved.set_status("join", StepState::Cancelled);
    store.save(&saved).unwrap();

    // The command paths (plain and dynamic) rewind and persist before loading
    // the engine. A direct engine resume alone missed this regression.
    let mut saved = store.load(None, "execution-contract").unwrap().unwrap();
    saved.rewind_to(&dag, "review-a");
    store.save(&saved).unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let deps = || {
        let (started, _) = tokio::sync::mpsc::unbounded_channel();
        WorkflowEngineDeps {
            frontend: Box::new(Frontend {
                retries: 0,
                failures: None,
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: false,
                started,
            }),
        }
    };
    let mut resumed = WorkflowEngine::resume(&session, WorkflowSpec::new(workflow.clone()), deps())
        .await
        .unwrap();
    assert_eq!(
        resumed.state().status_of("plan-b"),
        Some(&StepState::Succeeded)
    );
    assert_eq!(
        resumed.state().status_of("implement-b"),
        Some(&StepState::Skipped)
    );
    assert_eq!(resumed.step_once().await.unwrap().step_name, "review-a");
    drop(resumed);

    // Interrupt and resume again at the join: progress must survive repeated
    // save/load/rewind cycles, and the scheduler must launch only remaining work.
    let mut saved = store.load(None, "execution-contract").unwrap().unwrap();
    saved.rewind_to(&dag, "join");
    store.save(&saved).unwrap();
    let mut resumed = WorkflowEngine::resume(&session, WorkflowSpec::new(workflow), deps())
        .await
        .unwrap();
    assert_eq!(
        resumed.run_to_completion().await.unwrap(),
        WorkflowOutcome::Completed
    );
    assert_eq!(trace.lock().unwrap().launched, ["review-a", "join"]);
    assert_eq!(resumed.state().completed_steps.len(), 6);
    s.finish();
}

#[tokio::test]
async fn remediation_inherits_workflow_progress_and_invocation() {
    use crate::engine::context_prompt::{ContextPromptBuilder, WorkflowStepState};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::remediation_inherits_workflow_progress_and_invocation",
    ));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut workflow, _) = engine(&s, trace.clone(), false, 0, false, false).await;
    let invocation = workflow.state().invocation_id;
    workflow.work_item_context = Some(
        crate::data::workflow_prompt_template::WorkItemContext::from_legacy(
            7,
            "# Shared context".into(),
        ),
    );
    let session = workflow.session.clone();
    for (phase, label) in [
        (WorkflowPhase::Setup, "Setup"),
        (WorkflowPhase::Teardown, "Teardown"),
        (WorkflowPhase::Done, "Merge"),
    ] {
        workflow.state.current_phase = phase;
        if phase != WorkflowPhase::Setup {
            workflow.state.set_status("build", StepState::Succeeded);
        }
        workflow
            .run_remediation_agent(
                &session,
                RemediationAgentSpec {
                    label: "on_failure: check".into(),
                    prompt: "Fix the failure".into(),
                    agent: AgentName::new("claude").unwrap(),
                    model: None,
                    extra_overlays: None,
                    command_mounts: Vec::new(),
                    repo: None,
                    repos: None,
                },
            )
            .await
            .unwrap();
        let trace = trace.lock().unwrap();
        let runtime = trace.contexts.last().unwrap();
        assert_eq!(runtime.workflow_invocation_id, invocation);
        let info = runtime
            .workflow_step_info
            .as_ref()
            .expect("remediation workflow metadata");
        assert_eq!(info.workflow_title, "execution-contract");
        assert_eq!(
            info.current_step_name,
            format!("{label} remediation: on_failure: check")
        );
        assert_eq!(info.current_step_index, None);
        assert_eq!(info.work_item_number, Some(7));
        assert_eq!(
            info.steps[0].1,
            if phase == WorkflowPhase::Setup {
                WorkflowStepState::Pending
            } else {
                WorkflowStepState::Completed
            }
        );
        let prompt = ContextPromptBuilder::new()
            .with_workflow(info)
            .build()
            .unwrap();
        assert!(prompt.contains("read any files left by previous steps"));
        assert!(prompt.contains("Write your outputs, notes"));
        assert!(!prompt.contains("one-shot"));
        assert!(!prompt.contains("step 1 of"));
    }
    let context = workflow.work_item_context.as_mut().unwrap();
    context.number = None;
    context.identifier = Some("ENG-123".into());
    context.title = "Linear context title".into();
    let info = workflow.build_workflow_step_info("build").unwrap();
    assert_eq!(info.work_item_number, None);
    assert_eq!(info.work_item_identifier.as_deref(), Some("ENG-123"));
    let prompt = ContextPromptBuilder::new()
        .with_workflow(&info)
        .build()
        .unwrap();
    assert!(prompt.contains("Work item: ENG-123\nLinear context title\n"));
    s.finish();
}

#[tokio::test]
async fn preallocated_invocation_is_persisted_and_resume_keeps_it() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::preallocated_invocation_is_persisted_and_resume_keeps_it",
    ));
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let deps = || {
        let (started, _) = tokio::sync::mpsc::unbounded_channel();
        WorkflowEngineDeps {
            frontend: Box::new(Frontend {
                retries: 0,
                failures: None,
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: false,
                started,
            }),
        }
    };
    let invocation = uuid::Uuid::new_v4();
    let mut first = WorkflowEngine::resume(
        &session,
        WorkflowSpec::new(definition(false)).with_invocation_id(Some(invocation)),
        deps(),
    )
    .await
    .unwrap();
    assert_eq!(first.state().invocation_id, invocation);
    first.step_once().await.unwrap();
    drop(first);
    let mut resumed = WorkflowEngine::resume(
        &session,
        WorkflowSpec::new(definition(false)).with_invocation_id(Some(uuid::Uuid::new_v4())),
        deps(),
    )
    .await
    .unwrap();
    assert_eq!(resumed.state().invocation_id, invocation);
    resumed.step_once().await.unwrap();
    for runtime in &trace.lock().unwrap().contexts {
        assert_eq!(runtime.workflow_invocation_id, invocation);
    }
    s.finish();
}

#[tokio::test]
async fn failure_can_be_retried_before_dependents_run() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::failure_can_be_retried_before_dependents_run",
    ));
    let trace = Arc::new(Mutex::new(Trace {
        exits: VecDeque::from([17, 0, 0, 0]),
        ..Default::default()
    }));
    let (mut workflow, _) = engine(&s, trace.clone(), false, 1, false, false).await;
    assert_eq!(
        workflow.run_to_completion().await.unwrap(),
        WorkflowOutcome::Completed
    );
    assert_eq!(
        trace.lock().unwrap().launched,
        ["build", "build", "lint", "publish"]
    );
    assert_eq!(
        workflow.state().status_of("build"),
        Some(&StepState::Succeeded)
    );
    s.finish();
}
#[tokio::test]
async fn cancellation_stops_the_running_agent_and_never_launches_dependents() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::cancellation_stops_the_running_agent_and_never_launches_dependents"));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut workflow, mut started) = engine(&s, trace.clone(), true, 0, false, false).await;
    let token = CancellationToken::new();
    workflow.set_cancellation(token.clone());
    let task = tokio::spawn(async move { workflow.run_to_completion().await.unwrap() });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), started.recv())
            .await
            .unwrap()
            .unwrap(),
        "build"
    );
    token.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
        WorkflowOutcome::Cancelled
    );
    assert_eq!(trace.lock().unwrap().launched, ["build"]);
    assert_eq!(trace.lock().unwrap().stopped, ["build"]);
    s.finish();
}
#[tokio::test]
async fn dependency_join_waits_for_every_parallel_predecessor() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::dependency_join_waits_for_every_parallel_predecessor",
    ));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut workflow, mut started) = engine(&s, trace.clone(), true, 0, true, false).await;
    let task = tokio::spawn(async move { workflow.run_to_completion().await.unwrap() });
    let mut first = Vec::new();
    for _ in 0..2 {
        first.push(
            tokio::time::timeout(Duration::from_secs(5), started.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    first.sort();
    assert_eq!(first, ["build", "lint"]);
    {
        let t = trace.lock().unwrap();
        assert_eq!(t.launched.len(), 2);
        for exit in &t.held {
            exit.send(0).unwrap();
        }
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), started.recv())
            .await
            .unwrap()
            .unwrap(),
        "publish"
    );
    trace.lock().unwrap().held.last().unwrap().send(0).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
        WorkflowOutcome::Completed
    );
    s.finish();
}

/// The final board must leave every live agent available until Finish, even
/// after Esc. Unattended frontends must never be asked for final review.
struct FinalReviewFrontend {
    trace: Arc<Mutex<Trace>>,
    attended: bool,
    boards: Arc<std::sync::atomic::AtomicUsize>,
    requests: Option<tokio::sync::mpsc::UnboundedSender<EngineRequest>>,
}
impl UserMessageSink for FinalReviewFrontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for FinalReviewFrontend {
    fn supports_interactive_recovery(&self) -> bool {
        self.attended
    }
    fn attach_engine(&mut self, handles: EngineHandles) {
        if let Some(requests) = handles.requests {
            self.requests = Some(requests);
        }
    }
    fn show_workflow_control_board(
        &mut self,
        state: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        use std::sync::atomic::Ordering::SeqCst;
        assert!(
            self.attended,
            "unattended runs must not wait for final review"
        );
        assert!(actions.can_finish_workflow);
        assert!(
            actions.can_dismiss,
            "Esc must leave final review available even after every agent exits"
        );
        assert!(!actions.can_launch_next);
        assert!(actions.simple_advance.is_none());
        assert_eq!(state.current_phase, WorkflowPhase::Main);
        assert_eq!(state.teardown_step_states.len(), 2);
        assert!(state.teardown_step_states.iter().all(|step| matches!(
            step.status,
            crate::data::workflow_state::PhaseStepStatus::Pending
        )));
        assert!(!state.teardown_completed);
        let trace = self.trace.lock().unwrap();
        assert_eq!(
            trace.cancelled.lock().unwrap().len(),
            0,
            "agents killed before Finish"
        );
        assert!(trace.stopped.is_empty());
        let count = self.boards.fetch_add(1, SeqCst);
        if count == 0 {
            self.requests
                .as_ref()
                .unwrap()
                .send(EngineRequest::OpenControlBoard {
                    step_name: trace.launched.last().unwrap().clone(),
                    launch_id: None,
                })
                .unwrap();
            Ok(NextAction::Dismiss)
        } else {
            Ok(NextAction::FinishWorkflow)
        }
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
        Ok(YoloTickOutcome::AdvanceNow)
    }
    fn parallel_step_yolo_countdown_tick(
        &mut self,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(YoloTickOutcome::AdvanceNow)
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

async fn final_review_scenario(
    s: &TestSandbox,
    yolo: bool,
    parallel: bool,
    attended: bool,
    non_interactive: bool,
    report: Option<StuckEvent>,
) {
    use crate::data::workflow_definition::TeardownStep;
    use crate::engine::agent_runtime::background::ExecOutput;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    struct TeardownExec;
    impl AgentExec for TeardownExec {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }

    let trace = Arc::new(Mutex::new(Trace::default()));
    let boards = Arc::new(AtomicUsize::new(0));
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut workflow = definition(parallel);
    workflow.steps.truncate(if parallel { 3 } else { 1 });
    for step in &mut workflow.steps {
        step.depends_on.clear();
    }
    let count = workflow.steps.len();
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(workflow).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(FinalReviewFrontend {
                trace: trace.clone(),
                attended,
                boards: boards.clone(),
                requests: None,
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: report.is_some(),
                started,
            }),
        },
    )
    .unwrap();
    engine.set_yolo(yolo);
    engine.set_non_interactive(non_interactive);
    // Final interactive groups must retain all peers even with a cap of one.
    engine.max_concurrent = if attended && !non_interactive {
        Some(1)
    } else {
        None
    };
    let teardown = ["verify", "publish"].map(|command| TeardownStep::RunShell {
        command: command.into(),
        env: None,
    });
    // Publishing the full plan must not grant permission to execute teardown.
    engine.declare_phase_steps(&[], &teardown).unwrap();
    let review = attended && !non_interactive;
    let held_agents = report.is_some();
    let task_boards = boards.clone();
    let task_trace = trace.clone();
    let task = tokio::spawn(async move {
        let result = engine.run_to_completion().await.unwrap();
        assert_eq!(result, WorkflowOutcome::Completed);
        assert_eq!(task_boards.load(SeqCst), if review { 2 } else { 0 });
        assert_eq!(engine.state().current_phase, WorkflowPhase::Main);
        let mut teardown_launches = 0;
        let outcome = engine
            .run_phase(PhaseKind::Teardown, &teardown, &[], &[], |_| {
                teardown_launches += 1;
                if held_agents {
                    let trace = task_trace.lock().unwrap();
                    assert_eq!(trace.cancelled.lock().unwrap().len(), count);
                }
                Ok(Box::new(TeardownExec))
            })
            .unwrap();
        assert!(!outcome.any_failed);
        assert_eq!(teardown_launches, 2);
        assert!(engine.state().teardown_completed);
        result
    });
    for _ in 0..count {
        let name = tokio::time::timeout(Duration::from_secs(5), launches.recv())
            .await
            .unwrap()
            .unwrap();
        if let Some(event) = &report {
            let sender = trace.lock().unwrap().reports[&name].clone();
            // A completion report counts only once the agent was seen
            // working (`CompletionArm`).
            if matches!(event, StuckEvent::Reported(_)) {
                sender.send(reported(ProgramState::Working, None)).unwrap();
            }
            sender.send(event.clone()).unwrap();
        }
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
        WorkflowOutcome::Completed
    );
    assert_eq!(boards.load(SeqCst), if review { 2 } else { 0 });
    let trace = trace.lock().unwrap();
    assert_eq!(trace.launched.len(), count);
    assert_eq!(
        trace.cancelled.lock().unwrap().len(),
        if report.is_some() { count } else { 0 }
    );
}

fn completion_events() -> Vec<Option<StuckEvent>> {
    use crate::data::program_status::{EffectiveStatus, ProgramState};
    let mut events: Vec<_> = [ProgramState::Done, ProgramState::Idle]
        .into_iter()
        .map(|state| {
            Some(StuckEvent::Reported(Some(EffectiveStatus {
                state,
                kind: None,
                progress: None,
                msg: None,
                app: None,
                id: None,
            })))
        })
        .collect();
    events.extend([Some(StuckEvent::Stuck), None]);
    events
}

#[tokio::test]
async fn final_agents_wait_for_explicit_finish_in_every_interactive_mode() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::final_agents_wait_for_explicit_finish_in_every_interactive_mode"));
    for yolo in [false, true] {
        for parallel in [false, true] {
            for report in completion_events() {
                final_review_scenario(&s, yolo, parallel, true, false, report).await;
            }
        }
    }
    s.finish();
}

#[tokio::test]
async fn unattended_and_explicit_non_interactive_runs_finish_without_review() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::unattended_and_explicit_non_interactive_runs_finish_without_review"));
    for (attended, non_interactive) in [(false, false), (true, true)] {
        for parallel in [false, true] {
            for report in completion_events() {
                final_review_scenario(&s, true, parallel, attended, non_interactive, report).await;
            }
        }
    }
    s.finish();
}

struct ResumingFinalReviewFrontend {
    boards: tokio::sync::mpsc::UnboundedSender<bool>,
    statuses: tokio::sync::mpsc::UnboundedSender<(String, ProgramState)>,
    requests: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<EngineRequest>>>>,
    board_count: usize,
}

impl UserMessageSink for ResumingFinalReviewFrontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

impl WorkflowFrontend for ResumingFinalReviewFrontend {
    fn supports_interactive_recovery(&self) -> bool {
        true
    }

    fn attach_engine(&mut self, handles: EngineHandles) {
        if let Some(requests) = handles.requests {
            *self.requests.lock().unwrap() = Some(requests);
        }
    }

    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        self.board_count += 1;
        self.boards.send(actions.can_finish_workflow).unwrap();
        Ok(if self.board_count == 3 {
            NextAction::FinishWorkflow
        } else {
            NextAction::Dismiss
        })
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
        Ok(YoloTickOutcome::Continue)
    }

    fn report_agent_status(&mut self, step_name: &str, status: Option<&EffectiveStatus>) {
        if let Some(status) = status {
            self.statuses
                .send((step_name.to_string(), status.state))
                .unwrap();
        }
    }

    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

#[tokio::test]
async fn final_parallel_review_waits_for_resumed_agent_to_finish_again() {
    fn report(state: ProgramState) -> StuckEvent {
        StuckEvent::Reported(Some(EffectiveStatus {
            state,
            kind: None,
            progress: None,
            msg: None,
            app: None,
            id: None,
        }))
    }

    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::final_parallel_review_waits_for_resumed_agent_to_finish_again",
    ));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let requests = Arc::new(Mutex::new(None));
    let (boards_tx, mut boards_rx) = tokio::sync::mpsc::unbounded_channel();
    let (statuses_tx, mut statuses_rx) = tokio::sync::mpsc::unbounded_channel();
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut workflow = definition(true);
    workflow.steps.truncate(2);
    for step in &mut workflow.steps {
        step.depends_on.clear();
    }
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(workflow).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(ResumingFinalReviewFrontend {
                boards: boards_tx,
                statuses: statuses_tx,
                requests: requests.clone(),
                board_count: 0,
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: true,
                started,
            }),
        },
    )
    .unwrap();
    let task = tokio::spawn(async move { engine.run_to_completion().await.unwrap() });
    let first = tokio::time::timeout(Duration::from_secs(5), launches.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), launches.recv())
        .await
        .unwrap()
        .unwrap();
    let send = |name: &str, state| {
        trace.lock().unwrap().reports[name]
            .send(report(state))
            .unwrap();
    };

    // A startup `idle`/`done` from every final agent is not a finished
    // review candidate (#139): no board with Finish opens before any work.
    send(&first, ProgramState::Idle);
    send(&second, ProgramState::Done);
    let mut seen = std::collections::HashSet::new();
    while seen.len() < 2 {
        let (name, _) = tokio::time::timeout(Duration::from_secs(5), statuses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        seen.insert(name);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), boards_rx.recv())
            .await
            .is_err(),
        "a startup idle/done made the final group ready for review"
    );

    send(&first, ProgramState::Working);
    send(&second, ProgramState::Working);
    send(&first, ProgramState::Done);
    send(&second, ProgramState::Idle);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), boards_rx.recv())
            .await
            .unwrap(),
        Some(true)
    );

    // Prompting one agent makes Finish unavailable until it reports done
    // again. The status callback proves the scheduler consumed the event.
    send(&first, ProgramState::Working);
    loop {
        let (name, state) = tokio::time::timeout(Duration::from_secs(5), statuses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if name == first && state == ProgramState::Working {
            break;
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), boards_rx.recv())
            .await
            .is_err(),
        "the board reopened while a final agent was working"
    );
    requests
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(EngineRequest::OpenControlBoard {
            step_name: first.clone(),
            launch_id: None,
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), boards_rx.recv())
            .await
            .unwrap(),
        Some(false)
    );
    send(&first, ProgramState::Done);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), boards_rx.recv())
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
        WorkflowOutcome::Completed
    );
    s.finish();
}

#[tokio::test]
async fn scratch_lease_spans_setup_single_steps_main_and_teardown_lifetime() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::scratch_lease_spans_setup_single_steps_main_and_teardown_lifetime"));
    let resolver =
        crate::data::fs::context_dirs::ContextDirResolver::from_env(&environment(&s)).unwrap();
    let (mut workflow, _) = engine(
        &s,
        Arc::new(Mutex::new(Trace::default())),
        false,
        0,
        false,
        false,
    )
    .await;
    let invocation = workflow.state().invocation_id;
    let dir = resolver.workflow_dir(invocation);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("note"), b"live").unwrap();
    assert!(
        resolver.remove_workflow_dir(invocation).is_err(),
        "lease is held before setup or main starts"
    );
    workflow.step_once().await.unwrap();
    assert!(
        resolver.remove_workflow_dir(invocation).is_err(),
        "single-step foreground runs retain scratch"
    );
    workflow.run_to_completion().await.unwrap();
    assert!(
        resolver.remove_workflow_dir(invocation).is_err(),
        "teardown can still use scratch after main completes"
    );
    drop(workflow);
    resolver.remove_workflow_dir(invocation).unwrap();
    assert!(!dir.exists());
}

/// A live container keeps the workspace access it launched with, so a prompt
/// must never be injected across a read-only/writable boundary.
#[tokio::test]
async fn continue_in_current_container_refuses_a_workspace_access_change() {
    let s = TestSandbox::for_test(TestCase::component("engine::workflow::contracts::continue_in_current_container_refuses_a_workspace_access_change"));
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    for (next_read_only, expect_offered) in [(true, false), (false, true)] {
        let mut workflow = definition(false);
        workflow.steps.truncate(2);
        workflow.steps[1].read_only_workspace = next_read_only;
        let trace = Arc::new(Mutex::new(Trace::default()));
        let (started, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(workflow).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(Frontend {
                    retries: 0,
                    failures: None,
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    hold: true,
                    started,
                }),
            },
        )
        .unwrap();
        assert_eq!(engine.launch_step().await.unwrap().0, "build");
        engine.state.set_status("build", StepState::Succeeded);
        let actions = engine.compute_available_actions().unwrap();
        assert_eq!(actions.can_continue_in_current_container, expect_offered);
        let err = engine
            .handle_continue_in_current_container("next")
            .unwrap_err()
            .to_string();
        // Same access reaches the (test) backend, which declines injection;
        // a changed access is refused before any injection is attempted.
        assert_eq!(err.contains("workspace access"), !expect_offered, "{err}");
        for tx in trace.lock().unwrap().held.drain(..) {
            let _ = tx.send(0);
        }
    }
    s.finish();
}

async fn stream_failure_recovery(parallel: bool) {
    let s = TestSandbox::for_test(TestCase::component(if parallel {
        "engine::workflow::contracts::parallel_stream_failure_can_be_retried"
    } else {
        "engine::workflow::contracts::stream_failure_can_be_retried"
    }));
    let trace = Arc::new(Mutex::new(Trace {
        wait_errors: VecDeque::from([Some(EngineError::ExecutionStreamFailed {
            reason: "guest exec channel closed".into(),
            stopped: true,
        })]),
        ..Default::default()
    }));
    let failures = Arc::new(Mutex::new(Vec::new()));
    let (mut workflow, _) = engine(&s, trace.clone(), false, 1, parallel, false).await;
    workflow.frontend = Box::new(Frontend {
        retries: 1,
        failures: Some(failures.clone()),
    });
    assert_eq!(
        workflow.run_to_completion().await.unwrap(),
        WorkflowOutcome::Completed
    );
    let launched = &trace.lock().unwrap().launched;
    assert_eq!(launched.iter().filter(|s| *s == "build").count(), 2);
    assert_eq!(launched.iter().filter(|s| *s == "lint").count(), 1);
    assert_eq!(launched.last().unwrap(), "publish");
    let failures = failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].step_name, "build");
    assert_eq!(failures[0].exit_code, -1);
    assert_eq!(failures[0].signal, None);
    assert!(failures[0]
        .detail_lines
        .iter()
        .any(|s| s == "Exit status unavailable"));
    assert!(failures[0]
        .detail_lines
        .iter()
        .any(|s| s.contains("guest exec channel closed")));
    assert!(!failures[0]
        .detail_lines
        .iter()
        .any(|s| s.starts_with("Ran for")));
    let saved = WorkflowStateStore::at_git_root(s.work())
        .load(None, "execution-contract")
        .unwrap()
        .unwrap();
    assert_eq!(saved.status_of("build"), Some(&StepState::Succeeded));
}

#[tokio::test]
async fn stream_failure_can_be_retried() {
    stream_failure_recovery(false).await;
}

#[tokio::test]
async fn parallel_stream_failure_can_be_retried() {
    stream_failure_recovery(true).await;
}

#[tokio::test]
async fn stream_failure_is_persisted_without_a_fabricated_exit() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::stream_failure_is_persisted_without_a_fabricated_exit",
    ));
    let trace = Arc::new(Mutex::new(Trace {
        wait_errors: VecDeque::from([Some(EngineError::ExecutionStreamFailed {
            reason: "output receiver lagged; lost 42 events".into(),
            stopped: true,
        })]),
        ..Default::default()
    }));
    let (mut workflow, _) = engine(&s, trace, false, 0, false, false).await;
    let outcome = workflow.step_once().await.unwrap();
    assert_eq!(outcome.status, WorkflowStepStatus::Failed { exit_code: -1 });
    assert!(workflow.last_exit_info.is_none());
    let saved = WorkflowStateStore::at_git_root(s.work())
        .load(None, "execution-contract")
        .unwrap()
        .unwrap();
    assert!(
        matches!(saved.status_of("build"), Some(StepState::Failed { exit_code: -1, error_message: Some(reason) }) if reason.contains("lost 42 events"))
    );
    assert_eq!(saved.status_of("lint"), Some(&StepState::Pending));
}

#[tokio::test]
async fn unconfirmed_stop_and_unrelated_errors_do_not_offer_retry() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::unconfirmed_stop_and_unrelated_errors_do_not_offer_retry",
    ));
    for error in [
        EngineError::ExecutionStreamFailed {
            reason: "guest disconnected; stop failed".into(),
            stopped: false,
        },
        EngineError::Other("unrelated runtime failure".into()),
    ] {
        let trace = Arc::new(Mutex::new(Trace {
            wait_errors: VecDeque::from([Some(error)]),
            ..Default::default()
        }));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let (mut workflow, _) = engine(&s, trace.clone(), false, 1, false, false).await;
        workflow.frontend = Box::new(Frontend {
            retries: 1,
            failures: Some(failures.clone()),
        });
        assert!(workflow.run_to_completion().await.is_err());
        assert_eq!(trace.lock().unwrap().launched, ["build"]);
        assert!(failures.lock().unwrap().is_empty());
    }
}

/// Retries the first failed step offered, then aborts on any later board.
/// Every status callback and board is forwarded so the test can observe what
/// the scheduler acted on.
struct RetryOnceFrontend {
    boards: tokio::sync::mpsc::UnboundedSender<Option<String>>,
    statuses: tokio::sync::mpsc::UnboundedSender<(String, ProgramState)>,
    retried: bool,
}

impl UserMessageSink for RetryOnceFrontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

impl WorkflowFrontend for RetryOnceFrontend {
    fn supports_interactive_recovery(&self) -> bool {
        true
    }

    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        self.boards.send(actions.focused_step.clone()).unwrap();
        if let (false, Some(step_name)) = (self.retried, actions.retry_failed_step.clone()) {
            self.retried = true;
            return Ok(NextAction::RetryFailedStep { step_name });
        }
        Ok(NextAction::Abort)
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
        Ok(YoloTickOutcome::Continue)
    }

    fn report_agent_status(&mut self, step_name: &str, status: Option<&EffectiveStatus>) {
        if let Some(status) = status {
            self.statuses
                .send((step_name.to_string(), status.state))
                .unwrap();
        }
    }

    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

/// WI 0113 F1: a status the first attempt of a parallel step still emits after
/// the step was retried travels the real stuck fan-in, but it is never taken
/// as the retry's: no status callback, no control board.
#[tokio::test]
async fn a_retried_parallel_step_ignores_its_previous_attempts_reports() {
    fn report(state: ProgramState) -> StuckEvent {
        StuckEvent::Reported(Some(EffectiveStatus {
            state,
            kind: None,
            progress: None,
            msg: None,
            app: None,
            id: None,
        }))
    }
    async fn next<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the scheduler acted in time")
            .expect("channel open")
    }

    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_retried_parallel_step_ignores_its_previous_attempts_reports",
    ));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (boards_tx, mut boards) = tokio::sync::mpsc::unbounded_channel();
    let (statuses_tx, mut statuses) = tokio::sync::mpsc::unbounded_channel();
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut workflow = definition(true);
    workflow.steps.truncate(2);
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(workflow).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(RetryOnceFrontend {
                boards: boards_tx,
                statuses: statuses_tx,
                retried: false,
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: true,
                started,
            }),
        },
    )
    .unwrap();
    let task = tokio::spawn(async move { engine.run_to_completion().await.unwrap() });
    let mut first_two = vec![next(&mut launches).await, next(&mut launches).await];
    first_two.sort();
    assert_eq!(first_two, ["build", "lint"]);
    let build_index = trace
        .lock()
        .unwrap()
        .launched
        .iter()
        .position(|s| s == "build")
        .unwrap();
    // Attempt A's status sender outlives its execution, as a runtime's
    // broadcast can: its forwarder into the fan-in stays live.
    let attempt_a = trace.lock().unwrap().reports["build"].clone();

    // A fails; the board offers the retry, which launches attempt B.
    trace.lock().unwrap().held[build_index].send(1).unwrap();
    next(&mut boards).await; // the failure board, which retries
    assert_eq!(next(&mut launches).await, "build");
    let attempt_b = trace.lock().unwrap().reports["build"].clone();
    assert!(!Arc::ptr_eq(&attempt_a, &attempt_b));

    // A's late `blocked` reaches the fan-in after the retry.
    attempt_a.send(report(ProgramState::Blocked)).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), statuses.recv())
            .await
            .is_err(),
        "the previous attempt's report was taken as the retry's"
    );
    assert!(
        boards.try_recv().is_err(),
        "the previous attempt's report opened a board"
    );

    // B's own report is still delivered and opens B's board (which aborts).
    attempt_b.send(report(ProgramState::Blocked)).unwrap();
    assert_eq!(
        next(&mut statuses).await,
        ("build".to_string(), ProgramState::Blocked)
    );
    assert_eq!(next(&mut boards).await.as_deref(), Some("build"));
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    s.finish();
}

/// WI 0119: an `on_failure` agent repairs one setup/teardown entry and gets
/// exactly that entry's working directory and mounted repositories.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_failure_agent_inherits_the_entry_repository_scope() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::on_failure_agent_inherits_the_entry_repository_scope",
    ));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (mut workflow, _) = engine(&s, trace.clone(), false, 0, false, false).await;
    let scoped = Workflow::parse(
        r#"
[[setup]]
type = "run_shell"
command = "npm ci"
repo = "web"
repos = ["web", "docs"]

[[setup]]
type = "run_shell"
command = "make"

[[step]]
name = "s"
prompt = "p"

[[teardown]]
type = "run_shell"
command = "npm test"
repo = "web"
repos = ["web"]
"#,
        crate::data::workflow_definition::WorkflowFormat::Toml,
    )
    .unwrap();
    workflow.workflow.setup = scoped.setup;
    workflow.workflow.teardown = scoped.teardown;
    let config = crate::data::workflow_definition::RemediationConfig {
        prompt: "fix it".into(),
        agent: Some("claude".into()),
        model: None,
        max_attempts: 1,
    };
    tokio::task::block_in_place(|| {
        workflow.launch_on_failure_agent(&config, Some((PhaseKind::Setup, 0)), None);
        workflow.launch_on_failure_agent(&config, Some((PhaseKind::Setup, 1)), None);
        workflow.launch_on_failure_agent(&config, Some((PhaseKind::Teardown, 0)), None);
        workflow.launch_on_failure_agent(&config, None, None);
    });
    let trace = trace.lock().unwrap();
    let scopes: Vec<_> = trace
        .steps
        .iter()
        .map(|step| {
            assert_eq!(step.name, "__on_failure__");
            (step.repo.as_deref(), step.repos.clone())
        })
        .collect();
    assert_eq!(
        scopes,
        [
            (
                Some("web"),
                Some(vec!["web".to_string(), "docs".to_string()])
            ),
            (None, None),
            (Some("web"), Some(vec!["web".to_string()])),
            (None, None),
        ]
    );
    drop(trace);
    s.finish();
}

/// A yolo frontend that records every countdown callback of either path
/// (`started:`/`tick:`/`finished:`/`board:` + step), answers
/// `user_interacting_with` from a switch the test flips, cancels a step's
/// countdown on its next tick once the test asks (the user's Esc), and
/// answers every board with `action` (Esc until the test changes it).
struct CountdownFrontend {
    events: tokio::sync::mpsc::UnboundedSender<String>,
    interacting: Arc<std::sync::atomic::AtomicBool>,
    cancel: Arc<Mutex<HashSet<String>>>,
    requests: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<EngineRequest>>>>,
    action: Arc<Mutex<NextAction>>,
    /// Steps whose countdown the user answers "act now" on its next tick.
    advance: Arc<Mutex<HashSet<String>>>,
}

impl CountdownFrontend {
    fn tick(&mut self, step_name: &str) -> YoloTickOutcome {
        if self.cancel.lock().unwrap().remove(step_name) {
            return YoloTickOutcome::Cancel;
        }
        if self.advance.lock().unwrap().remove(step_name) {
            return YoloTickOutcome::AdvanceNow;
        }
        let _ = self.events.send(format!("tick:{step_name}"));
        YoloTickOutcome::Continue
    }
}

impl UserMessageSink for CountdownFrontend {
    fn write_message(&mut self, message: UserMessage) {
        let _ = self
            .events
            .send(format!("{:?}:{}", message.level, message.text));
    }
    fn replay_queued(&mut self) {}
}

impl WorkflowFrontend for CountdownFrontend {
    fn supports_interactive_recovery(&self) -> bool {
        true
    }
    fn attach_engine(&mut self, handles: EngineHandles) {
        if let Some(requests) = handles.requests {
            *self.requests.lock().unwrap() = Some(requests);
        }
    }
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        let _ = self.events.send(format!(
            "board:{}",
            actions.focused_step.as_deref().unwrap_or_default()
        ));
        Ok(self.action.lock().unwrap().clone())
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn user_interacting_with(&self, _: &str) -> bool {
        self.interacting.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn yolo_countdown_started(&mut self, step_name: &str, _: CountdownKind) {
        let _ = self.events.send(format!("started:{step_name}"));
    }
    fn yolo_countdown_tick(
        &mut self,
        step_name: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(self.tick(step_name))
    }
    fn yolo_countdown_finished(&mut self, step_name: &str) {
        let _ = self.events.send(format!("finished:{step_name}"));
    }
    fn parallel_step_countdown_started(&mut self, step_name: &str, _: CountdownKind) {
        let _ = self.events.send(format!("started:{step_name}"));
    }
    fn parallel_step_yolo_countdown_tick(
        &mut self,
        step_name: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(self.tick(step_name))
    }
    fn parallel_step_yolo_countdown_finished(&mut self, step_name: &str) {
        let _ = self.events.send(format!("finished:{step_name}"));
    }
    fn report_step_interactive_launch(&mut self, step: &WorkflowStep, _: &str, _: Option<&str>) {
        let _ = self.events.send(format!("launch:{}", step.name));
    }
    fn report_container_exited(&mut self, exit_code: i32) {
        let _ = self.events.send(format!("exited:{exit_code}"));
    }
    fn report_parallel_step_exited(&mut self, step_name: &str, _: i32) {
        let _ = self.events.send(format!("step-exited:{step_name}"));
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

fn reported(state: ProgramState, msg: Option<&str>) -> StuckEvent {
    StuckEvent::Reported(Some(EffectiveStatus {
        state,
        kind: None,
        progress: None,
        msg: msg.map(str::to_string),
        app: None,
        id: None,
    }))
}

/// Wait for `want`, skipping every other event (ticks, other steps').
async fn next_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>, want: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if event == want {
                return;
            }
        }
        panic!("frontend dropped");
    })
    .await
    .unwrap_or_else(|_| panic!("no `{want}` in time"));
}

/// Everything the frontend saw within `quiet`.
async fn events_within(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    quiet: Duration,
) -> Vec<String> {
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(quiet, async {
        while let Some(event) = rx.recv().await {
            seen.push(event);
        }
    })
    .await;
    seen
}

type SharedRequests = Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<EngineRequest>>>>;

struct CountdownScenario {
    task: tokio::task::JoinHandle<(WorkflowEngine, Result<WorkflowOutcome, EngineError>)>,
    trace: Arc<Mutex<Trace>>,
    events: tokio::sync::mpsc::UnboundedReceiver<String>,
    launches: tokio::sync::mpsc::UnboundedReceiver<String>,
    interacting: Arc<std::sync::atomic::AtomicBool>,
    cancel: Arc<Mutex<HashSet<String>>>,
    requests: SharedRequests,
    action: Arc<Mutex<NextAction>>,
    advance: Arc<Mutex<HashSet<String>>>,
}

impl CountdownScenario {
    /// A yolo run of `build` and `lint`, side by side or one after the other,
    /// with every agent held until the test releases it.
    async fn start(s: &TestSandbox, parallel: bool) -> Self {
        let mut workflow = definition(parallel);
        workflow.steps.truncate(2);
        Self::start_with(s, workflow, Trace::default(), None).await
    }

    /// [`Self::start`] for any workflow, runtime behaviour and concurrency
    /// cap; returns once the first group is running.
    async fn start_with(
        s: &TestSandbox,
        workflow: Workflow,
        trace: Trace,
        max_concurrent: Option<usize>,
    ) -> Self {
        let group = workflow
            .steps
            .iter()
            .filter(|step| step.depends_on.is_empty())
            .count();
        let trace = Arc::new(Mutex::new(trace));
        let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
        let interacting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = Arc::new(Mutex::new(HashSet::new()));
        let requests: SharedRequests = Arc::new(Mutex::new(None));
        let action = Arc::new(Mutex::new(NextAction::Dismiss));
        let advance = Arc::new(Mutex::new(HashSet::new()));
        let (started, launches) = tokio::sync::mpsc::unbounded_channel();
        let session = Session::open_at_directory_root(
            s.work(),
            SessionOpenOptions {
                env: Some(environment(s)),
                ..Default::default()
            },
        )
        .unwrap();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(workflow).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(CountdownFrontend {
                    events: events_tx,
                    interacting: interacting.clone(),
                    cancel: cancel.clone(),
                    requests: requests.clone(),
                    action: action.clone(),
                    advance: advance.clone(),
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    hold: true,
                    started,
                }),
            },
        )
        .unwrap();
        engine.set_yolo(true);
        engine.max_concurrent = max_concurrent;
        let task = tokio::spawn(async move {
            let result = engine.run_to_completion().await;
            (engine, result)
        });
        let mut scenario = Self {
            task,
            trace,
            events,
            launches,
            interacting,
            cancel,
            requests,
            action,
            advance,
        };
        for _ in 0..group.min(max_concurrent.unwrap_or(group)) {
            scenario.launched().await;
        }
        scenario
    }

    async fn launched(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(5), self.launches.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn report(&self, step: &str, event: StuckEvent) {
        let sender = self.trace.lock().unwrap().reports[step].clone();
        sender.send(event).unwrap();
    }

    fn set_interacting(&self, on: bool) {
        self.interacting
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    fn esc(&self, step: &str) {
        self.cancel.lock().unwrap().insert(step.into());
    }

    fn ctrl_w(&self, step: &str) {
        self.requests
            .lock()
            .unwrap()
            .as_ref()
            .expect("engine attached its request channel")
            .send(EngineRequest::OpenControlBoard {
                step_name: step.into(),
                launch_id: None,
            })
            .unwrap();
    }

    /// Abort the run from its board and release every agent.
    async fn finish(mut self, s: TestSandbox) {
        self.answer(NextAction::Abort);
        self.ctrl_w("build");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !self.task.is_finished() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the run never ended"
            );
            for held in self.trace.lock().unwrap().held.drain(..) {
                let _ = held.send(0);
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), self.launches.recv()).await;
        }
        self.task.await.unwrap().1.unwrap();
        s.finish();
    }

    /// Answer every board from now on with `action`.
    fn answer(&self, action: NextAction) {
        *self.action.lock().unwrap() = action;
    }

    /// Let `step`'s `done` countdown run out at once.
    async fn auto_advance(&mut self, step: &str) {
        self.report(step, reported(ProgramState::Working, None));
        self.report(step, reported(ProgramState::Done, None));
        next_event(&mut self.events, &format!("started:{step}")).await;
        self.advance.lock().unwrap().insert(step.into());
    }

    /// The run's result, the engine and what the user saw since the last
    /// event the test read, with every agent released.
    async fn ended(
        mut self,
    ) -> (
        Result<WorkflowOutcome, EngineError>,
        WorkflowEngine,
        Vec<String>,
    ) {
        let (engine, result) = tokio::time::timeout(Duration::from_secs(10), &mut self.task)
            .await
            .expect("the run ended")
            .unwrap();
        for held in self.trace.lock().unwrap().held.drain(..) {
            let _ = held.send(0);
        }
        let seen = events_within(&mut self.events, Duration::from_millis(20)).await;
        (result, engine, seen)
    }
}

/// Esc or Ctrl-W on an agent's `done` countdown ends it for good: a repeat of
/// the same report (or a display-only update of it) does not bring it back,
/// closing the board does not bring it back, and only the agent's next
/// genuine `done` (after it worked again) counts down again.
async fn dismissed_countdown_stays_gone_until_a_new_done(s: TestSandbox, parallel: bool) {
    use ProgramState::{Done, Working};
    let mut run = CountdownScenario::start(&s, parallel).await;
    let quiet = Duration::from_millis(400);

    run.report("build", reported(Working, None));
    run.report("build", reported(Done, Some("all done")));
    next_event(&mut run.events, "started:build").await;
    next_event(&mut run.events, "tick:build").await;

    // Esc. The key press itself marks the user as interacting with `build`.
    run.set_interacting(true);
    run.esc("build");
    next_event(&mut run.events, "finished:build").await;
    run.set_interacting(false);

    run.report("build", reported(Done, Some("all done")));
    run.report("build", reported(Done, Some("still done")));
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        !seen.iter().any(|e| e == "started:build"),
        "a repeated report re-armed the dismissed countdown: {seen:?}"
    );

    // The agent works again and reports `done` again — word for word the
    // report the user dismissed: a fresh transition, so it counts down.
    run.report("build", reported(Working, None));
    run.report("build", reported(Done, Some("all done")));
    next_event(&mut run.events, "started:build").await;
    next_event(&mut run.events, "tick:build").await;

    // Ctrl-W ends the countdown and opens the board for that step; Esc on
    // the board leaves the countdown ended, repeats included.
    run.ctrl_w("build");
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        seen.iter().any(|e| e == "finished:build") && seen.iter().any(|e| e == "board:build"),
        "Ctrl-W did not end the countdown and open the board: {seen:?}"
    );
    run.report("build", reported(Done, None));
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        !seen
            .iter()
            .any(|e| e == "started:build" || e == "tick:build"),
        "the countdown came back after the board closed: {seen:?}"
    );
    run.report("build", reported(Working, None));
    run.report("build", reported(Done, None));
    next_event(&mut run.events, "started:build").await;
    run.finish(s).await;
}

#[tokio::test]
async fn dismissed_parallel_countdown_stays_gone_until_a_new_done() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::dismissed_parallel_countdown_stays_gone_until_a_new_done",
    ));
    dismissed_countdown_stays_gone_until_a_new_done(s, true).await;
}

#[tokio::test]
async fn dismissed_sequential_countdown_stays_gone_until_a_new_done() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::dismissed_sequential_countdown_stays_gone_until_a_new_done",
    ));
    dismissed_countdown_stays_gone_until_a_new_done(s, false).await;
}

/// Each parallel agent's countdown is its own: dismissing one leaves a
/// sibling's running. Active-tab suppression defers only the *start* of an
/// `AgentDone` countdown, as on the sequential path: a `done` that arrives
/// while the user is typing shows nothing until they stop.
#[tokio::test]
async fn parallel_countdowns_are_per_agent_and_defer_only_their_start() {
    use ProgramState::{Done, Working};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::parallel_countdowns_are_per_agent_and_defer_only_their_start",
    ));
    let quiet = Duration::from_millis(400);
    let mut run = CountdownScenario::start(&s, true).await;
    run.report("build", reported(Working, None));
    run.report("lint", reported(Working, None));
    run.report("build", reported(Done, None));
    run.report("lint", reported(Done, None));
    next_event(&mut run.events, "started:build").await;
    next_event(&mut run.events, "started:lint").await;

    run.esc("build");
    let seen = events_within(&mut run.events, quiet).await;
    assert!(seen.iter().any(|e| e == "finished:build"), "{seen:?}");
    assert!(!seen.iter().any(|e| e == "finished:lint"), "{seen:?}");
    assert!(seen.iter().any(|e| e == "tick:lint"), "{seen:?}");

    // `build` reports a new `done` while the user is typing: nothing shows.
    run.report("build", reported(Working, None));
    run.set_interacting(true);
    run.report("build", reported(Done, None));
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.ends_with(":build")),
        "a deferred countdown was shown: {seen:?}"
    );
    run.set_interacting(false);
    next_event(&mut run.events, "started:build").await;
    next_event(&mut run.events, "tick:build").await;
    run.finish(s).await;
}

/// #139: an agent that settles `idle`/`done` at startup — before it was ever
/// seen working — arms nothing; once it worked, its `done` counts down once,
/// and identical repeats inside that transition neither restart nor stack a
/// second countdown.
async fn startup_idle_never_arms_a_completion_countdown(s: TestSandbox, parallel: bool) {
    use ProgramState::{Done, Idle, Working};
    let mut run = CountdownScenario::start(&s, parallel).await;
    let quiet = Duration::from_millis(400);

    run.report("build", reported(Idle, None));
    run.report("build", reported(Done, Some("ready")));
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        !seen
            .iter()
            .any(|e| e == "started:build" || e == "tick:build"),
        "a startup report armed a completion countdown: {seen:?}"
    );

    run.report("build", reported(Working, None));
    run.report("build", reported(Done, Some("finished")));
    next_event(&mut run.events, "started:build").await;
    next_event(&mut run.events, "tick:build").await;
    run.report("build", reported(Done, Some("finished")));
    run.report("build", reported(Done, Some("finished, really")));
    let seen = events_within(&mut run.events, quiet).await;
    assert!(
        seen.iter().any(|e| e == "tick:build")
            && !seen
                .iter()
                .any(|e| e == "started:build" || e == "finished:build"),
        "a repeated report restarted the running countdown: {seen:?}"
    );
    run.finish(s).await;
}

#[tokio::test]
async fn startup_idle_never_arms_a_sequential_completion_countdown() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::startup_idle_never_arms_a_sequential_completion_countdown",
    ));
    startup_idle_never_arms_a_completion_countdown(s, false).await;
}

#[tokio::test]
async fn startup_idle_never_arms_a_parallel_completion_countdown() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::startup_idle_never_arms_a_parallel_completion_countdown",
    ));
    startup_idle_never_arms_a_completion_countdown(s, true).await;
}

/// The pure completion rule, per execution: startup idle is withheld, a
/// dismissal covers its transition only (display-only updates included), the
/// agent working again — reported or only seen by the tracker's epoch —
/// re-arms the next `done` even with identical text, and a fresh execution
/// inherits nothing.
#[test]
fn completion_arm_is_execution_scoped() {
    use program_status::{CompletionArm, ReportAdmission::*};
    use ProgramState::{Blocked, Done, Idle, Working};
    let status = |state, msg: Option<&str>| EffectiveStatus {
        state,
        kind: None,
        progress: None,
        msg: msg.map(str::to_string),
        app: None,
        id: None,
    };
    let done = status(Done, Some("all done"));
    let mut arm = CompletionArm::new();
    assert_eq!(arm.admit(Some(&status(Idle, None)), Some(0)), BeforeWorking);
    assert_eq!(arm.admit(Some(&done), Some(0)), BeforeWorking);
    assert_eq!(arm.admit(Some(&status(Blocked, None)), Some(0)), Act);
    assert_eq!(arm.admit(Some(&status(Working, None)), Some(1)), Act);
    assert_eq!(arm.admit(Some(&done), Some(1)), Act);

    arm.dismiss(CountdownKind::AgentDone, Some(&done), Some(1));
    assert_eq!(arm.admit(Some(&done), Some(1)), DismissedRepeat);
    assert_eq!(
        arm.admit(Some(&status(Done, Some("still"))), Some(1)),
        DismissedRepeat
    );
    // Settling from the dismissed `done` to `idle`, with no work between, is
    // the same completion transition: it never re-arms (review A3).
    assert_eq!(
        arm.admit(Some(&status(Idle, None)), Some(1)),
        DismissedRepeat
    );
    // Working the report stream never published: the tracker saw it.
    assert_eq!(arm.admit(Some(&done), Some(2)), Act);

    arm.dismiss(CountdownKind::AgentDone, Some(&done), None);
    assert_eq!(arm.admit(Some(&status(Working, None)), None), Act);
    assert_eq!(arm.admit(Some(&done), None), Act);

    // A silence countdown has no report to hold back.
    arm.dismiss(CountdownKind::StuckStep, Some(&done), None);
    assert_eq!(arm.admit(Some(&done), None), Act);

    // Work that happened while a countdown ran (its reports never passed
    // through `admit`) belongs to the transition dismissed after it: the
    // next repeat stays dismissed (review A4).
    let mut running = CompletionArm::new();
    assert_eq!(running.admit(Some(&status(Working, None)), Some(1)), Act);
    assert_eq!(running.admit(Some(&done), Some(1)), Act);
    running.dismiss(CountdownKind::AgentDone, Some(&done), Some(3));
    assert_eq!(running.admit(Some(&done), Some(3)), DismissedRepeat);
    assert_eq!(running.admit(Some(&done), Some(4)), Act);

    let mut next_attempt = CompletionArm::new();
    assert!(!next_attempt.observed_working());
    assert_eq!(next_attempt.admit(Some(&done), Some(0)), BeforeWorking);
}

/// The tracker counts every entry into `working`, including one the sampled
/// report stream would miss between two `done`s.
#[test]
fn tracker_counts_each_entry_into_working() {
    use crate::engine::agent_runtime::program_status::{Osc7501Scanner, ProgramStatusTracker};
    let mut tracker = ProgramStatusTracker::new();
    let mut scanner = Osc7501Scanner::new();
    let now = std::time::Instant::now();
    let mut feed = |tracker: &mut ProgramStatusTracker, state: &str| {
        let bytes = format!("\x1b]7501;state={state}\x07");
        for event in scanner.feed(bytes.as_bytes()).events {
            tracker.apply(&event, now);
        }
    };
    feed(&mut tracker, "idle");
    assert_eq!(tracker.working_epoch(), 0);
    feed(&mut tracker, "working");
    feed(&mut tracker, "working");
    assert_eq!(tracker.working_epoch(), 1);
    feed(&mut tracker, "done");
    feed(&mut tracker, "working");
    feed(&mut tracker, "done");
    assert_eq!(tracker.working_epoch(), 2);
    tracker.reset();
    assert_eq!(tracker.working_epoch(), 0);
}

/// #126/#139: an `on_failure` agent gets the same countdown hooks as a step,
/// under the same completion rule, and each attempt is a new execution:
/// attempt one's working/dismissal never arms attempt two. Expiry stops and
/// reaps the agent before the remediation returns, and every way out reports
/// the agent's container as exited so the frontend finishes its view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_failure_countdowns_match_steps_and_are_scoped_to_each_attempt() {
    use ProgramState::{Done, Working};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::on_failure_countdowns_match_steps_and_are_scoped_to_each_attempt",
    ));
    let label = "on_failure: npm test";
    let quiet = Duration::from_millis(400);
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Arc::new(Mutex::new(HashSet::new()));
    let advance = Arc::new(Mutex::new(HashSet::new()));
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(definition(false)).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(CountdownFrontend {
                events: events_tx,
                interacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cancel: cancel.clone(),
                requests: Arc::new(Mutex::new(None)),
                action: Arc::new(Mutex::new(NextAction::Dismiss)),
                advance: advance.clone(),
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: true,
                started,
            }),
        },
    )
    .unwrap();
    engine.set_yolo(true);
    let spec = || RemediationAgentSpec {
        label: label.into(),
        prompt: "fix it".into(),
        agent: AgentName::new("claude").unwrap(),
        model: None,
        extra_overlays: None,
        command_mounts: Vec::new(),
        repo: None,
        repos: None,
    };
    let report = |event: StuckEvent| {
        let sender = trace.lock().unwrap().reports["__on_failure__"].clone();
        sender.send(event).unwrap();
    };
    let launched = |launches: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
        let next = launches.try_recv();
        assert_eq!(next.as_deref(), Ok("__on_failure__"));
    };

    // Attempt one.
    let first_session = session.clone();
    let first_spec = spec();
    let attempt = tokio::spawn(async move {
        let code = engine
            .run_remediation_agent(&first_session, first_spec)
            .await;
        (engine, code)
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !trace.lock().unwrap().reports.contains_key("__on_failure__") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    launched(&mut launches);
    next_event(&mut events, "launch:__on_failure__").await;
    subscribed(&trace).await;

    report(reported(Done, Some("nothing to do")));
    let seen = events_within(&mut events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.starts_with("started:")),
        "startup done armed the remediation countdown: {seen:?}"
    );
    report(reported(Working, None));
    report(reported(Done, Some("fixed")));
    next_event(&mut events, &format!("started:{label}")).await;
    next_event(&mut events, &format!("tick:{label}")).await;
    cancel.lock().unwrap().insert(label.to_string());
    next_event(&mut events, &format!("finished:{label}")).await;
    report(reported(Done, Some("fixed")));
    let seen = events_within(&mut events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.starts_with("started:")),
        "a repeat re-armed the dismissed remediation countdown: {seen:?}"
    );
    report(reported(Working, None));
    report(reported(Done, Some("fixed")));
    next_event(&mut events, &format!("started:{label}")).await;
    advance.lock().unwrap().insert(label.to_string());
    let (mut engine, code) = tokio::time::timeout(Duration::from_secs(10), attempt)
        .await
        .unwrap()
        .unwrap();
    let code = code.unwrap();
    assert_eq!(
        code, KILLED_EXIT_CODE,
        "the reaped agent's own exit is reported"
    );
    assert!(trace
        .lock()
        .unwrap()
        .cancelled
        .lock()
        .unwrap()
        .contains("__on_failure__"));
    let seen = events_within(&mut events, Duration::from_millis(50)).await;
    let finished = seen.iter().position(|e| e == &format!("finished:{label}"));
    let exited = seen
        .iter()
        .position(|e| e == &format!("exited:{KILLED_EXIT_CODE}"));
    assert!(
        matches!((finished, exited), (Some(f), Some(x)) if f < x),
        "the countdown ends before the agent's view: {seen:?}"
    );

    // Attempt two: a new execution with nothing carried over.
    let second_session = session.clone();
    let second_spec = spec();
    let attempt = tokio::spawn(async move {
        engine
            .run_remediation_agent(&second_session, second_spec)
            .await
            .map_err(|e| format!("{e:?}"))
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(name) = launches.try_recv() {
                assert_eq!(name, "__on_failure__");
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    next_event(&mut events, "launch:__on_failure__").await;
    subscribed(&trace).await;
    report(reported(Done, Some("fixed")));
    let seen = events_within(&mut events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.starts_with("started:")),
        "attempt two inherited attempt one's observed work: {seen:?}"
    );
    // A real exit completes normally and finishes the view.
    for held in trace.lock().unwrap().held.drain(..) {
        let _ = held.send(0);
    }
    let code = tokio::time::timeout(Duration::from_secs(10), attempt)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(code, 0);
    next_event(&mut events, "exited:0").await;
    s.finish();
}

/// What a phase remediation shows a frontend, in order.
#[derive(Default)]
struct PhaseOrderFrontend {
    events: Arc<Mutex<Vec<String>>>,
}

impl UserMessageSink for PhaseOrderFrontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

impl WorkflowFrontend for PhaseOrderFrontend {
    fn attach_engine(&mut self, handles: EngineHandles) {
        if handles.stuck.is_some() {
            assert!(handles.step.is_none());
            self.events.lock().unwrap().push("agent-status".into());
        }
    }
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        _: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        Ok(NextAction::Abort)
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
        Ok(YoloTickOutcome::Continue)
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
    fn report_step_interactive_launch(&mut self, step: &WorkflowStep, _: &str, _: Option<&str>) {
        self.events
            .lock()
            .unwrap()
            .push(format!("launch:{}", step.name));
    }
    fn report_container_exited(&mut self, exit_code: i32) {
        self.events
            .lock()
            .unwrap()
            .push(format!("exited:{exit_code}"));
    }
    fn on_phase_step_started(&mut self, _: PhaseKind, description: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("started:{description}"));
    }
    fn on_phase_step_attempt_failed(&mut self, _: PhaseKind, _: &str, exit_code: i32) {
        self.events
            .lock()
            .unwrap()
            .push(format!("attempt-failed:{exit_code}"));
    }
    fn on_phase_step_fixing(&mut self, _: PhaseKind, _: &str, attempt: u32, _: u32) {
        self.events
            .lock()
            .unwrap()
            .push(format!("fixing:{attempt}"));
    }
    fn on_phase_step_completed(&mut self, _: PhaseKind, description: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("completed:{description}"));
    }
    fn on_phase_step_failed(&mut self, _: PhaseKind, description: &str, code: i32, _: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("failed:{description}:{code}"));
    }
}

/// #126: teardown shell fails -> on_failure agent -> retried shell fails ->
/// a second agent -> retried shell passes. Each execution's view ends before
/// the next begins: the failed attempt's before the agent launches, the
/// agent's before the retry starts, and every retry is announced as a new run
/// of the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_remediation_hands_the_window_over_in_event_order() {
    use crate::data::workflow_definition::TeardownStep;
    use crate::engine::agent_runtime::background::ExecOutput;
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::teardown_remediation_hands_the_window_over_in_event_order",
    ));

    struct Shell(Arc<Mutex<VecDeque<i32>>>);
    impl AgentExec for Shell {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            let exit_code = self.0.lock().unwrap().pop_front().unwrap_or(0);
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: if exit_code == 0 {
                    String::new()
                } else {
                    "boom".into()
                },
                exit_code,
            })
        }
    }

    let trace = Arc::new(Mutex::new(Trace::default()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let (started, _launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(definition(false)).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(PhaseOrderFrontend {
                events: events.clone(),
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: false,
                started,
            }),
        },
    )
    .unwrap();
    let teardown = [TeardownStep::RunShell {
        command: "npm test".into(),
        env: None,
    }];
    let config = crate::data::workflow_definition::RemediationConfig {
        prompt: "fix it".into(),
        agent: Some("claude".into()),
        model: None,
        max_attempts: 2,
    };
    engine.declare_phase_steps(&[], &teardown).unwrap();
    let exits = Arc::new(Mutex::new(VecDeque::from([3, 4, 0])));
    let outcome = tokio::task::block_in_place(|| {
        engine.run_phase(PhaseKind::Teardown, &teardown, &[], &[Some(config)], |_| {
            Ok(Box::new(Shell(exits.clone())) as Box<dyn AgentExec>)
        })
    })
    .unwrap();
    assert!(!outcome.any_failed);
    let events = events.lock().unwrap().clone();
    let shell = events[0].strip_prefix("started:").unwrap().to_string();
    let expected: Vec<String> = [
        format!("started:{shell}"),
        "attempt-failed:3".into(),
        "fixing:1".into(),
        "launch:__on_failure__".into(),
        "agent-status".into(),
        "exited:0".into(),
        format!("started:{shell}"),
        "attempt-failed:4".into(),
        "fixing:2".into(),
        "launch:__on_failure__".into(),
        "agent-status".into(),
        "exited:0".into(),
        format!("started:{shell}"),
        format!("completed:{shell}"),
    ]
    .into();
    assert_eq!(events, expected);
    assert_eq!(trace.lock().unwrap().launched.len(), 2);
    s.finish();
}

/// Wait for the first event starting with `prefix` and return the rest of it.
async fn next_event_after(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    prefix: &str,
) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if let Some(rest) = event.strip_prefix(prefix) {
                return rest.to_string();
            }
        }
        panic!("frontend dropped");
    })
    .await
    .unwrap_or_else(|_| panic!("no `{prefix}…` in time"))
}

/// A teardown `RunShell` whose command exits with `exits` in turn, its
/// `on_failure` agents held open, run through `run_phase` on `engine`.
/// Returns the phase outcome and the engine once the phase ends.
fn spawn_failing_teardown(
    mut engine: WorkflowEngine,
    exits: &[i32],
    max_attempts: u32,
) -> tokio::task::JoinHandle<(WorkflowEngine, PhaseOutcome)> {
    use crate::data::workflow_definition::TeardownStep;
    use crate::engine::agent_runtime::background::ExecOutput;
    struct Shell(Arc<Mutex<VecDeque<i32>>>);
    impl AgentExec for Shell {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            let exit_code = self.0.lock().unwrap().pop_front().unwrap_or(0);
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code,
            })
        }
    }
    let exits = Arc::new(Mutex::new(VecDeque::from(exits.to_vec())));
    tokio::spawn(async move {
        let teardown = [TeardownStep::RunShell {
            command: "npm test".into(),
            env: None,
        }];
        let config = crate::data::workflow_definition::RemediationConfig {
            prompt: "fix it".into(),
            agent: Some("claude".into()),
            model: None,
            max_attempts,
        };
        engine.declare_phase_steps(&[], &teardown).unwrap();
        let outcome = tokio::task::block_in_place(|| {
            engine.run_phase(PhaseKind::Teardown, &teardown, &[], &[Some(config)], |_| {
                Ok(Box::new(Shell(exits.clone())) as Box<dyn AgentExec>)
            })
        })
        .unwrap();
        (engine, outcome)
    })
}

/// Wait for the next `on_failure` agent to be launched.
async fn remediation_agent_launched(launches: &mut tokio::sync::mpsc::UnboundedReceiver<String>) {
    let name = tokio::time::timeout(Duration::from_secs(5), launches.recv())
        .await
        .expect("the on_failure agent launched");
    assert_eq!(name.as_deref(), Some("__on_failure__"));
}

/// Wait for the next `on_failure` agent to be launched and watched.
async fn remediation_agent_watched(
    launches: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    trace: &Arc<Mutex<Trace>>,
) {
    remediation_agent_launched(launches).await;
    subscribed(trace).await;
}

/// #145: under yolo a teardown `on_failure` agent counts down like a step,
/// for a `done` report and for silence, even when a Ctrl-W was pressed while
/// nothing could answer it. Setup and teardown have no control board, so a
/// request made there is dropped; it must not wait in the queue and dismiss
/// the agent's countdown the moment it starts, after which nothing restarts
/// it and teardown never goes on. Expiry stops the agent and the failed
/// command is retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_on_failure_countdown_survives_a_board_request_nobody_answered() {
    use ProgramState::{Done, Working};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::teardown_on_failure_countdown_survives_a_board_request_nobody_answered",
    ));
    let quiet = Duration::from_millis(400);
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let advance = Arc::new(Mutex::new(HashSet::new()));
    let requests = Arc::new(Mutex::new(None));
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(definition(false)).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(CountdownFrontend {
                events: events_tx,
                interacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cancel: Arc::new(Mutex::new(HashSet::new())),
                requests: requests.clone(),
                action: Arc::new(Mutex::new(NextAction::Dismiss)),
                advance: advance.clone(),
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: true,
                started,
            }),
        },
    )
    .unwrap();
    engine.set_yolo(true);
    let ctrl_w = || {
        let sender = requests.lock().unwrap().clone().expect("engine attached");
        sender
            .send(EngineRequest::OpenControlBoard {
                step_name: String::new(),
                launch_id: None,
            })
            .unwrap();
    };
    let report = |event: StuckEvent| {
        let sender = trace.lock().unwrap().reports["__on_failure__"].clone();
        sender.send(event).unwrap();
    };
    // Pressed before teardown, e.g. while the final step's board was opening.
    ctrl_w();
    // The command fails, fails again after the first repair, then passes.
    let phase = spawn_failing_teardown(engine, &[3, 4, 0], 2);

    // Attempt one: the agent works, then reports `done` and stays alive.
    remediation_agent_watched(&mut launches, &trace).await;
    ctrl_w();
    report(reported(Working, None));
    report(reported(Done, Some("fixed")));
    let label = next_event_after(&mut events, "started:").await;
    assert!(label.starts_with("on_failure: "), "{label}");
    let seen = events_within(&mut events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.starts_with("finished:")),
        "an unanswered Ctrl-W dismissed the `done` countdown: {seen:?}"
    );
    assert!(seen.contains(&format!("tick:{label}")), "{seen:?}");
    advance.lock().unwrap().insert(label.clone());
    next_event(&mut events, &format!("finished:{label}")).await;

    // Attempt two: the agent never reports and goes silent.
    remediation_agent_watched(&mut launches, &trace).await;
    ctrl_w();
    report(StuckEvent::Stuck);
    next_event(&mut events, &format!("started:{label}")).await;
    let seen = events_within(&mut events, quiet).await;
    assert!(
        !seen.iter().any(|e| e.starts_with("finished:")),
        "an unanswered Ctrl-W dismissed the silence countdown: {seen:?}"
    );
    advance.lock().unwrap().insert(label.clone());

    let (_engine, outcome) = tokio::time::timeout(Duration::from_secs(10), phase)
        .await
        .expect("teardown went on after the countdowns expired")
        .unwrap();
    assert!(!outcome.any_failed, "the second retry passed");
    let t = trace.lock().unwrap();
    assert_eq!(t.launched, ["__on_failure__", "__on_failure__"]);
    assert_eq!(t.stopped, ["__on_failure__", "__on_failure__"]);
    drop(t);
    s.finish();
}

/// #145: with nobody attending, a teardown `on_failure` agent that reports
/// `done` counts down without `--yolo` too, so an unattended run never waits
/// for a person. Silence alone does not stop it: without yolo an agent that
/// never reports may be busy with a long, quiet command. An attended run
/// without yolo still leaves the agent to its user: nothing counts down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unattended_teardown_on_failure_counts_down_without_yolo() {
    use ProgramState::{Done, Working};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::unattended_teardown_on_failure_counts_down_without_yolo",
    ));
    let quiet = Duration::from_millis(400);
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    for unattended in [true, false] {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let advance = Arc::new(Mutex::new(HashSet::new()));
        let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(definition(false)).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(CountdownFrontend {
                    events: events_tx,
                    interacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    cancel: Arc::new(Mutex::new(HashSet::new())),
                    requests: Arc::new(Mutex::new(None)),
                    action: Arc::new(Mutex::new(NextAction::Dismiss)),
                    advance: advance.clone(),
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    hold: true,
                    started,
                }),
            },
        )
        .unwrap();
        engine.set_non_interactive(unattended);
        // An attended run without yolo does not listen: a send may find no
        // receiver.
        let report = |event: StuckEvent| {
            let sender = trace.lock().unwrap().reports["__on_failure__"].clone();
            let _ = sender.send(event);
        };
        let phase = spawn_failing_teardown(engine, &[3, 4, 0], 2);

        if !unattended {
            remediation_agent_launched(&mut launches).await;
            next_event(&mut events, "launch:__on_failure__").await;
            report(reported(Working, None));
            report(reported(Done, Some("fixed")));
            report(StuckEvent::Stuck);
            let seen = events_within(&mut events, quiet).await;
            assert!(
                !seen.iter().any(|e| e.starts_with("started:")),
                "an attended run without yolo counted down: {seen:?}"
            );
            // Its user closes each agent.
            for held in trace.lock().unwrap().held.drain(..) {
                let _ = held.send(0);
            }
            remediation_agent_launched(&mut launches).await;
            for held in trace.lock().unwrap().held.drain(..) {
                let _ = held.send(0);
            }
            let (_engine, outcome) = tokio::time::timeout(Duration::from_secs(10), phase)
                .await
                .unwrap()
                .unwrap();
            assert!(!outcome.any_failed);
            assert!(trace.lock().unwrap().stopped.is_empty());
            continue;
        }
        remediation_agent_watched(&mut launches, &trace).await;
        report(reported(Working, None));
        report(reported(Done, Some("fixed")));
        let label = next_event_after(&mut events, "started:").await;
        advance.lock().unwrap().insert(label.clone());
        next_event(&mut events, &format!("finished:{label}")).await;

        remediation_agent_watched(&mut launches, &trace).await;
        // Attempt two never reports: a long, quiet command is not cut short,
        // and the agent's own exit ends the attempt.
        report(StuckEvent::Stuck);
        let seen = events_within(&mut events, quiet).await;
        assert!(
            !seen.iter().any(|e| e.starts_with("started:")),
            "silence alone counted down without yolo: {seen:?}"
        );
        for held in trace.lock().unwrap().held.drain(..) {
            let _ = held.send(0);
        }

        let (_engine, outcome) = tokio::time::timeout(Duration::from_secs(10), phase)
            .await
            .expect("teardown went on with nobody attending")
            .unwrap();
        assert!(!outcome.any_failed, "the second retry passed");
        assert_eq!(trace.lock().unwrap().stopped, ["__on_failure__"]);
    }
    s.finish();
}

/// #145: a `done` that arrives while the user is typing holds its countdown
/// back. Ctrl-W pressed then answers no countdown and, in teardown, opens no
/// board, so the countdown still starts once the user is quiet.
///
/// A Ctrl-W made during a setup command is dropped with the phase: it opens
/// no board over the first workflow step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_request_in_setup_or_teardown_neither_ends_a_held_back_countdown_nor_outlives_the_phase(
) {
    use ProgramState::{Done, Working};
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_board_request_in_setup_or_teardown_neither_ends_a_held_back_countdown_nor_outlives_the_phase",
    ));
    let quiet = Duration::from_millis(400);
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    for kind in [PhaseKind::Teardown, PhaseKind::Setup] {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let interacting = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let requests: SharedRequests = Arc::new(Mutex::new(None));
        let advance = Arc::new(Mutex::new(HashSet::new()));
        let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(definition(false)).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(CountdownFrontend {
                    events: events_tx,
                    interacting: interacting.clone(),
                    cancel: Arc::new(Mutex::new(HashSet::new())),
                    requests: requests.clone(),
                    action: Arc::new(Mutex::new(NextAction::Abort)),
                    advance: advance.clone(),
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    hold: true,
                    started,
                }),
            },
        )
        .unwrap();
        engine.set_yolo(true);
        let sender = requests.lock().unwrap().clone().expect("engine attached");
        let ctrl_w = || {
            sender
                .send(EngineRequest::OpenControlBoard {
                    step_name: String::new(),
                    launch_id: None,
                })
                .unwrap();
        };

        if kind == PhaseKind::Setup {
            ctrl_w();
            engine
                .run_phase(
                    PhaseKind::Setup,
                    &[] as &[crate::data::workflow_definition::SetupStep],
                    &[],
                    &[],
                    |_| unreachable!("no setup step to run"),
                )
                .unwrap();
            let run = tokio::spawn(async move { engine.run_to_completion().await });
            next_event(&mut events, "launch:build").await;
            let seen = events_within(&mut events, quiet).await;
            assert!(
                !seen.iter().any(|e| e.starts_with("board:")),
                "a Ctrl-W from setup opened a board over the first step: {seen:?}"
            );
            // Ctrl-W on the step itself still opens one (answered Abort).
            ctrl_w();
            next_event(&mut events, "board:build").await;
            tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("the run ended")
                .unwrap()
                .unwrap();
            continue;
        }

        let phase = spawn_failing_teardown(engine, &[3, 0], 1);
        remediation_agent_watched(&mut launches, &trace).await;
        let report = |event: StuckEvent| {
            let sender = trace.lock().unwrap().reports["__on_failure__"].clone();
            sender.send(event).unwrap();
        };
        report(reported(Working, None));
        report(reported(Done, Some("fixed")));
        let seen = events_within(&mut events, quiet).await;
        assert!(
            !seen.iter().any(|e| e.starts_with("started:")),
            "the countdown started while the user was typing: {seen:?}"
        );
        ctrl_w();
        assert!(events_within(&mut events, quiet).await.is_empty());
        interacting.store(false, std::sync::atomic::Ordering::SeqCst);
        let label = next_event_after(&mut events, "started:").await;
        advance.lock().unwrap().insert(label);
        let (_engine, outcome) = tokio::time::timeout(Duration::from_secs(10), phase)
            .await
            .expect("teardown went on after the countdown expired")
            .unwrap();
        assert!(!outcome.any_failed, "the retry passed");
        assert_eq!(trace.lock().unwrap().stopped, ["__on_failure__"]);
    }
    s.finish();
}

/// #126, poll_ci remediation: republishing the agent's CI fix runs each commit
/// and push command as its own titled run of the step window, closed before
/// the next one (and before the retry) — never an untitled window that the
/// retry replaces unseen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn republishing_a_ci_fix_titles_and_closes_each_publication_window() {
    use crate::data::workflow_definition::TeardownStep;
    use crate::engine::agent_runtime::background::ExecOutput;
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::republishing_a_ci_fix_titles_and_closes_each_publication_window",
    ));
    struct Shell(Arc<Mutex<VecDeque<i32>>>);
    impl AgentExec for Shell {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            let exit_code = self.0.lock().unwrap().pop_front().unwrap_or(0);
            Ok(ExecOutput {
                stdout: "published\n".into(),
                stderr: String::new(),
                exit_code,
            })
        }
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let (started, _launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(definition(false)).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(PhaseOrderFrontend {
                events: events.clone(),
            }),
            agent_factory: Box::new(Runtime {
                trace: Arc::new(Mutex::new(Trace::default())),
                hold: false,
                started,
            }),
        },
    )
    .unwrap();
    let teardown = [
        TeardownStep::CommitChanges {
            message: "fix".into(),
            add_all: true,
        },
        TeardownStep::PushBranch {
            remote: None,
            branch: None,
        },
    ];
    engine.declare_phase_steps(&[], &teardown).unwrap();
    let names: Vec<String> = engine
        .state
        .phase_step_states(PhaseKind::Teardown)
        .iter()
        .map(|step| step.description.clone())
        .collect();
    let exits = Arc::new(Mutex::new(VecDeque::from([0, 5])));
    let republish: Vec<(usize, &TeardownStep)> = teardown.iter().enumerate().collect();
    tokio::task::block_in_place(|| {
        engine.republish_ci_fix(PhaseKind::Teardown, &republish, &[], &mut |_| {
            Ok(Box::new(Shell(exits.clone())) as Box<dyn AgentExec>)
        })
    });
    assert_eq!(
        events.lock().unwrap().clone(),
        vec![
            format!("started:{}", names[0]),
            format!("completed:{}", names[0]),
            format!("started:{}", names[1]),
            "attempt-failed:5".to_string(),
        ]
    );
    s.finish();
}

/// Wait until the engine subscribed to the current `on_failure` execution's
/// reports, so a report the test sends next is never dropped.
async fn subscribed(trace: &Arc<Mutex<Trace>>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let count = trace
                .lock()
                .unwrap()
                .reports
                .get("__on_failure__")
                .map(|sender| sender.receiver_count())
                .unwrap_or(0);
            if count > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the engine subscribed to the on_failure agent's reports");
}

/// `names` side by side, then `publish`, so `names` is not the final review
/// group.
fn group_then_publish(names: &[&str]) -> Workflow {
    let mut workflow = definition(false);
    let publish = WorkflowStep {
        depends_on: names.iter().map(|name| name.to_string()).collect(),
        ..workflow.steps[2].clone()
    };
    workflow.steps = names
        .iter()
        .map(|name| WorkflowStep {
            name: name.to_string(),
            ..workflow.steps[0].clone()
        })
        .chain([publish])
        .collect();
    workflow
}

/// The warnings about agents that could not be stopped.
fn failed_stops(seen: &[String]) -> Vec<&String> {
    seen.iter()
        .filter(|e| e.contains("it may still be running"))
        .collect()
}

fn failed_stop(step: &str) -> String {
    format!(
        "Warning:stopping step '{step}' (awman-{step}) failed; it may still be running: \
         the runtime did not answer"
    )
}

/// Every stop of a group is under way before any of them finishes, and the
/// single-threaded runtime keeps ticking meanwhile. The agent that cannot be
/// stopped is the only one reported.
#[tokio::test]
async fn a_group_stops_concurrently_without_blocking_the_runtime() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_group_stops_concurrently_without_blocking_the_runtime",
    ));
    let names = ["a", "b", "c", "d"];
    for unstoppable in [None, Some("c")] {
        let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        let gate = StopGate {
            arrived,
            open: Arc::default(),
        };
        let trace = Trace {
            stop_gate: Some(gate.clone()),
            unstoppable: unstoppable.into_iter().map(str::to_string).collect(),
            ..Default::default()
        };
        let run = CountdownScenario::start_with(&s, group_then_publish(&names), trace, None).await;
        let trace = run.trace.clone();
        run.answer(NextAction::Abort);
        run.ctrl_w("a");

        let expected: Vec<_> = names
            .into_iter()
            .filter(|name| Some(*name) != unstoppable)
            .collect();
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut stopping = Vec::new();
            while stopping.len() < expected.len() {
                stopping.push(arrivals.recv().await.unwrap());
            }
            stopping.sort();
            assert_eq!(stopping, expected);
            // A countdown's ticks, on the thread the engine runs on.
            let mut countdown = tokio::time::interval(Duration::from_millis(10));
            for _ in 0..5 {
                countdown.tick().await;
            }
        })
        .await
        .expect("the group stops at the same time, off the async worker");
        assert!(trace.lock().unwrap().stopped.is_empty());
        gate.open();

        let (result, engine, seen) = run.ended().await;
        assert_eq!(result.unwrap(), WorkflowOutcome::Aborted);
        let mut stopped = trace.lock().unwrap().stopped.clone();
        stopped.sort();
        assert_eq!(stopped, expected);
        let warnings: Vec<String> = unstoppable.into_iter().map(failed_stop).collect();
        assert_eq!(failed_stops(&seen), warnings.iter().collect::<Vec<_>>());
        assert!(engine.abort_on_failure_triggered());
    }
    s.finish();
}

/// An auto-advance whose kill fails is shown, and neither the next step, a
/// queued peer nor teardown starts beside the agent that may still run.
#[tokio::test]
async fn a_failed_stop_during_auto_advance_starts_nothing_else() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_failed_stop_during_auto_advance_starts_nothing_else",
    ));
    for parallel in [false, true] {
        let workflow = if parallel {
            group_then_publish(&["build", "peer", "queued"])
        } else {
            definition(false)
        };
        let trace = Trace {
            unstoppable: HashSet::from(["build".to_string()]),
            ..Default::default()
        };
        let mut run = CountdownScenario::start_with(&s, workflow, trace, Some(2)).await;
        let trace = run.trace.clone();
        run.auto_advance("build").await;
        let (result, engine, seen) = run.ended().await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(failed_stops(&seen), [&failed_stop("build")]);
        assert!(engine.abort_on_failure_triggered(), "teardown must not run");
        assert!(!engine.state().completed_steps.contains("build"));
        let trace = trace.lock().unwrap();
        if parallel {
            assert_eq!(trace.launched, ["build", "peer"]);
            assert_eq!(trace.stopped, ["peer"], "the live peer is not left behind");
        } else {
            assert_eq!(trace.launched, ["build"]);
        }
    }
    s.finish();
}

/// The mid-step board: an action that starts something else ends the run when
/// the stop fails; Abort still ends it as aborted.
#[tokio::test]
async fn a_failed_stop_from_the_board_starts_nothing_else() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_failed_stop_from_the_board_starts_nothing_else",
    ));
    for action in [
        NextAction::LaunchNext,
        NextAction::RestartCurrentStep,
        NextAction::Abort,
    ] {
        let trace = Trace {
            unstoppable: HashSet::from(["build".to_string()]),
            ..Default::default()
        };
        let run = CountdownScenario::start_with(&s, definition(false), trace, None).await;
        let trace = run.trace.clone();
        run.answer(action.clone());
        run.ctrl_w("build");
        let (result, mut engine, seen) = run.ended().await;
        if action == NextAction::Abort {
            assert_eq!(result.unwrap(), WorkflowOutcome::Aborted);
        } else {
            assert!(result.is_err(), "{action:?}: {result:?}");
        }
        assert_eq!(failed_stops(&seen), [&failed_stop("build")], "{action:?}");
        assert!(engine.abort_on_failure_triggered());
        // A cancel does not bring teardown back beside that agent.
        engine.cancel_run().await.unwrap();
        assert!(engine.abort_on_failure_triggered(), "{action:?}");
        assert_eq!(trace.lock().unwrap().launched, ["build"], "{action:?}");
    }
    s.finish();
}

/// "Next" on the last live member of a group completes it: the workflow goes
/// on when that agent stopped, and ends with the error when it did not.
#[tokio::test]
async fn completing_a_group_from_the_board_goes_on_only_after_the_stop() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::completing_a_group_from_the_board_goes_on_only_after_the_stop",
    ));
    for stops in [true, false] {
        let trace = Trace {
            unstoppable: (!stops).then(|| "build".to_string()).into_iter().collect(),
            ..Default::default()
        };
        let workflow = group_then_publish(&["lint", "build"]);
        let mut run = CountdownScenario::start_with(&s, workflow, trace, None).await;
        let trace = run.trace.clone();
        trace.lock().unwrap().held[0].send(0).unwrap();
        next_event(&mut run.events, "step-exited:lint").await;
        run.answer(NextAction::LaunchNext);
        run.ctrl_w("build");
        if stops {
            assert_eq!(run.launched().await, "publish");
            run.answer(NextAction::FinishWorkflow);
            trace.lock().unwrap().held[2].send(0).unwrap();
        }
        let (result, engine, seen) = run.ended().await;
        if stops {
            assert_eq!(result.unwrap(), WorkflowOutcome::Completed);
            assert!(failed_stops(&seen).is_empty());
            assert_eq!(trace.lock().unwrap().stopped, ["build"]);
        } else {
            assert!(result.is_err());
            assert_eq!(failed_stops(&seen), [&failed_stop("build")]);
            assert_eq!(trace.lock().unwrap().launched, ["lint", "build"]);
        }
        assert_eq!(engine.state().completed_steps.contains("build"), stops);
    }
    s.finish();
}

/// An `on_failure` agent that cannot be stopped may still be editing the
/// workspace: the failed setup step is not retried, no later one starts, and
/// neither the main phase nor teardown follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_stop_of_an_on_failure_agent_ends_the_phase() {
    use crate::data::workflow_definition::SetupStep;
    use crate::engine::agent_runtime::background::ExecOutput;
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_failed_stop_of_an_on_failure_agent_ends_the_phase",
    ));

    struct FailingShell;
    impl AgentExec for FailingShell {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 3,
            })
        }
    }

    let trace = Arc::new(Mutex::new(Trace {
        unstoppable: HashSet::from(["__on_failure__".to_string()]),
        ..Default::default()
    }));
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let advance = Arc::new(Mutex::new(HashSet::new()));
    let (started, _launches) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(environment(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(definition(false)).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(CountdownFrontend {
                events: events_tx,
                interacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cancel: Arc::new(Mutex::new(HashSet::new())),
                requests: Arc::new(Mutex::new(None)),
                action: Arc::new(Mutex::new(NextAction::Dismiss)),
                advance: advance.clone(),
            }),
            agent_factory: Box::new(Runtime {
                trace: trace.clone(),
                hold: true,
                started,
            }),
        },
    )
    .unwrap();
    engine.set_yolo(true);
    let setup = ["npm ci", "make"].map(|command| SetupStep::RunShell {
        command: command.into(),
        env: None,
    });
    engine.declare_phase_steps(&setup, &[]).unwrap();
    let phase = tokio::spawn(async move {
        let config = crate::data::workflow_definition::RemediationConfig {
            prompt: "fix it".into(),
            agent: Some("claude".into()),
            model: None,
            max_attempts: 2,
        };
        let mut containers = 0;
        let outcome = tokio::task::block_in_place(|| {
            engine.run_phase(PhaseKind::Setup, &setup, &[], &[Some(config), None], |_| {
                containers += 1;
                Ok(Box::new(FailingShell) as Box<dyn AgentExec>)
            })
        })
        .unwrap();
        (engine, outcome, containers)
    });
    next_event(&mut events, "launch:__on_failure__").await;
    subscribed(&trace).await;
    let sender = trace.lock().unwrap().reports["__on_failure__"].clone();
    for state in [ProgramState::Working, ProgramState::Done] {
        sender.send(reported(state, None)).unwrap();
    }
    let label = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("frontend alive");
            if let Some(label) = event.strip_prefix("started:") {
                return label.to_string();
            }
        }
    })
    .await
    .expect("the agent's done countdown started");
    advance.lock().unwrap().insert(label.clone());
    let (engine, outcome, containers) = tokio::time::timeout(Duration::from_secs(10), phase)
        .await
        .unwrap()
        .unwrap();
    for held in trace.lock().unwrap().held.drain(..) {
        let _ = held.send(0);
    }
    assert!(outcome.aborted && outcome.any_failed);
    assert_eq!(containers, 1, "a setup step ran beside the live agent");
    assert_eq!(trace.lock().unwrap().launched, ["__on_failure__"]);
    assert!(engine.abort_on_failure_triggered());
    let seen = events_within(&mut events, Duration::from_millis(20)).await;
    let warning = format!(
        "Warning:stopping '{label}' (awman-__on_failure__) failed; it may still be running: \
         the runtime did not answer"
    );
    assert_eq!(failed_stops(&seen), [&warning]);
    s.finish();
}

/// Who hosts a run and answers its control boards. The three unattended hosts
/// answer as `HeadlessDefaults::workflow_next_action` does for the piped CLI,
/// Squad and the API.
#[derive(Clone, Copy, Debug)]
enum Host {
    Attended,
    Cli,
    Captured,
    Api,
}

struct QuietStepFrontend {
    host: Host,
    events: tokio::sync::mpsc::UnboundedSender<String>,
    requests: SharedRequests,
}

impl UserMessageSink for QuietStepFrontend {
    fn write_message(&mut self, message: UserMessage) {
        if message.text.contains("waiting for it to finish") {
            let _ = self.events.send("warned".into());
        }
    }
    fn replay_queued(&mut self) {}
}

impl WorkflowFrontend for QuietStepFrontend {
    fn supports_interactive_recovery(&self) -> bool {
        matches!(self.host, Host::Attended)
    }
    fn attach_engine(&mut self, handles: EngineHandles) {
        if let Some(requests) = handles.requests {
            *self.requests.lock().unwrap() = Some(requests);
        }
    }
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        let _ = self.events.send("board".into());
        Ok(match self.host {
            Host::Attended => NextAction::Dismiss,
            Host::Api if actions.can_launch_next => NextAction::LaunchNext,
            Host::Api if actions.can_finish_workflow => NextAction::FinishWorkflow,
            Host::Api => NextAction::Abort,
            Host::Captured if actions.can_finish_workflow && !actions.can_launch_next => {
                NextAction::FinishWorkflow
            }
            Host::Captured | Host::Cli => NextAction::LaunchNext,
        })
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn yolo_countdown_started(&mut self, step_name: &str, kind: CountdownKind) {
        let _ = self.events.send(format!("started:{step_name}:{kind:?}"));
    }
    fn yolo_countdown_tick(
        &mut self,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(YoloTickOutcome::AdvanceNow)
    }
    fn report_step_status(&mut self, step: &WorkflowStep, status: WorkflowStepStatus) {
        if status != WorkflowStepStatus::Running {
            let _ = self.events.send(format!("status:{}:{status:?}", step.name));
        }
    }
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

/// A run of `build` then `lint` whose agents are held until the test releases
/// them and never report a status.
struct QuietRun {
    task: tokio::task::JoinHandle<Result<WorkflowOutcome, EngineError>>,
    trace: Arc<Mutex<Trace>>,
    events: tokio::sync::mpsc::UnboundedReceiver<String>,
    launches: tokio::sync::mpsc::UnboundedReceiver<String>,
    requests: SharedRequests,
    cancel: CancellationToken,
}

impl QuietRun {
    async fn start(s: &TestSandbox, host: Host, yolo: bool) -> Self {
        let mut workflow = definition(false);
        workflow.steps.truncate(2);
        let trace = Arc::new(Mutex::new(Trace::default()));
        let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
        let requests: SharedRequests = Arc::new(Mutex::new(None));
        let (started, launches) = tokio::sync::mpsc::unbounded_channel();
        let session = Session::open_at_directory_root(
            s.work(),
            SessionOpenOptions {
                env: Some(environment(s)),
                ..Default::default()
            },
        )
        .unwrap();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(workflow).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(QuietStepFrontend {
                    host,
                    events: events_tx,
                    requests: requests.clone(),
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    hold: true,
                    started,
                }),
            },
        )
        .unwrap();
        engine.set_yolo(yolo);
        let cancel = CancellationToken::new();
        engine.set_cancellation(cancel.clone());
        let task = tokio::spawn(async move { engine.run_to_completion().await });
        Self {
            cancel,
            task,
            trace,
            events,
            launches,
            requests,
        }
    }

    /// Wait until `step` is launched and the engine listens to its agent.
    async fn running(&mut self, step: &str) {
        let name = tokio::time::timeout(Duration::from_secs(5), self.launches.recv())
            .await
            .unwrap_or_else(|_| panic!("`{step}` never launched"));
        assert_eq!(name.as_deref(), Some(step));
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.trace.lock().unwrap().reports[step].receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the engine subscribed to the step's events");
    }

    /// The stuck timeout passes for `step`, as its agent's event and, with
    /// `requested`, as a frontend's request too.
    fn go_quiet(&mut self, step: &str, requested: bool) {
        // Whatever led up to this step (the board between two steps).
        while self.events.try_recv().is_ok() {}
        let sender = self.trace.lock().unwrap().reports[step].clone();
        sender.send(StuckEvent::Stuck).unwrap();
        if requested {
            self.requests
                .lock()
                .unwrap()
                .as_ref()
                .expect("engine attached its request channel")
                .send(EngineRequest::StepStuck {
                    step_name: step.into(),
                })
                .unwrap();
        }
    }

    /// [`Self::go_quiet`], then everything the frontend saw for a while.
    async fn silence(&mut self, step: &str) -> Vec<String> {
        self.go_quiet(step, true);
        events_within(&mut self.events, Duration::from_millis(400)).await
    }

    /// Everything the frontend sees up to and including the `nth` `want`.
    async fn seen_until(&mut self, want: &str, nth: usize) -> Vec<String> {
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.iter().filter(|e| *e == want).count() < nth {
                seen.push(self.events.recv().await.expect("frontend dropped"));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no `{want}` in time, only {seen:?}"));
        seen
    }

    /// The running agent exits by itself with `code`.
    fn exit(&self, code: i32) {
        let held: Vec<_> = self.trace.lock().unwrap().held.drain(..).collect();
        assert_eq!(held.len(), 1, "one agent runs at a time");
        held[0].send(code).unwrap();
    }

    /// Cancel a run that waits for its user.
    async fn cancelled(self) {
        self.cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("the cancelled run ended")
            .unwrap();
        assert_eq!(outcome.unwrap(), WorkflowOutcome::Cancelled);
    }

    /// Release every agent until the run ends.
    async fn ended(mut self) -> Result<WorkflowOutcome, EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !self.task.is_finished() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the run never ended"
            );
            for held in self.trace.lock().unwrap().held.drain(..) {
                let _ = held.send(0);
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.launches.recv()).await;
        }
        self.task.await.unwrap()
    }
}

/// #240: without yolo and with nobody attending, silence alone never stops a
/// step or changes its status, whichever host would answer a board and also
/// on the last step. The step runs until its agent exits, and that exit code
/// decides its result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_unattended_step_runs_to_its_own_exit_without_yolo() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::a_quiet_unattended_step_runs_to_its_own_exit_without_yolo",
    ));
    for host in [Host::Cli, Host::Captured, Host::Api] {
        for code in [0, 7] {
            let mut run = QuietRun::start(&s, host, false).await;
            run.running("build").await;
            let seen = run.silence("build").await;
            // Only the warning, for the event and for the request.
            assert_eq!(seen, ["warned", "warned"], "{host:?}: silence was acted on");
            {
                let t = run.trace.lock().unwrap();
                assert!(t.stopped.is_empty() && t.cancelled.lock().unwrap().is_empty());
                assert_eq!(t.launched, ["build"], "{host:?}: the run went on");
            }

            run.exit(code);
            if code != 0 {
                next_event(&mut run.events, "status:build:Failed { exit_code: 7 }").await;
                assert!(run.trace.lock().unwrap().stopped.is_empty());
                // An unattended failure is retried once; let that pass.
                assert_eq!(run.ended().await.unwrap(), WorkflowOutcome::Completed);
                continue;
            }
            next_event(&mut run.events, "status:build:Succeeded").await;

            // The last step is treated the same.
            run.running("lint").await;
            let seen = run.silence("lint").await;
            assert_eq!(seen, ["warned", "warned"], "{host:?}: silence was acted on");
            assert!(run.trace.lock().unwrap().stopped.is_empty());
            run.exit(0);
            next_event(&mut run.events, "status:lint:Succeeded").await;
            let trace = run.trace.clone();
            assert_eq!(run.ended().await.unwrap(), WorkflowOutcome::Completed);
            assert!(trace.lock().unwrap().stopped.is_empty());
        }
    }
    s.finish();
}

/// #240 leaves the other modes alone: under yolo silence still starts the
/// countdown, attended or not, and an attended run without yolo still opens
/// the control board.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_still_counts_down_under_yolo_and_opens_the_board_when_attended() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::workflow::contracts::silence_still_counts_down_under_yolo_and_opens_the_board_when_attended",
    ));
    for host in [Host::Cli, Host::Api, Host::Attended] {
        let mut run = QuietRun::start(&s, host, true).await;
        run.running("build").await;
        run.go_quiet("build", false);
        // The countdown ran out: yolo stopped the agent and went on.
        let seen = run.seen_until("status:build:Succeeded", 1).await;
        assert_eq!(
            seen,
            ["started:build:StuckStep", "status:build:Succeeded"],
            "{host:?}"
        );
        assert_eq!(run.trace.lock().unwrap().stopped, ["build"]);
        run.cancelled().await;
    }

    let mut run = QuietRun::start(&s, Host::Attended, false).await;
    run.running("build").await;
    run.go_quiet("build", true);
    // One board for the agent's event and one for the frontend's request.
    assert_eq!(run.seen_until("board", 2).await, ["board", "board"]);
    assert!(run.trace.lock().unwrap().stopped.is_empty());
    run.exit(0);
    next_event(&mut run.events, "status:build:Succeeded").await;
    run.cancelled().await;
    s.finish();
}

mod disk_full;
