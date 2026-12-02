use super::*;
use crate::engine::agent_runtime::execution::{
    AgentExitInfo, CancelHandle, ExecutionBackend, FrontendWaitGuard,
};
use crate::engine::agent_runtime::program_status::{ProgramStatusStream, ProgramStatusTracker};
use awman_test_support::wait::DeadlineBudget;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Default)]
struct View {
    launch: Option<crate::engine::agent_runtime::execution::TerminalLaunch>,
    messages: Vec<String>,
    snapshots: Vec<AuthRecoverySnapshot>,
    input: Option<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
    observations: Vec<crate::data::automation_observation::Observation>,
}
struct Frontend(Arc<Mutex<View>>);
impl UserMessageSink for Frontend {
    fn write_message(&mut self, message: UserMessage) {
        self.0.lock().unwrap().messages.push(message.text);
    }
    fn replay_queued(&mut self) {}
    fn report_auth_recovery(&mut self, snapshot: &AuthRecoverySnapshot) {
        self.0.lock().unwrap().snapshots.push(snapshot.clone());
    }
}
#[async_trait::async_trait]
impl AgentFrontend for Frontend {
    fn terminal_launch(&self) -> Option<crate::engine::agent_runtime::execution::TerminalLaunch> {
        self.0.lock().unwrap().launch.clone()
    }
    fn report_status(&mut self, _: AgentStatus) {}
    fn report_progress(&mut self, _: AgentProgress) {}
    fn recovery_observation(
        &mut self,
        observation: crate::data::automation_observation::Observation,
    ) {
        self.0.lock().unwrap().observations.push(observation);
    }
    fn take_io(&mut self) -> AgentIo {
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        }
    }
}
struct Instance {
    stream: Arc<Mutex<Option<ProgramStatusStream>>>,
    launches: Arc<AtomicUsize>,
    input_slot: Arc<Mutex<View>>,
    exit: Mutex<Option<std::sync::mpsc::Receiver<i32>>>,
    cancel: std::sync::mpsc::Sender<i32>,
}
impl AgentInstance for Instance {
    fn handle_preview(&self) -> crate::engine::agent_runtime::execution::AgentHandlePreview {
        crate::engine::agent_runtime::execution::AgentHandlePreview {
            id: "fake".into(),
            name: "fake".into(),
            image: "fake".into(),
        }
    }
    fn run_with_frontend(
        self: Box<Self>,
        mut frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, crate::engine::error::EngineError> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        let tracker = ProgramStatusTracker::shared();
        let stream = ProgramStatusStream::new(tracker.clone(), Default::default());
        *self.stream.lock().unwrap() = Some(frontend.recovery_observer().unwrap().install(stream));
        let io = frontend.take_io();
        self.input_slot.lock().unwrap().input = Some(io.stdin_rx);
        let (stuck, _) = tokio::sync::broadcast::channel(8);
        Ok(AgentExecution::new(
            crate::data::session::AgentHandle {
                id: "fake".into(),
                name: "fake".into(),
                image_tag: "fake".into(),
                started_at: chrono::Utc::now(),
            },
            Box::new(Backend {
                exit: self.exit.lock().unwrap().take().unwrap(),
                cancel: self.cancel,
                frontend: Some(FrontendWaitGuard::new(frontend)),
            }),
            Arc::new(stuck),
            None,
        )
        .with_program_status(tracker))
    }
}
struct Backend {
    exit: std::sync::mpsc::Receiver<i32>,
    cancel: std::sync::mpsc::Sender<i32>,
    frontend: Option<FrontendWaitGuard>,
}
impl ExecutionBackend for Backend {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, crate::engine::error::EngineError> {
        let exit_code = self
            .exit
            .recv_timeout(DeadlineBudget::new(Duration::from_millis(500)).remaining())
            .expect("test must end its fake execution");
        Ok(AgentExitInfo {
            exit_code,
            signal: None,
            started_at: chrono::Utc::now(),
            ended_at: chrono::Utc::now(),
        })
    }
    fn cancel(&self) -> Result<(), crate::engine::error::EngineError> {
        let _ = self.cancel.send(130);
        Ok(())
    }
    fn cancel_handle(&self) -> CancelHandle {
        let tx = self.cancel.clone();
        CancelHandle::new(move || {
            let _ = tx.send(130);
            Ok(())
        })
    }
    fn frontend_for_wait(&mut self) -> Option<FrontendWaitGuard> {
        self.frontend.take()
    }
}
struct Rig {
    execution: AgentExecution,
    stream: Arc<Mutex<Option<ProgramStatusStream>>>,
    launches: Arc<AtomicUsize>,
    exit: std::sync::mpsc::Sender<i32>,
    view: Arc<Mutex<View>>,
}
fn rig(options: OwnerRecoveryOptions) -> Rig {
    let stream = Arc::new(Mutex::new(None));
    let launches = Arc::new(AtomicUsize::new(0));
    let (exit, rx) = std::sync::mpsc::channel();
    let view = Arc::new(Mutex::new(View::default()));
    let instance = Box::new(Instance {
        stream: stream.clone(),
        launches: launches.clone(),
        input_slot: view.clone(),
        exit: Mutex::new(Some(rx)),
        cancel: exit.clone(),
    });
    let execution = with_owner_recovery(instance, options)
        .run_with_frontend(Box::new(Frontend(view.clone())))
        .unwrap();
    Rig {
        execution,
        stream,
        launches,
        exit,
        view,
    }
}
fn options() -> OwnerRecoveryOptions {
    OwnerRecoveryOptions {
        workflow_step: None,
        execution_id: None,
        facts: RecoveryRouteFacts {
            agent: RecoveryAgent::Codex,
            credential: SelectedCredential::NoneSelected,
            auth_mode: crate::data::config::agents::AgentAuthMode::Keychain,
            refresh_enabled: true,
            program_status_enabled: true,
        },
        refresh: AuthRefreshSettings {
            enabled: true,
            threshold: Duration::from_secs(1200),
            tick: Duration::from_secs(60),
            attempt_budget: 3,
        },
        store_files: None,
        monitor: None,
        agent: crate::data::session::AgentName::new("codex").unwrap(),
        input_available: true,
        qualified_signal: true,
        context: None,
    }
}
fn report(rig: &Rig, body: &str) {
    rig.stream
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .feed(format!("\x1b]7501;{body}\x07").as_bytes(), |_| {});
}
async fn state(rig: &Rig, expected: AuthRecoveryState) -> AuthRecoverySnapshot {
    let mut rx = rig.execution.recovery_state().unwrap();
    let budget = DeadlineBudget::new(Duration::from_millis(500));
    tokio::time::timeout(budget.remaining(), async {
        loop {
            if let Some(snapshot) = rx.borrow_and_update().clone() {
                if snapshot.progress.state == expected {
                    return snapshot;
                }
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("owner must publish")
}

#[tokio::test]
async fn plain_owner_uses_raw_root_evidence_and_reconnect_is_read_only() {
    let id = ExecutionId::new();
    let mut config = options();
    config.execution_id = Some(id.clone());
    let mut rig = rig(config);
    report(&rig, "state=blocked:kind=auth:id=child");
    tokio::task::yield_now().await;
    assert!(rig.execution.recovery_state().unwrap().borrow().is_none());
    report(&rig, "state=clear:id=child");
    report(&rig, "state=blocked:kind=auth");
    let snapshot = state(&rig, AuthRecoveryState::Unsupported).await;
    assert_eq!(snapshot.episode.execution_id, id);
    let a = rig.execution.recovery_state().unwrap();
    let b = rig.execution.recovery_state().unwrap();
    assert_eq!(a.borrow().as_ref(), Some(&snapshot));
    assert_eq!(*a.borrow(), *b.borrow());
    report(&rig, "state=blocked:kind=auth");
    tokio::task::yield_now().await;
    assert_eq!(rig.launches.load(Ordering::SeqCst), 1);
    assert!(rig
        .view
        .lock()
        .unwrap()
        .input
        .as_mut()
        .unwrap()
        .try_recv()
        .is_err());
    rig.exit.send(0).unwrap();
    rig.execution.wait().await.unwrap();
    assert_eq!(
        rig.execution
            .recovery_state()
            .unwrap()
            .borrow()
            .as_ref()
            .unwrap()
            .progress
            .state,
        AuthRecoveryState::Cancelled
    );
}

#[tokio::test]
async fn unsupported_transport_is_explicit_and_never_relaunched() {
    let mut config = options();
    config.qualified_signal = false;
    config.input_available = false;
    let mut rig = rig(config);
    assert!(rig
        .view
        .lock()
        .unwrap()
        .messages
        .iter()
        .any(|m| m.contains("no qualified status signal")));
    report(&rig, "state=blocked:kind=auth");
    tokio::task::yield_now().await;
    assert!(rig.execution.recovery_state().unwrap().borrow().is_none());
    rig.exit.send(0).unwrap();
    rig.execution.wait().await.unwrap();
    assert_eq!(rig.launches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn exit_during_login_publishes_terminal_outcome() {
    use awman_test_support::{TestCase, TestSandbox, Tier};
    let sandbox = TestSandbox::for_test(TestCase { id: "command::automation::auth_recovery::owner::tests::exit_during_login_publishes_terminal_outcome", tier: Tier::Unit });
    let mut config = options();
    config.facts.credential = SelectedCredential::LiveProviderStore;
    config.store_files = ProviderStoreWatch::store_files(RecoveryAgent::Codex, &sandbox.home());
    let mut rig = rig(config);
    report(&rig, "state=blocked:kind=auth");
    let pending = state(&rig, AuthRecoveryState::AwaitingUserAuth).await;
    assert_eq!(
        pending.progress.next_action,
        AuthRecoveryNextAction::AuthenticateOnOwnerHost
    );
    rig.exit.send(1).unwrap();
    rig.execution.wait().await.unwrap();
    let final_state = rig
        .execution
        .recovery_state()
        .unwrap()
        .borrow()
        .clone()
        .unwrap();
    assert_eq!(final_state.episode, pending.episode);
    assert!(final_state.revision > pending.revision);
    assert_eq!(
        final_state.progress.reason,
        Some(AuthRecoveryReason::ExecutionExited)
    );
    assert_eq!(final_state.progress.state, AuthRecoveryState::Cancelled);
    assert_eq!(rig.launches.load(Ordering::SeqCst), 1);
    drop(rig);
    sandbox.finish();
}

#[test]
fn provider_watch_uses_the_actual_bound_mount_and_refuses_ambiguous_sources() {
    use crate::engine::agent_runtime::ResolvedAgentOptions;
    use crate::engine::container::options::{
        AgentSettings, OverlayPermission, OverlaySpec, ResolvedContainerOptions,
    };
    let mount = OverlaySpec {
        host_path: "/private/pinned-source".into(),
        container_path: "/guest/.codex".into(),
        permission: OverlayPermission::ReadWrite,
    };
    let mut options = ResolvedContainerOptions {
        agent_settings: Some(AgentSettings {
            container_home: "/guest".into(),
            overlays: vec![mount.clone()],
        }),
        ..Default::default()
    };
    let relative = std::path::Path::new(".codex/auth.json");
    assert_eq!(
        ResolvedAgentOptions::Container(Box::new(options.clone())).bound_home_file(relative),
        Some("/private/pinned-source/auth.json".into())
    );
    assert!(ResolvedAgentOptions::Container(Box::new(options.clone()))
        .bound_home_file(std::path::Path::new("../auth.json"))
        .is_none());
    options.overlays.push(mount);
    assert!(ResolvedAgentOptions::Container(Box::new(options.clone()))
        .bound_home_file(relative)
        .is_none());
    options.overlays.clear();
    options.agent_settings.as_mut().unwrap().overlays[0].permission = OverlayPermission::ReadOnly;
    assert!(ResolvedAgentOptions::Container(Box::new(options))
        .bound_home_file(relative)
        .is_none());
}

#[tokio::test]
async fn owner_constraint_cancellation_keeps_the_lease_outcome() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut config = options();
    config.context = Some(RecoveryOwnerContext {
        cancelled: cancel.clone(),
        reason: Arc::new(|| AuthRecoveryReason::LeaseExpired),
        awaiting_input: None,
    });
    let mut rig = rig(config);
    report(&rig, "state=blocked:kind=auth");
    state(&rig, AuthRecoveryState::Unsupported).await;
    cancel.cancel();
    let terminal = state(&rig, AuthRecoveryState::Cancelled).await;
    assert_eq!(
        terminal.progress.reason,
        Some(AuthRecoveryReason::LeaseExpired)
    );
    rig.exit.send(1).unwrap();
    rig.execution.wait().await.unwrap();
    assert_eq!(
        rig.execution.recovery_state().unwrap().borrow().as_ref(),
        Some(&terminal)
    );
}

#[tokio::test]
async fn clear_rebinds_only_the_owned_generation_and_preserves_the_budget() {
    let mut rig = rig(options());
    report(&rig, "state=blocked:kind=auth");
    let first = state(&rig, AuthRecoveryState::Unsupported).await;
    report(&rig, "state=clear");
    state(&rig, AuthRecoveryState::Cancelled).await;
    report(&rig, "state=blocked:kind=auth");
    let second = state(&rig, AuthRecoveryState::Unsupported).await;
    assert_eq!(
        second.episode.stream_generation,
        first.episode.stream_generation + 1
    );
    assert_ne!(second.episode.episode_id, first.episode.episode_id);
    assert_eq!(second.progress.attempt_count, first.progress.attempt_count);
    assert!(rig
        .view
        .lock()
        .unwrap()
        .observations
        .iter()
        .any(|o| o.binding.generation == 2));
    rig.exit.send(1).unwrap();
    rig.execution.wait().await.unwrap();
}

#[tokio::test]
async fn raw_overflow_retires_admission_and_never_checks_partial_evidence() {
    let mut rig = rig(options());
    // The current-thread runtime cannot run the owner until this bounded
    // burst finishes. No sleeps or scheduler timing assumptions.
    for _ in 0..300 {
        report(&rig, "state=blocked:kind=auth");
    }
    let mut stopped = rig.execution.recovery_state().unwrap();
    let budget = DeadlineBudget::new(Duration::from_millis(500));
    assert!(tokio::time::timeout(budget.remaining(), stopped.changed())
        .await
        .expect("owner must retire the lost source")
        .is_err());
    assert!(stopped.borrow().is_none());
    assert!(rig
        .view
        .lock()
        .unwrap()
        .observations
        .iter()
        .any(|o| matches!(o.kind, ObservationKind::SourceLost { .. })));
    assert!(rig
        .view
        .lock()
        .unwrap()
        .messages
        .iter()
        .any(|m| m.contains("raw status evidence was lost")));
    rig.exit.send(1).unwrap();
    rig.execution.wait().await.unwrap();
}

#[tokio::test]
async fn root_work_retires_the_login_wait_without_claiming_native_resumption() {
    use awman_test_support::{TestCase, TestSandbox, Tier};
    let sandbox = TestSandbox::for_test(TestCase { id: "command::automation::auth_recovery::owner::tests::root_work_retires_the_login_wait_without_claiming_native_resumption", tier: Tier::Unit });
    let mut config = options();
    config.facts.credential = SelectedCredential::LiveProviderStore;
    config.store_files = ProviderStoreWatch::store_files(RecoveryAgent::Codex, &sandbox.home());
    let mut rig = rig(config);
    let hub = Arc::new(crate::engine::terminal_hub::TerminalHub::new(
        Default::default(),
    ));
    let owner = crate::data::terminal::TerminalOwnerInfo {
        owner: crate::data::terminal::TerminalOwner::Tab(crate::data::ids::TabId::new()),
        feature: crate::data::daemon_state::FeatureName::Worker,
        source: None,
        attempt: 1,
        allow_remote_input: false,
    };
    let (stdin, _) = crate::engine::terminal_hub::input_channel();
    let terminal = hub.register(
        crate::engine::terminal_hub::TerminalRegistration {
            automation: None,
            owner: owner.clone(),
            agent: "fixture".into(),
            model: None,
            cols: 80,
            rows: 24,
        },
        crate::engine::terminal_hub::TerminalInput {
            stdin,
            resize: None,
        },
    );
    rig.view.lock().unwrap().launch =
        Some(crate::engine::agent_runtime::execution::TerminalLaunch {
            hub: hub.clone(),
            owner,
            agent: "fixture".into(),
            model: None,
            handle: Arc::new(Mutex::new(Some(terminal.clone()))),
            drain: Arc::new(crate::engine::agent_runtime::OutputTail::new(100)),
            automation: None,
        });
    assert!(
        rig.view.lock().unwrap().messages.is_empty(),
        "healthy launches have no recovery warning"
    );
    report(&rig, "state=blocked:kind=auth");
    let waiting = state(&rig, AuthRecoveryState::AwaitingUserAuth).await;
    assert_eq!(
        hub.get(terminal.id()).unwrap().auth_recovery.as_ref(),
        Some(&waiting)
    );
    report(&rig, "state=working");
    let retired = state(&rig, AuthRecoveryState::Failed).await;
    assert_eq!(
        retired.progress.reason,
        Some(AuthRecoveryReason::MethodUnqualified)
    );
    assert_eq!(retired.progress.outcome, None);
    assert!(
        !rig.execution
            .recovery_gate()
            .unwrap()
            .borrow()
            .suspends_blocked_policy
    );
    rig.stream.lock().unwrap().as_mut().unwrap().finish();
    let ended = state(&rig, AuthRecoveryState::Cancelled).await;
    assert_eq!(ended.progress.reason, Some(AuthRecoveryReason::StreamEnded));
    rig.exit.send(0).unwrap();
    rig.execution.wait().await.unwrap();
    assert_eq!(rig.launches.load(Ordering::SeqCst), 1);
    drop(rig);
    sandbox.finish();
}

#[test]
fn resolved_provider_env_is_scoped_and_never_substitutes_a_subscription() {
    use crate::data::session::{Session, SessionOpenOptions};
    use crate::engine::{
        agent::AgentRunOptions,
        agent_runtime::ResolvedAgentOptions,
        container::options::{EnvLiteral, ResolvedContainerOptions},
    };
    use awman_test_support::{TestCase, TestSandbox, Tier};
    let sandbox = TestSandbox::for_test(TestCase { id: "command::automation::auth_recovery::owner::tests::resolved_provider_env_is_scoped_and_never_substitutes_a_subscription", tier: Tier::Unit });
    let env = crate::data::config::env::EnvSnapshot::from_full_env(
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
    );
    let session = Session::open_at_directory_root(
        sandbox.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engines = crate::command::dispatch::Engines::for_env(env).unwrap();
    for (agent, name, expected) in [
        ("claude", "ANTHROPIC_API_KEY", SelectedCredential::CallerEnv),
        (
            "claude",
            "ANTHROPIC_AUTH_TOKEN",
            SelectedCredential::CallerEnv,
        ),
        (
            "claude",
            "ANTHROPIC_BASE_URL",
            SelectedCredential::CallerEnv,
        ),
        (
            "claude",
            "CLAUDE_CODE_USE_BEDROCK",
            SelectedCredential::CallerEnv,
        ),
        (
            "claude",
            "CLAUDE_CODE_USE_VERTEX",
            SelectedCredential::CallerEnv,
        ),
        ("claude", "GH_TOKEN", SelectedCredential::NoneSelected),
        ("codex", "OPENAI_API_KEY", SelectedCredential::CallerEnv),
        ("codex", "OPENROUTER_API_KEY", SelectedCredential::CallerEnv),
        (
            "opencode",
            "OPENROUTER_API_KEY",
            SelectedCredential::CallerEnv,
        ),
        ("cline", "OPENROUTER_API_KEY", SelectedCredential::CallerEnv),
    ] {
        let definition = crate::engine::agent::first_party::first_party(agent).unwrap();
        let resolved = ResolvedAgentOptions::Container(Box::new(ResolvedContainerOptions {
            env_literal: vec![EnvLiteral {
                key: name.into(),
                value: "fixture-only".into(),
            }],
            ..Default::default()
        }));
        let options = OwnerRecoveryOptions::resolve(
            &session,
            &definition,
            &AgentRunOptions::default(),
            &Default::default(),
            &resolved,
            &engines,
        );
        assert_eq!(options.facts.credential, expected, "{agent} {name}");
        assert_ne!(
            classify_recovery_route(&options.facts).method,
            RecoveryMethod::MonitorLeases
        );
    }
    sandbox.finish();
}

#[test]
fn acp_limitations_are_rendered_before_the_protocol_transport_for_custom_agents_too() {
    let run = crate::engine::agent::AgentRunOptions {
        launch_mode: crate::data::config::agents::LaunchMode::Acp,
        ..Default::default()
    };
    for name in ["opencode", "private-custom"] {
        let agent = crate::data::session::AgentName::new(name).unwrap();
        let messages =
            crate::command::commands::launch_policy::LaunchPolicy::launch_notices(&agent, &run);
        assert!(messages.iter().any(|m| m
            .text
            .contains("ACP has no qualified authentication status signal")));
    }
}

#[test]
fn declared_claude_authority_selectors_suppress_subscription_credentials() {
    use crate::engine::container::options::{dedup_credentials_by_declared_env, EnvVar};
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "GH_TOKEN",
    ] {
        let mut credentials = vec![(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "fixture-subscription".into(),
        )];
        dedup_credentials_by_declared_env(&mut credentials, &[EnvVar(name.into())], &[], &|_| {
            Some("fixture-selection".into())
        });
        assert_eq!(credentials.is_empty(), name != "GH_TOKEN", "{name}");
        let mut unset = vec![(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "fixture-subscription".into(),
        )];
        dedup_credentials_by_declared_env(&mut unset, &[EnvVar(name.into())], &[], &|_| None);
        assert_eq!(
            unset.len(),
            1,
            "an un-emitted passthrough never covers authority"
        );
    }
}
