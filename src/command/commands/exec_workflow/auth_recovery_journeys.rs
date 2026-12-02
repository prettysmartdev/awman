//! End-to-end live auth recovery for a workflow step (WI 0077): the
//! production OSC scanner and shared lifecycle feed the execution owner's real
//! recovery coordinator, whose projection the workflow scheduler reads. The
//! credential checker and same-task ingress are owned in-memory fakes; no
//! agent runs on the host and no credential is touched.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::command::automation::auth_recovery::{
    coordinator::{RecoveryCoordinator, RecoveryOwnerBinding},
    AuthRecoveryCoordinator,
};
use crate::data::auth_recovery::{AuthRecoverySnapshot, AuthRecoveryState, CredentialAuthorityId};
use crate::data::config::env::EnvSnapshot;
use crate::data::config::AuthRefreshSettings;
use crate::data::ids::ExecutionId;
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::program_status::{BlockedKind, EffectiveStatus, ProgramState};
use crate::data::session::{AgentHandle, AgentName, Session, SessionOpenOptions};
use crate::data::workflow_definition::{Workflow, WorkflowStep};
use crate::data::workflow_state::WorkflowState;
use crate::engine::agent_runtime::auth_recovery::{
    AuthRecoveryAdapter, RecoveryContinuationRequest, RecoveryContinuationResult,
    RecoveryDeliveryRequest,
};
use crate::engine::agent_runtime::execution::{
    AgentExecution, AgentExitInfo, CancelHandle, ExecutionBackend, ExecutionRecovery, StuckEvent,
    KILLED_EXIT_CODE,
};
use crate::engine::agent_runtime::program_status::{
    ProgramStatusStream, ProgramStatusTracker, RecoveryObservationQueue,
};
use crate::engine::credential_refresh::rejection::*;
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, CountdownKind, NextAction, ResumeMismatch, WorkflowOutcome,
    WorkflowStepStatus, YoloTickOutcome,
};
use crate::engine::workflow::factory::{AgentExecutionFactory, WorkflowRuntimeContext};
use crate::engine::workflow::frontend::WorkflowFrontend;
use crate::engine::workflow::{WorkflowEngine, WorkflowEngineDeps, WorkflowSpec};
use awman_test_support::{TestCase, TestSandbox};

const WAIT: Duration = Duration::from_secs(10);

struct Held {
    exit: std::sync::mpsc::Receiver<i32>,
    cancel: std::sync::mpsc::Sender<i32>,
}
impl ExecutionBackend for Held {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        let code = self
            .exit
            .recv_timeout(Duration::from_secs(30))
            .expect("scenario releases the execution");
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

/// The selected credential changed on the source and was verified usable.
struct Rotated {
    authority: CredentialAuthorityId,
    calls: Arc<Mutex<Vec<&'static str>>>,
}
#[async_trait::async_trait]
impl AuthRejectionRefresh for Rotated {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        _: &CancellationToken,
    ) -> RejectionCheckResult {
        self.calls.lock().unwrap().push(match request.mode {
            RejectionCheckMode::RereadOnly => "reread",
            RejectionCheckMode::RefreshIfNeeded => "refresh",
        });
        RejectionCheckResult {
            verification: PostReadVerification::Usable(CheckedCredential {
                authority_id: self.authority,
                revision: 2,
            }),
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: HostCheckResult::Checked,
        }
    }
}
/// Same-task ingress: records every continuation written.
struct Ingress {
    calls: Arc<Mutex<Vec<&'static str>>>,
}
#[async_trait::async_trait]
impl AuthRecoveryAdapter for Ingress {
    async fn deliver(
        &self,
        _: RecoveryDeliveryRequest,
        _: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        self.calls.lock().unwrap().push("deliver");
        RecoveryDeliveryResult::Delivered
    }
    async fn continue_task(
        &self,
        _: RecoveryContinuationRequest,
        _: &CancellationToken,
    ) -> RecoveryContinuationResult {
        self.calls.lock().unwrap().push("continue");
        RecoveryContinuationResult::Delivered
    }
}

#[derive(Default)]
struct Launches {
    names: Vec<String>,
    exits: VecDeque<std::sync::mpsc::Sender<i32>>,
}
struct Runtime {
    launches: Arc<Mutex<Launches>>,
    reports: Arc<tokio::sync::broadcast::Sender<StuckEvent>>,
    state: watch::Receiver<Option<AuthRecoverySnapshot>>,
    started: tokio::sync::mpsc::UnboundedSender<()>,
}
impl AgentExecutionFactory for Runtime {
    fn execution_for_step(
        &self,
        step: &WorkflowStep,
        _: &Session,
        _: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        let (exit, rx) = std::sync::mpsc::channel();
        let mut launches = self.launches.lock().unwrap();
        launches.names.push(step.name.clone());
        launches.exits.push_back(exit.clone());
        let _ = self.started.send(());
        Ok(AgentExecution::new(
            AgentHandle {
                id: step.name.clone(),
                name: step.name.clone(),
                image_tag: "journey/auth-recovery".into(),
                started_at: chrono::Utc::now(),
            },
            Box::new(Held {
                exit: rx,
                cancel: exit,
            }),
            self.reports.clone(),
            None,
        )
        .with_recovery(ExecutionRecovery {
            gate: None,
            stop: Arc::new(|_| {}),
            finished: None,
            state: self.state.clone(),
        }))
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        panic!("recovery never injects a prompt or starts a fresh agent");
    }
    fn classify_auth_failure(&self, _: &AgentName, _: &str) -> bool {
        false
    }
}

struct Unattended {
    countdowns: Arc<Mutex<Vec<CountdownKind>>>,
}
impl UserMessageSink for Unattended {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for Unattended {
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        _: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        panic!("a one-step unattended run opens no board");
    }
    fn supports_interactive_recovery(&self) -> bool {
        false
    }
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn yolo_countdown_started(&mut self, _: &str, kind: CountdownKind) {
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
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}

/// hygiene-allow(H3): proving that a duplicate report writes no second continuation needs real elapsed time for the owner loop to run; there is no event to wait for when nothing may happen.
async fn quiet_period() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn report(state: ProgramState, kind: Option<BlockedKind>) -> StuckEvent {
    StuckEvent::Reported(Some(EffectiveStatus {
        state,
        kind,
        progress: None,
        msg: None,
        app: None,
        id: None,
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_split_auth_report_gets_one_same_process_continuation_and_no_second_spawn() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "command::commands::exec_workflow::auth_recovery_journeys::a_split_auth_report_gets_one_same_process_continuation_and_no_second_spawn",
    ));
    // The execution owner: one bound lifecycle feeding its coordinator.
    let execution_id = ExecutionId::new();
    let authority = CredentialAuthorityId(uuid::Uuid::new_v4());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (queue, mut observations) = RecoveryObservationQueue::bounded(execution_id.clone(), 1, 64);
    let mut stream = ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
        .with_recovery_observer(execution_id.clone(), queue);
    let mut coordinator = RecoveryCoordinator::new(
        RecoveryOwnerBinding {
            execution_id,
            stream_generation: 1,
            authority_id: authority,
            workflow_step: None,
        },
        AuthRefreshSettings {
            enabled: true,
            threshold: Duration::from_secs(1200),
            tick: Duration::from_secs(60),
            attempt_budget: 3,
        },
        true,
        Arc::new(Rotated {
            authority,
            calls: calls.clone(),
        }),
        Arc::new(Ingress {
            calls: calls.clone(),
        }),
    );
    let (state_tx, state_rx) = watch::channel(None);
    let stop = CancellationToken::new();
    let owner_stop = stop.clone();
    let owner = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = owner_stop.cancelled() => break,
                observation = observations.recv() => match observation {
                    Some(observation) => coordinator.on_observation(observation),
                    None => break,
                },
                _ = coordinator.advance() => {}
            }
            let snapshot = coordinator.snapshot().cloned();
            state_tx.send_if_modified(|current| {
                let changed = *current != snapshot;
                *current = snapshot.clone();
                changed
            });
        }
    });

    // The workflow: one unattended step whose agent the test drives.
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
        title: Some("auth-recovery-journey".into()),
        agent: Some("claude".into()),
        model: None,
        setup: vec![],
        teardown: vec![],
        teardown_on_failure: false,
        overlays: None,
        steps: vec![WorkflowStep {
            settings_profile: None,
            name: "fix".into(),
            depends_on: vec![],
            prompt_template: "journey task".into(),
            agent: None,
            model: None,
            overlays: None,
            abort_on_failure: false,
            read_only_workspace: false,
            repo: None,
        }],
    };
    let launches = Arc::new(Mutex::new(Launches::default()));
    let countdowns = Arc::new(Mutex::new(Vec::new()));
    let (reports, _) = tokio::sync::broadcast::channel(16);
    let reports = Arc::new(reports);
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let mut engine = WorkflowEngine::new(
        &session,
        WorkflowSpec::new(workflow).with_work_item_context(None),
        WorkflowEngineDeps {
            frontend: Box::new(Unattended {
                countdowns: countdowns.clone(),
            }),
            agent_factory: Box::new(Runtime {
                launches: launches.clone(),
                reports: reports.clone(),
                state: state_rx.clone(),
                started: started_tx,
            }),
        },
    )
    .unwrap();
    let run = tokio::spawn(async move { engine.run_to_completion().await.unwrap() });
    tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    awman_test_support::wait::wait_for_async("the scheduler to watch the step", WAIT, || {
        std::future::ready((reports.receiver_count() > 0).then_some(()))
    })
    .await;

    // The agent's root auth report arrives split across reads; the raw
    // observation reaches the owner, the debounced status reaches the step.
    let block = b"\x1b]7501;state=blocked:kind=auth\x07";
    let (head, tail) = block.split_at(9);
    stream.feed(head, |_| {});
    stream.feed(tail, |_| {});
    reports
        .send(report(ProgramState::Blocked, Some(BlockedKind::Auth)))
        .unwrap();

    let continued = |calls: &Arc<Mutex<Vec<&'static str>>>| {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| **c == "continue")
            .count()
    };
    awman_test_support::wait::wait_for_async("the owner to continue the same task", WAIT, || {
        std::future::ready((continued(&calls) > 0).then_some(()))
    })
    .await;
    // A duplicate report of the same block writes nothing more.
    stream.feed(block, |_| {});
    quiet_period().await;
    assert_eq!(continued(&calls), 1, "{:?}", calls.lock().unwrap());
    assert!(matches!(
        state_rx.borrow().as_ref().map(|s| s.progress.state),
        Some(AuthRecoveryState::ContinuationDelivered)
    ));
    assert!(
        countdowns.lock().unwrap().is_empty(),
        "no generic countdown ran while recovery was pending"
    );

    // The same process resumes its task and finishes it.
    stream.feed(b"\x1b]7501;state=working\x07", |_| {});
    reports.send(report(ProgramState::Working, None)).unwrap();
    launches
        .lock()
        .unwrap()
        .exits
        .front()
        .unwrap()
        .send(0)
        .unwrap();
    let outcome = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    stop.cancel();
    owner.await.unwrap();
    assert_eq!(outcome, WorkflowOutcome::Completed);
    assert_eq!(launches.lock().unwrap().names, ["fix"], "no second spawn");
    assert_eq!(continued(&calls), 1);
    // Methods in order: the bound source is reread before anything else.
    assert_eq!(calls.lock().unwrap().first(), Some(&"reread"));
    sandbox.finish();
}
