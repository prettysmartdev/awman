//! Live auth-block recovery through the production workflow scheduler
//! (WI 0077), with owned fake agents and an owned recovery projection: the
//! step stays pending while recovery or a user login is pending, its generic
//! countdowns are suspended, it is never relaunched, and an auth failure is
//! never replayed by any automatic retry. No agent runs on the host.
use super::*;
use crate::data::auth_recovery::{
    AuthRecoveryNextAction, AuthRecoveryOutcome, AuthRecoveryProgress, AuthRecoveryReason,
    AuthRecoverySnapshot, AuthRecoveryState, CredentialAuthorityId, RecoveryEpisodeId,
};
use crate::data::ids::ExecutionId;
use crate::data::program_status::{BlockedKind, EffectiveStatus, ProgramState};
use crate::data::{
    config::env::EnvSnapshot,
    message::{UserMessage, UserMessageSink},
    session::SessionOpenOptions,
};
use crate::engine::agent_runtime::execution::{ExecutionBackend, ExecutionRecovery};
use awman_test_support::{TestCase, TestSandbox};
use std::collections::HashMap;
use std::sync::{mpsc, Mutex};
use tokio::sync::watch;

const WAIT: Duration = Duration::from_secs(10);

struct Held {
    stream_error: Arc<std::sync::atomic::AtomicBool>,
    exit: mpsc::Receiver<i32>,
    cancel: mpsc::Sender<i32>,
}
impl ExecutionBackend for Held {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        let code = self
            .exit
            .recv_timeout(Duration::from_secs(30))
            .expect("scenario releases or cancels each execution");
        if self.stream_error.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(EngineError::ExecutionStreamFailed {
                reason: "fixture lost stream".into(),
                stopped: true,
            });
        }
        Ok(AgentExitInfo {
            exit_code: code,
            signal: None,
            started_at: chrono::Utc::now(),
            ended_at: chrono::Utc::now(),
        })
    }
    fn cancel(&self) -> Result<(), EngineError> {
        let _ = self.cancel.send(KILLED_EXIT_CODE);
        Ok(())
    }
    fn cancel_handle(&self) -> CancelHandle {
        let cancel = self.cancel.clone();
        CancelHandle::new(move || {
            let _ = cancel.send(KILLED_EXIT_CODE);
            Ok(())
        })
    }
}

/// One launched fake agent: its exit, its status feed and the owner's
/// recovery projection for its execution.
#[derive(Clone)]
struct Agent {
    stream_error: Arc<std::sync::atomic::AtomicBool>,
    exit: mpsc::Sender<i32>,
    reports: Arc<tokio::sync::broadcast::Sender<StuckEvent>>,
    recovery: Arc<watch::Sender<Option<AuthRecoverySnapshot>>>,
    episode: RecoveryEpisodeId,
}
impl Agent {
    fn report(&self, state: ProgramState, kind: Option<BlockedKind>) {
        self.reports
            .send(StuckEvent::Reported(Some(EffectiveStatus {
                state,
                kind,
                progress: None,
                msg: None,
                app: None,
                id: None,
            })))
            .unwrap();
    }
    fn auth_block(&self) {
        self.report(ProgramState::Blocked, Some(BlockedKind::Auth));
    }
    fn silence(&self) {
        self.reports.send(StuckEvent::Stuck).unwrap();
    }
    fn exit(&self, code: i32) {
        self.exit.send(code).unwrap();
    }
    /// Publish the owner's projection, as its coordinator would.
    fn project(&self, state: AuthRecoveryState, attempts: u32) {
        let (reason, next_action, outcome) = match state {
            AuthRecoveryState::AwaitingUserAuth => (
                Some(AuthRecoveryReason::LoginNeeded),
                AuthRecoveryNextAction::AuthenticateOnOwnerHost,
                Some(AuthRecoveryOutcome::ManualAuthRequired),
            ),
            AuthRecoveryState::Resumed => (
                None,
                AuthRecoveryNextAction::None,
                Some(AuthRecoveryOutcome::ResumedAfterUserAuth),
            ),
            AuthRecoveryState::AutomaticExhausted => (
                Some(AuthRecoveryReason::AttemptBudgetExhausted),
                AuthRecoveryNextAction::RetryOwnerLocally,
                None,
            ),
            AuthRecoveryState::Unsupported => (
                Some(AuthRecoveryReason::MethodUnqualified),
                AuthRecoveryNextAction::ContinueManually,
                None,
            ),
            AuthRecoveryState::Cancelled | AuthRecoveryState::Failed => (
                Some(AuthRecoveryReason::BindingInvalidated),
                AuthRecoveryNextAction::None,
                None,
            ),
            _ => (None, AuthRecoveryNextAction::Wait, None),
        };
        let progress = AuthRecoveryProgress {
            state,
            attempt_count: attempts,
            reason,
            next_action,
            outcome,
        };
        self.recovery.send_modify(|current| match current {
            Some(snapshot) if snapshot.episode == self.episode => {
                snapshot.advance(progress).unwrap();
            }
            _ => {
                *current =
                    Some(AuthRecoverySnapshot::new(self.episode.clone(), 3, progress).unwrap());
            }
        });
    }
}

#[derive(Default)]
struct Trace {
    launched: Vec<String>,
    agents: HashMap<String, Agent>,
}
struct Runtime {
    trace: Arc<Mutex<Trace>>,
    started: tokio::sync::mpsc::UnboundedSender<String>,
    /// What the agent descriptor's failure signature says about every tail.
    descriptor_auth: bool,
}
impl AgentExecutionFactory for Runtime {
    fn execution_for_step(
        &self,
        step: &WorkflowStep,
        _: &Session,
        _: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        let (exit, rx) = mpsc::channel();
        let (reports, _) = tokio::sync::broadcast::channel(16);
        let reports = Arc::new(reports);
        let (recovery, state) = watch::channel(None);
        let stream_error = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let agent = Agent {
            stream_error: stream_error.clone(),
            exit: exit.clone(),
            reports: reports.clone(),
            recovery: Arc::new(recovery),
            episode: RecoveryEpisodeId {
                episode_id: uuid::Uuid::new_v4(),
                execution_id: ExecutionId::new(),
                stream_generation: 1,
                authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
                workflow_step: None,
            },
        };
        let mut trace = self.trace.lock().unwrap();
        trace.launched.push(step.name.clone());
        trace.agents.insert(step.name.clone(), agent);
        let _ = self.started.send(step.name.clone());
        Ok(AgentExecution::new(
            AgentHandle {
                id: step.name.clone(),
                name: step.name.clone(),
                image_tag: "contract/auth-recovery".into(),
                started_at: chrono::Utc::now(),
            },
            Box::new(Held {
                stream_error,
                exit: rx,
                cancel: exit,
            }),
            reports,
            None,
        )
        .with_recovery(ExecutionRecovery {
            gate: None,
            stop: Arc::new(|_| {}),
            finished: None,
            state,
        }))
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        panic!("auth recovery never injects a prompt or starts a new turn");
    }
    fn classify_auth_failure(&self, _: &AgentName, _: &str) -> bool {
        self.descriptor_auth
    }
}

/// An unattended frontend (squad daemon, API, `--headless`): no boards, and
/// every countdown expires at once, so only suspension keeps a step alive.
struct Unattended {
    attended: bool,
    countdowns: Arc<Mutex<Vec<CountdownKind>>>,
    messages: tokio::sync::mpsc::UnboundedSender<String>,
}
impl UserMessageSink for Unattended {
    fn write_message(&mut self, message: UserMessage) {
        let _ = self.messages.send(message.text);
    }
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for Unattended {
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        actions: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        // Only the ordinary between-steps board of a non-yolo run is
        // expected; a board for a report or a failure is a policy bug.
        assert!(
            !actions.opened_by_report && actions.step_failure.is_none(),
            "an unattended run never opens a problem board"
        );
        Ok(if actions.can_launch_next {
            NextAction::LaunchNext
        } else {
            NextAction::FinishWorkflow
        })
    }
    fn supports_interactive_recovery(&self) -> bool {
        self.attended
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn yolo_countdown_started(&mut self, _: &str, kind: CountdownKind) {
        self.countdowns.lock().unwrap().push(kind);
    }
    fn parallel_step_countdown_started(&mut self, _: &str, kind: CountdownKind) {
        self.countdowns.lock().unwrap().push(kind);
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
    fn report_agent_status(&mut self, step_name: &str, status: Option<&EffectiveStatus>) {
        if let Some(status) = status {
            let _ = self
                .messages
                .send(format!("applied {step_name} {}", status.state.as_str()));
        }
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

struct Scenario {
    trace: Arc<Mutex<Trace>>,
    countdowns: Arc<Mutex<Vec<CountdownKind>>>,
    messages: tokio::sync::mpsc::UnboundedReceiver<String>,
    started: tokio::sync::mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<(WorkflowOutcome, WorkflowState)>,
    sandbox: TestSandbox,
}
impl Scenario {
    /// `build` → `lint` → `publish`, or `build` ‖ `lint` → `publish`.
    fn start(id: &'static str, parallel: bool, descriptor_auth: bool) -> Self {
        Self::start_mode(id, parallel, descriptor_auth, false, false, false)
    }
    fn start_mode(
        id: &'static str,
        parallel: bool,
        descriptor_auth: bool,
        yolo: bool,
        attended: bool,
        remediation: bool,
    ) -> Self {
        let sandbox = TestSandbox::for_test(TestCase::component(id));
        let session = Session::open_at_directory_root(
            sandbox.work(),
            SessionOpenOptions {
                env: Some(EnvSnapshot::from_full_env(
                    sandbox
                        .env()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.to_string_lossy().into_owned(),
                            )
                        })
                        .collect(),
                )),
                ..Default::default()
            },
        )
        .unwrap();
        let workflow = Workflow {
            title: Some("auth-recovery-contract".into()),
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
            })
            .collect(),
        };
        let trace = Arc::new(Mutex::new(Trace::default()));
        let countdowns = Arc::new(Mutex::new(Vec::new()));
        let (messages_tx, messages) = tokio::sync::mpsc::unbounded_channel();
        let (started_tx, started) = tokio::sync::mpsc::unbounded_channel();
        let mut engine = WorkflowEngine::new(
            &session,
            WorkflowSpec::new(workflow).with_work_item_context(None),
            WorkflowEngineDeps {
                frontend: Box::new(Unattended {
                    attended,
                    countdowns: countdowns.clone(),
                    messages: messages_tx,
                }),
                agent_factory: Box::new(Runtime {
                    trace: trace.clone(),
                    started: started_tx,
                    descriptor_auth,
                }),
            },
        )
        .unwrap();
        engine.set_yolo(yolo);
        let task = tokio::spawn(async move {
            if remediation {
                let session = engine.session.clone();
                let result = engine
                    .run_remediation_agent(
                        &session,
                        super::RemediationAgentSpec {
                            label: "auth remediation".into(),
                            prompt: "fixture task".into(),
                            agent: AgentName::new("claude").unwrap(),
                            model: None,
                            extra_overlays: None,
                        },
                    )
                    .await;
                assert!(result.is_err());
                assert!(engine.remediation_auth_failed);
                return (
                    WorkflowOutcome::Failed {
                        last_step: "__on_failure__".into(),
                        exit_code: 1,
                    },
                    engine.state().clone(),
                );
            }
            let outcome = engine.run_to_completion().await.unwrap();
            (outcome, engine.state().clone())
        });
        Self {
            trace,
            countdowns,
            messages,
            started,
            task,
            sandbox,
        }
    }

    async fn launched(&mut self) -> Agent {
        let name = tokio::time::timeout(WAIT, self.started.recv())
            .await
            .expect("a step launches")
            .unwrap();
        let agent = self.agent(&name);
        // The scheduler subscribes to the status feed right after launch.
        let reports = agent.reports.clone();
        awman_test_support::wait::wait_for_async("the scheduler to watch the step", WAIT, || {
            std::future::ready((reports.receiver_count() > 0).then_some(()))
        })
        .await;
        agent
    }

    fn agent(&self, name: &str) -> Agent {
        self.trace.lock().unwrap().agents[name].clone()
    }

    /// Wait until the engine narrates `needle` (proof it consumed an event).
    async fn narrated(&mut self, needle: &str) {
        tokio::time::timeout(WAIT, async {
            loop {
                let text = self.messages.recv().await.unwrap();
                if text.contains(needle) {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("engine never said {needle:?}"));
    }

    /// Give the scheduler several polling periods with nothing to do.
    ///
    /// hygiene-allow(H3): proving that no countdown starts and no step is relaunched while recovery is pending needs real elapsed time across the scheduler's 100 ms polling periods; there is no event to wait for when nothing may happen.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }

    fn countdowns(&self) -> Vec<CountdownKind> {
        self.countdowns.lock().unwrap().clone()
    }

    fn launches(&self) -> Vec<String> {
        self.trace.lock().unwrap().launched.clone()
    }

    async fn finish(self) -> (WorkflowOutcome, WorkflowState, Vec<String>, TestSandbox) {
        let (outcome, state) = tokio::time::timeout(WAIT, self.task)
            .await
            .expect("workflow ends")
            .unwrap();
        let launched = self.trace.lock().unwrap().launched.clone();
        (outcome, state, launched, self.sandbox)
    }
}

const WAITING: &str = "waiting for authentication recovery";
const NO_RETRY: &str = "never retried automatically";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_recovery_suspends_countdowns_and_exhaustion_fails_without_replay() {
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::pending_recovery_suspends_countdowns_and_exhaustion_fails_without_replay",
        false,
        false,
    );
    run.launched().await.exit(0);
    let lint = run.launched().await;
    let countdowns = run.countdowns.clone();

    // Recovery is checking, then waiting for a user login: neither the
    // blocked countdown nor a silence countdown runs, the step stays pending.
    lint.project(AuthRecoveryState::Checking, 1);
    lint.auth_block();
    run.narrated(WAITING).await;
    lint.silence();
    run.settle().await;
    lint.project(AuthRecoveryState::AwaitingUserAuth, 1);
    lint.silence();
    run.settle().await;
    assert!(run.countdowns().is_empty(), "{:?}", run.countdowns());
    assert_eq!(run.launches(), ["build", "lint"]);

    // Exhausted is not pending: the generic blocked policy applies again.
    lint.project(AuthRecoveryState::AutomaticExhausted, 3);
    run.narrated("no longer pending").await;
    run.narrated(NO_RETRY).await;
    let (outcome, state, launched, sandbox) = run.finish().await;
    assert_eq!(
        outcome,
        WorkflowOutcome::Failed {
            last_step: "lint".into(),
            exit_code: KILLED_EXIT_CODE,
        }
    );
    // One process per step: no relaunch, no generic retry of the auth failure,
    // completed work kept, the dependent never ran.
    assert_eq!(launched, ["build", "lint"]);
    assert_eq!(state.status_of("build"), Some(&StepState::Succeeded));
    assert!(matches!(
        state.status_of("lint"),
        Some(StepState::Failed { error_message: Some(reason), .. }) if reason.contains("auth")
    ));
    // Only the generic blocked countdown, once: no failure-retry countdown.
    assert_eq!(*countdowns.lock().unwrap(), [CountdownKind::AgentBlocked]);
    assert_eq!(state.status_of("publish"), Some(&StepState::Cancelled));
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_login_resumes_the_same_process_and_dependents_run() {
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::user_login_resumes_the_same_process_and_dependents_run",
        false,
        false,
    );
    let build = run.launched().await;
    build.auth_block();
    build.project(AuthRecoveryState::Checking, 1);
    run.narrated(WAITING).await;
    // Evidence says a human must log in: outcome manual_auth_required.
    build.project(AuthRecoveryState::AwaitingUserAuth, 1);
    build.silence();
    run.settle().await;
    assert!(run.countdowns().is_empty());
    // The human logs in; the same agent resumes (resumed_after_user_auth)
    // and finishes its task. Recovery itself never completed the step.
    build.report(ProgramState::Working, None);
    run.narrated("applied build working").await;
    build.project(AuthRecoveryState::Resumed, 1);
    run.settle().await;
    assert_eq!(run.launches(), ["build"]);
    build.exit(0);
    run.launched().await.exit(0);
    run.launched().await.exit(0);
    let (outcome, state, launched, sandbox) = run.finish().await;
    assert_eq!(outcome, WorkflowOutcome::Completed);
    assert_eq!(launched, ["build", "lint", "publish"]);
    assert_eq!(state.status_of("build"), Some(&StepState::Succeeded));
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_during_login_keeps_its_outcome_and_is_never_retried() {
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::exit_during_login_keeps_its_outcome_and_is_never_retried",
        false,
        false,
    );
    run.launched().await.exit(0);
    let lint = run.launched().await;
    lint.project(AuthRecoveryState::AwaitingUserAuth, 1);
    lint.auth_block();
    run.narrated(WAITING).await;
    // The agent exits on its own while the login is pending; the owner then
    // cancels the episode. The exit is a classified auth failure.
    lint.report(ProgramState::Error, None);
    run.narrated("applied lint error").await;
    lint.exit(1);
    lint.project(AuthRecoveryState::Cancelled, 1);
    run.narrated(NO_RETRY).await;
    let (outcome, state, launched, sandbox) = run.finish().await;
    assert_eq!(
        outcome,
        WorkflowOutcome::Failed {
            last_step: "lint".into(),
            exit_code: 1,
        }
    );
    assert_eq!(launched, ["build", "lint"]);
    assert_eq!(state.status_of("build"), Some(&StepState::Succeeded));
    assert_eq!(state.status_of("publish"), Some(&StepState::Cancelled));
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_or_unsupported_recovery_never_suspends_policy() {
    for state in [AuthRecoveryState::Cancelled, AuthRecoveryState::Unsupported] {
        let mut run = Scenario::start(
            match state {
                AuthRecoveryState::Cancelled => {
                    "engine::workflow::auth_recovery_contracts::stale_or_unsupported_recovery_never_suspends_policy_cancelled"
                }
                _ => "engine::workflow::auth_recovery_contracts::stale_or_unsupported_recovery_never_suspends_policy_unsupported",
            },
            false,
            false,
        );
        let build = run.launched().await;
        // A retired generation (owner cancelled with BindingInvalidated) or
        // an unsupported route: after the bounded settle window the generic
        // blocked countdown runs and the step fails without replay.
        build.project(state, 0);
        build.auth_block();
        run.narrated(NO_RETRY).await;
        let (outcome, _, launched, sandbox) = run.finish().await;
        assert!(matches!(outcome, WorkflowOutcome::Failed { .. }));
        assert_eq!(launched, ["build"], "{state:?}");
        sandbox.finish();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn descriptor_classified_failure_is_not_replayed_but_other_failures_retry_once() {
    // Auth signature in the final output: classified, never retried.
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::descriptor_classified_failure_is_not_replayed_but_other_failures_retry_once",
        false,
        true,
    );
    run.launched().await.exit(1);
    run.narrated(NO_RETRY).await;
    let (outcome, _, launched, sandbox) = run.finish().await;
    assert!(matches!(outcome, WorkflowOutcome::Failed { .. }));
    assert_eq!(launched, ["build"]);
    sandbox.finish();

    // Any other failure keeps the generic unattended policy: one retry.
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::descriptor_classified_failure_is_not_replayed_but_other_failures_retry_once_baseline",
        false,
        false,
    );
    run.launched().await.exit(1);
    run.launched().await.exit(0);
    run.launched().await.exit(0);
    run.launched().await.exit(0);
    let (outcome, _, launched, sandbox) = run.finish().await;
    assert_eq!(outcome, WorkflowOutcome::Completed);
    assert_eq!(launched, ["build", "build", "lint", "publish"]);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parallel_sibling_progresses_while_one_slot_waits_for_recovery() {
    let mut run = Scenario::start(
        "engine::workflow::auth_recovery_contracts::a_parallel_sibling_progresses_while_one_slot_waits_for_recovery",
        true,
        false,
    );
    let mut first = vec![run.launched().await, run.launched().await];
    let (build, lint) = {
        let names = run.launches();
        let lint_at = names.iter().position(|n| n == "lint").unwrap();
        let lint = first.remove(lint_at);
        (first.pop().unwrap(), lint)
    };
    lint.project(AuthRecoveryState::Checking, 1);
    lint.auth_block();
    run.narrated(WAITING).await;
    lint.silence();
    // The independent sibling finishes while lint waits; the dependent does
    // not start, and lint is neither killed nor relaunched.
    build.exit(0);
    run.settle().await;
    let mut launched = run.launches();
    launched.sort();
    assert_eq!(launched, ["build", "lint"]);
    assert!(run.countdowns().is_empty(), "{:?}", run.countdowns());
    lint.report(ProgramState::Working, None);
    run.narrated("applied lint working").await;
    lint.project(AuthRecoveryState::Resumed, 1);
    lint.exit(0);
    run.launched().await.exit(0);
    let (outcome, state, launched, sandbox) = run.finish().await;
    assert_eq!(outcome, WorkflowOutcome::Completed);
    assert_eq!(launched.len(), 3);
    assert_eq!(launched.last().map(String::as_str), Some("publish"));
    assert_eq!(state.status_of("lint"), Some(&StepState::Succeeded));
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yolo_and_attended_final_review_do_not_kill_or_relaunch_a_pending_auth_task() {
    for (id, yolo, attended) in [
        (
            "engine::workflow::auth_recovery_contracts::yolo_auth_final",
            true,
            false,
        ),
        (
            "engine::workflow::auth_recovery_contracts::attended_auth_final",
            false,
            true,
        ),
    ] {
        let mut run = Scenario::start_mode(id, false, false, yolo, attended, false);
        run.launched().await.exit(0);
        run.launched().await.exit(0);
        let final_step = run.launched().await;
        final_step.project(AuthRecoveryState::AwaitingUserAuth, 1);
        final_step.auth_block();
        run.narrated(WAITING).await;
        final_step.silence();
        run.settle().await;
        assert!(run.countdowns().is_empty());
        final_step.report(ProgramState::Working, None);
        run.narrated("applied publish working").await;
        final_step.project(AuthRecoveryState::Resumed, 1);
        final_step.exit(0);
        let (outcome, _, launched, sandbox) = run.finish().await;
        assert_eq!(outcome, WorkflowOutcome::Completed);
        assert_eq!(launched, ["build", "lint", "publish"]);
        sandbox.finish();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remediation_waits_for_auth_and_a_terminal_error_cannot_launch_a_replacement() {
    let mut run = Scenario::start_mode("engine::workflow::auth_recovery_contracts::remediation_waits_for_auth_and_a_terminal_error_cannot_launch_a_replacement", false, false, true, false, true);
    let agent = run.launched().await;
    agent.project(AuthRecoveryState::AwaitingUserAuth, 1);
    agent.auth_block();
    run.narrated("applied auth remediation blocked").await;
    agent.silence();
    run.settle().await;
    assert!(run.countdowns().is_empty());
    agent.report(ProgramState::Error, None);
    run.narrated("applied auth remediation error").await;
    agent.exit(1);
    let (_, _, launched, sandbox) = run.finish().await;
    assert_eq!(launched, ["__on_failure__"]);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_exit_after_a_login_episode_and_later_error_stays_classified() {
    let sandbox = TestSandbox::for_test(TestCase::component("engine::workflow::auth_recovery_contracts::squad_exit_after_a_login_episode_and_later_error_stays_classified"));
    let session = Session::open_at_directory_root(
        sandbox.work(),
        SessionOpenOptions {
            env: Some(EnvSnapshot::from_full_env(
                sandbox
                    .env()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            )),
            ..Default::default()
        },
    )
    .unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (started, _) = tokio::sync::mpsc::unbounded_channel();
    let factory = Runtime {
        trace: trace.clone(),
        started,
        descriptor_auth: false,
    };
    let step = WorkflowStep {
        settings_profile: None,
        name: "leader".into(),
        depends_on: vec![],
        prompt_template: "fixture".into(),
        agent: None,
        model: None,
        overlays: None,
        abort_on_failure: false,
        read_only_workspace: false,
        repo: None,
    };
    let runtime = WorkflowRuntimeContext {
        step_agent: AgentName::new("claude").unwrap(),
        step_model: None,
        git_root: sandbox.work(),
        session_id: session.id(),
        workflow_invocation_id: uuid::Uuid::new_v4(),
        workflow_step_info: None,
        source: crate::data::execution_event::EventSource::phase(
            crate::data::execution_event::EventSourcePhase::Leader,
        ),
    };
    let execution = factory
        .execution_for_step(&step, &session, &runtime)
        .unwrap();
    let agent = trace.lock().unwrap().agents["leader"].clone();
    let task = tokio::spawn(async move {
        crate::engine::squad::SquadAgentLauncher::drive_unattended_agent(
            execution, "fixture", "leader",
        )
        .await
        .unwrap()
    });
    awman_test_support::wait::wait_for_async("squad status subscription", WAIT, || {
        std::future::ready((agent.reports.receiver_count() > 0).then_some(()))
    })
    .await;
    agent.project(AuthRecoveryState::AwaitingUserAuth, 1);
    agent.auth_block();
    agent.report(ProgramState::Error, None);
    agent.exit(1);
    let outcome = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    assert!(outcome.auth_failure);
    assert_eq!(trace.lock().unwrap().launched, ["leader"]);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_stream_failure_during_login_is_classified_without_a_final_auth_report() {
    let mut run = Scenario::start("engine::workflow::auth_recovery_contracts::parallel_stream_failure_during_login_is_classified_without_a_final_auth_report", true, false);
    let build = run.launched().await;
    let lint = run.launched().await;
    build.project(AuthRecoveryState::AwaitingUserAuth, 1);
    build.auth_block();
    run.narrated(WAITING).await;
    build.report(ProgramState::Error, None);
    run.narrated("applied build error").await;
    build
        .stream_error
        .store(true, std::sync::atomic::Ordering::SeqCst);
    build.exit(1);
    lint.exit(0);
    run.narrated(NO_RETRY).await;
    let (outcome, state, launched, sandbox) = run.finish().await;
    assert_eq!(
        outcome,
        WorkflowOutcome::Failed {
            last_step: "build".into(),
            exit_code: -1
        }
    );
    assert_eq!(launched, ["build", "lint"]);
    assert!(
        matches!(state.status_of("build"), Some(StepState::Failed { error_message: Some(reason), .. }) if reason.contains("fixture lost stream"))
    );
    sandbox.finish();
}
