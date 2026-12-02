//! Bind recovery once at the execution owner. Frontends and reconnecting
//! subscriptions only receive projections; they cannot construct this owner.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::coordinator::{RecoveryCoordinator, RecoveryOwnerBinding};
use super::AuthRecoveryCoordinator;
use crate::command::automation::controller::*;
use crate::data::auth_recovery::*;
use crate::data::automation_observation::{
    next_receive_sequence, Observation, ObservationBinding, ObservationKind, ObservationSource,
};
use crate::data::config::AuthRefreshSettings;
use crate::data::ids::ExecutionId;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::engine::agent_runtime::auth_recovery::RecoveryObservationSink;
use crate::engine::agent_runtime::execution::{ExecutionRecovery, RecoveryObserver};
use crate::engine::agent_runtime::frontend::*;
use crate::engine::agent_runtime::program_status::RecoveryObservationQueue;
use crate::engine::agent_runtime::{AgentExecution, AgentInstance};
use crate::engine::credential_refresh::rejection::*;
use crate::engine::credential_refresh::CredentialRefreshMonitor;

/// Local execution constraints, never accepted from an observer's wire data.
#[derive(Clone)]
pub struct RecoveryOwnerContext {
    pub cancelled: tokio_util::sync::CancellationToken,
    pub reason: Arc<dyn Fn() -> AuthRecoveryReason + Send + Sync>,
    pub awaiting_input: Option<crate::engine::worker::heartbeat::AwaitingInputSignal>,
}

/// Facts resolved by the launch owner, before credentials/options are moved.
/// This contains no credential bytes, paths supplied by a peer, or task content.
pub struct OwnerRecoveryOptions {
    pub execution_id: Option<ExecutionId>,
    pub workflow_step: Option<RecoveryWorkflowStep>,
    pub facts: RecoveryRouteFacts,
    pub refresh: AuthRefreshSettings,
    pub store_files: Option<Vec<std::path::PathBuf>>,
    pub monitor: Option<Arc<CredentialRefreshMonitor>>,
    pub agent: crate::data::session::AgentName,
    pub input_available: bool,
    pub qualified_signal: bool,
    pub context: Option<RecoveryOwnerContext>,
}

impl OwnerRecoveryOptions {
    pub fn resolve(
        session: &crate::data::session::Session,
        definition: &crate::engine::agent::AgentDefinition,
        run: &crate::engine::agent::AgentRunOptions,
        credentials: &crate::engine::auth::AgentCredentials,
        resolved: &crate::engine::agent_runtime::ResolvedAgentOptions,
        engines: &crate::command::dispatch::Engines,
    ) -> Self {
        let agent = RecoveryAgent::from_definition(
            &definition.name,
            matches!(
                definition.origin,
                crate::engine::agent::AgentOrigin::FirstParty
            ),
        );
        let credential = selected_credential(
            session,
            definition,
            run,
            credentials,
            resolved,
            agent,
            engines.runtime.capabilities().arbitrary_host_mounts,
        );
        Self {
            workflow_step: None,
            execution_id: run
                .profile_state
                .as_ref()
                .map(|profile| profile.execution_id.clone()),
            facts: RecoveryRouteFacts {
                agent,
                credential,
                auth_mode: session.effective_config().auth_mode(),
                refresh_enabled: session.effective_config().auth_refresh().enabled,
                program_status_enabled: session.effective_config().program_status_enabled(),
            },
            refresh: session.effective_config().auth_refresh(),
            context: engines.auth_recovery_context(),
            store_files: match agent {
                RecoveryAgent::Codex => {
                    resolved.bound_home_file(std::path::Path::new(".codex/auth.json"))
                }
                RecoveryAgent::OpenCode => resolved
                    .bound_home_file(std::path::Path::new(".local/share/opencode/auth.json")),
                RecoveryAgent::Cline => {
                    resolved.bound_home_file(std::path::Path::new(".cline/data/secrets.json"))
                }
                _ => None,
            }
            .map(|file| vec![file]),
            monitor: engines.credential_monitor.clone(),
            agent: crate::data::session::AgentName::new(definition.name.clone())
                .expect("validated agent definition"),
            input_available: !run.non_interactive,
            qualified_signal: run.launch_mode != crate::data::config::agents::LaunchMode::Acp,
        }
    }
}

pub fn with_owner_recovery(
    instance: Box<dyn AgentInstance>,
    options: OwnerRecoveryOptions,
) -> Box<dyn AgentInstance> {
    Box::new(RecoveryInstance { instance, options })
}
struct RecoveryInstance {
    instance: Box<dyn AgentInstance>,
    options: OwnerRecoveryOptions,
}
impl AgentInstance for RecoveryInstance {
    fn handle_preview(&self) -> crate::engine::agent_runtime::execution::AgentHandlePreview {
        self.instance.handle_preview()
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.instance.output_redaction()
    }
    fn run_with_frontend(
        self: Box<Self>,
        frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, crate::engine::error::EngineError> {
        let admission = frontend.recovery_execution_id();
        let writers = if admission.is_some() {
            WriterBoundary::AllWritersGated
        } else {
            WriterBoundary::UngatedWriter
        };
        let id = admission
            .or_else(|| self.options.execution_id.clone())
            .unwrap_or_default();
        let (mut queue, mut recovery_inbox) = RecoveryObservationQueue::bounded(id.clone(), 1, 256);
        let (raw_tx, mut observations) = tokio::sync::mpsc::channel(256);
        let loss = tokio_util::sync::CancellationToken::new();
        let observed_generation = Arc::new(AtomicU64::new(1));
        let frontend = Arc::new(Mutex::new(frontend));
        let raw_sink = Arc::new(RawOwnerSink {
            generation: observed_generation.clone(),
            execution_id: id.clone(),
            frontend: frontend.clone(),
            tx: raw_tx,
            loss: loss.clone(),
        });
        let terminal = Arc::new(Mutex::new(None));
        let (state_tx, state_rx) = tokio::sync::watch::channel(None);
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(
            crate::engine::workflow::auth_recovery::AuthRecoveryGate::default(),
        );
        let stop = Arc::new(Mutex::new(None));
        let cancelled = self
            .options
            .context
            .as_ref()
            .map(|context| context.cancelled.child_token())
            .unwrap_or_default();
        let stop_reason = stop.clone();
        let cancellation = cancelled.clone();
        let stop_hook = Arc::new(move |reason| {
            let mut stored = stop_reason.lock().unwrap_or_else(|p| p.into_inner());
            if stored.is_none() {
                *stored = Some(reason);
            }
            cancellation.cancel();
        });
        let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
        let bridge = RecoveryFrontend {
            frontend: frontend.clone(),
            observer: RecoveryObserver {
                execution_id: id.clone(),
                sink: raw_sink,
                terminal: terminal.clone(),
                stop: stop_hook.clone(),
                finished: finished_rx,
            },
        };
        let execution = self.instance.run_with_frontend(Box::new(bridge))?;
        let tracker = execution.program_status_tracker();
        let options = self.options;
        let disposition = classify_recovery_route(&options.facts);
        let mut authority = CredentialAuthorityId(uuid::Uuid::new_v4());
        let mut watch = None;
        let mut monitor_authority = None;
        let (route, checker): (
            Arc<dyn RecoveryCredentialRoute>,
            Arc<dyn AuthRejectionRefresh>,
        ) = match disposition.method {
            RecoveryMethod::MonitorLeases => {
                let bound = options.monitor.as_ref().and_then(|monitor| {
                    let authority =
                        monitor.recovery_authority(&options.agent, &execution.handle().name)?;
                    monitor
                        .enroll_rejection_checks(
                            authority,
                            disposition.rejection_eligibility(options.refresh.enabled)?,
                        )
                        .ok()?;
                    Some((authority, monitor.clone()))
                });
                if let Some((bound, monitor)) = bound {
                    authority = bound;
                    monitor_authority = Some((monitor.clone(), bound));
                    (MonitorLeaseRoute::new(monitor.clone()), Arc::new(monitor))
                } else {
                    unavailable(AuthRecoveryReason::MethodUnqualified)
                }
            }
            RecoveryMethod::ProviderStoreWatch => {
                let files = options.store_files;
                if let Some(watcher) =
                    files.map(|files| DeferredProviderStoreWatch::start(authority, files))
                {
                    watch = Some(watcher.clone());
                    (watcher.clone(), watcher)
                } else {
                    unavailable(AuthRecoveryReason::SourceUnreadable)
                }
            }
            RecoveryMethod::None => unavailable(
                disposition
                    .unsupported
                    .unwrap_or(AuthRecoveryReason::Unsupported),
            ),
        };
        let controller = global();
        let enrollment = controller.enroll_auth_recovery(AuthRecoveryEnrollmentRequest {
            execution_id: id.clone(),
            authority_id: authority,
            route,
            continuation: ContinuationQualification::Unproven,
            // Plain owners have no admission cell. Even an existing cell must
            // never be used for continuation without native qualification.
            writers,
        });
        let enrollment = match enrollment {
            Ok(enrollment) => enrollment,
            Err(_) => {
                if let Some(watch) = watch {
                    watch.withdraw();
                }
                frontend
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text:
                            "Auth recovery: unsupported; the execution could not enroll its owner"
                                .into(),
                    });
                return Ok(execution);
            }
        };
        let mut coordinator = RecoveryCoordinator::new(
            RecoveryOwnerBinding {
                execution_id: id.clone(),
                stream_generation: 1,
                authority_id: authority,
                workflow_step: options.workflow_step,
            },
            options.refresh,
            options.facts.program_status_enabled && options.qualified_signal,
            enrollment.recording_checker(checker),
            enrollment.adapter(),
        )
        .with_execution_cancellation(cancelled.clone());
        coordinator.set_login_action(disposition.login_action);
        let limitation = if !options.facts.refresh_enabled {
            Some(AuthRecoveryReason::RefreshDisabled)
        } else if !options.qualified_signal {
            Some(AuthRecoveryReason::NoStatusSignal)
        } else if !options.facts.program_status_enabled {
            Some(AuthRecoveryReason::ProgramStatusDisabled)
        } else if !options.input_available {
            Some(AuthRecoveryReason::InputUnavailable)
        } else {
            None
        };
        // No episode is invented from silence. The launch explicitly describes
        // the missing signal/closed-input boundary before any auth report.
        if let Some(reason) = limitation {
            frontend.lock().unwrap_or_else(|p| p.into_inner()).write_message(UserMessage {
                level: MessageLevel::Info,
                text: match reason {
                    AuthRecoveryReason::InputUnavailable => "Auth recovery: unsupported continuation; this one-shot run cannot accept another turn".into(),
                    AuthRecoveryReason::RefreshDisabled => "Auth recovery: unsupported; automatic auth refresh is disabled".into(),
                    AuthRecoveryReason::ProgramStatusDisabled => "Auth recovery: unsupported; program status is disabled".into(),
                    _ => "Auth recovery: no qualified status signal yet; recovery requires a current root auth report".into(),
                },
            });
        }
        let task = tokio::spawn(async move {
            let context = options.context;
            let mut stream_generation = 1;
            let mut invalidated = false;
            let mut waiting = None;
            loop {
                tokio::select! {
                    biased;
                    _ = async { if let Some(context) = &context { context.cancelled.cancelled().await; } else { std::future::pending::<()>().await; } } => {
                        for _ in 0..256 { if let Ok(observation) = observations.try_recv() { coordinator.on_observation(observation); } else { break; } }
                        coordinator.cancel(context.as_ref().map(|context| (context.reason)()).unwrap_or(AuthRecoveryReason::BindingInvalidated));
                        publish(&frontend, &terminal, &state_tx, coordinator.snapshot());
                        break;
                    }
                    _ = cancelled.cancelled() => {
                        let reason = context.as_ref().filter(|c| c.cancelled.is_cancelled()).map(|c| (c.reason)())
                            .unwrap_or_else(|| stop.lock().unwrap_or_else(|p| p.into_inner()).unwrap_or(AuthRecoveryReason::BindingInvalidated));
                        for _ in 0..256 { if let Ok(observation) = observations.try_recv() { coordinator.on_observation(observation); } else { break; } }
                        coordinator.cancel(reason);
                        publish(&frontend, &terminal, &state_tx, coordinator.snapshot());
                        break;
                    }
                    _ = loss.cancelled() => {
                        if coordinator.snapshot().is_none() { frontend.lock().unwrap_or_else(|p| p.into_inner()).write_message(UserMessage { level: MessageLevel::Warning, text: "Auth recovery: unsupported; raw status evidence was lost".into() }); }
                        frontend.lock().unwrap_or_else(|p| p.into_inner()).recovery_observation(Observation {
                            binding: ObservationBinding { execution_id: id.clone(), source: ObservationSource::Osc7501,
                                generation: observed_generation.load(Ordering::SeqCst), sequence: next_receive_sequence() },
                            kind: ObservationKind::SourceLost { reason: "owner raw observation inbox lost evidence".into() },
                        });
                        coordinator.cancel(AuthRecoveryReason::BindingInvalidated);
                        publish(&frontend, &terminal, &state_tx, coordinator.snapshot());
                        break;
                    }
                    observation = observations.recv() => {
                        let Some(observation) = observation else {
                            coordinator.cancel(AuthRecoveryReason::BindingInvalidated);
                            publish(&frontend, &terminal, &state_tx, coordinator.snapshot());
                            break;
                        };
                        // Admission keeps receiving every generation of this one
                        // lifecycle. Recovery rebinds only after invalidation AND
                        // independent validation against the live owned tracker.
                        if observation.binding.generation > stream_generation && invalidated {
                            let verified = tracker.as_ref().is_some_and(|tracker| {
                                let tracker = tracker.lock().unwrap_or_else(|p| p.into_inner());
                                !tracker.is_ended() && tracker.recovery_generation() == Some(observation.binding.generation)
                            });
                            if verified && coordinator.rebind(RecoveryOwnerBinding {
                                execution_id: id.clone(), stream_generation: observation.binding.generation,
                                authority_id: authority, workflow_step: options.workflow_step,
                            }) {
                                stream_generation = observation.binding.generation;
                                (queue, recovery_inbox) = RecoveryObservationQueue::bounded(id.clone(), stream_generation, 256);
                                invalidated = false;
                            }
                        }
                        if observation.binding.generation == stream_generation {
                            invalidated |= matches!(observation.kind, ObservationKind::OscInvalidated { .. });
                            queue.observe(observation);
                            if let Some(observation) = recovery_inbox.recv().await { coordinator.on_observation(observation); }
                        }
                    }
                    _ = coordinator.advance(), if options.qualified_signal && !cancelled.is_cancelled() && !loss.is_cancelled() && !context.as_ref().is_some_and(|c| c.cancelled.is_cancelled()) => {}
                }
                let awaits_auth = coordinator.suspends_blocked_policy()
                    || coordinator.snapshot().is_some_and(|s| {
                        matches!(
                            s.progress.state,
                            AuthRecoveryState::AwaitingUserAuth
                                | AuthRecoveryState::AutomaticExhausted
                        )
                    });
                if awaits_auth && waiting.is_none() {
                    waiting = context
                        .as_ref()
                        .and_then(|c| c.awaiting_input.as_ref())
                        .map(|signal| signal.hold());
                } else if !awaits_auth {
                    waiting = None;
                }
                gate_tx.send_replace(crate::engine::workflow::auth_recovery::AuthRecoveryGate {
                    snapshot: coordinator.snapshot().cloned(),
                    suspends_blocked_policy: coordinator.suspends_blocked_policy(),
                });
                publish(&frontend, &terminal, &state_tx, coordinator.snapshot());
            }
            // Withdrawal cancels use of private handles. Source enrollment is
            // shared by sibling executions and retired only after its last lease.
            drop(enrollment);
            if let Some(watch) = watch {
                watch.withdraw();
            }
            if let Some((monitor, authority)) = monitor_authority {
                if monitor
                    .status()
                    .iter()
                    .any(|s| s.authority_id == authority.0 && s.live_leases == 0)
                {
                    monitor.withdraw_rejection_checks(authority);
                }
            }
            finished_tx.send_replace(true);
        });
        Ok(execution.with_recovery(ExecutionRecovery {
            gate: Some(gate_rx),
            stop: stop_hook,
            finished: Some(task),
            state: state_rx,
        }))
    }
}

fn publish(
    frontend: &Arc<Mutex<Box<dyn AgentFrontend>>>,
    terminal: &Arc<Mutex<Option<crate::engine::agent_runtime::execution::TerminalLaunch>>>,
    state: &tokio::sync::watch::Sender<Option<AuthRecoverySnapshot>>,
    snapshot: Option<&AuthRecoverySnapshot>,
) {
    let Some(snapshot) = snapshot else {
        return;
    };
    if state.borrow().as_ref() == Some(snapshot) {
        return;
    }
    state.send_replace(Some(snapshot.clone()));
    let mut frontend = frontend.lock().unwrap_or_else(|p| p.into_inner());
    frontend.report_auth_recovery(snapshot);
    if let Some(launch) = terminal
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .or_else(|| frontend.terminal_launch())
    {
        let handle = launch
            .handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(handle) = handle {
            let _ = launch
                .hub
                .update_auth_recovery(handle.id(), snapshot.clone());
        }
    }
}

struct UnavailableChecker(AuthRecoveryReason);
#[async_trait::async_trait]
impl AuthRejectionRefresh for UnavailableChecker {
    async fn check_for_rejection(
        &self,
        _: RejectionCheckRequest,
        _: &tokio_util::sync::CancellationToken,
    ) -> RejectionCheckResult {
        RejectionCheckResult::refused(self.0)
    }
}
fn unavailable(
    reason: AuthRecoveryReason,
) -> (
    Arc<dyn RecoveryCredentialRoute>,
    Arc<dyn AuthRejectionRefresh>,
) {
    (
        Arc::new(UnsupportedRoute(reason)),
        Arc::new(UnavailableChecker(reason)),
    )
}

struct RecoveryFrontend {
    frontend: Arc<Mutex<Box<dyn AgentFrontend>>>,
    observer: RecoveryObserver,
}
impl UserMessageSink for RecoveryFrontend {
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.frontend.report_image_stale(warning);
    }
    fn write_message(&mut self, message: UserMessage) {
        self.frontend.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.frontend.replay_queued();
    }
    fn report_auth_recovery(&mut self, snapshot: &AuthRecoverySnapshot) {
        self.frontend.report_auth_recovery(snapshot);
    }
}
#[async_trait::async_trait]
impl AgentFrontend for RecoveryFrontend {
    fn recovery_observer(&self) -> Option<RecoveryObserver> {
        Some(self.observer.clone())
    }
    fn recovery_execution_id(&self) -> Option<ExecutionId> {
        self.frontend.recovery_execution_id()
    }
    fn recovery_observation(
        &mut self,
        observation: crate::data::automation_observation::Observation,
    ) {
        self.frontend.recovery_observation(observation);
    }
    fn translated_output(&mut self, item: crate::engine::agent_output::Translated) -> bool {
        self.frontend.translated_output(item)
    }
    fn output_redaction(&self) -> crate::engine::auth::redaction::RedactionSet {
        self.frontend
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .output_redaction()
    }
    fn terminal_launch(&self) -> Option<crate::engine::agent_runtime::execution::TerminalLaunch> {
        self.frontend.terminal_launch()
    }
    fn terminal_source(&self) -> Option<crate::data::execution_event::EventSource> {
        self.frontend.terminal_source()
    }
    fn program_status_config(
        &self,
    ) -> crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig {
        self.frontend.program_status_config()
    }
    fn report_status(&mut self, status: AgentStatus) {
        self.frontend.report_status(status);
    }
    fn report_progress(&mut self, progress: AgentProgress) {
        self.frontend.report_progress(progress);
    }
    fn take_io(&mut self) -> AgentIo {
        self.frontend.take_io()
    }
    fn acp_io_gates(&self) -> Option<AcpIoGates> {
        self.frontend.acp_io_gates()
    }
    fn set_agent_output_format(
        &mut self,
        format: crate::data::agent_output_format::AgentOutputFormat,
    ) {
        self.frontend.set_agent_output_format(format);
    }
    fn grace_timeout(&self) -> std::time::Duration {
        self.frontend.grace_timeout()
    }
    fn startup_timing(&self) -> crate::data::automation::StartupTiming {
        self.frontend.startup_timing()
    }
    fn stuck_timeout(&self) -> std::time::Duration {
        self.frontend.stuck_timeout()
    }
    fn terminal_automation(
        &self,
    ) -> Option<crate::engine::agent_runtime::execution::TerminalAutomationBinding> {
        self.frontend.terminal_automation()
    }
}

/// Admission folds the raw feed directly; only recovery work is enqueued. A
/// separate loss latch prevents partial evidence authorizing a refresh or write.
struct RawOwnerSink {
    generation: Arc<AtomicU64>,
    execution_id: ExecutionId,
    frontend: Arc<Mutex<Box<dyn AgentFrontend>>>,
    tx: tokio::sync::mpsc::Sender<Observation>,
    loss: tokio_util::sync::CancellationToken,
}
impl RecoveryObservationSink for RawOwnerSink {
    fn observe(&self, observation: Observation) {
        // Admission receives the raw feed independently of recovery queue
        // capacity. Never leave its readiness stale after recovery overload.
        self.frontend
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recovery_observation(observation.clone());
        if self.loss.is_cancelled() {
            return;
        }
        if observation.binding.execution_id != self.execution_id
            || observation.binding.source != ObservationSource::Osc7501
            || observation.binding.generation == 0
        {
            self.loss.cancel();
            return;
        }
        self.generation
            .fetch_max(observation.binding.generation, Ordering::SeqCst);
        if self.tx.try_send(observation).is_err() {
            self.loss.cancel();
        }
    }
}

/// Read the same resolved env coverage and surviving staged route that the
/// runtime will use. Agent-defined/provider selectors are never host authority.
fn selected_credential(
    session: &crate::data::session::Session,
    definition: &crate::engine::agent::AgentDefinition,
    run: &crate::engine::agent::AgentRunOptions,
    credentials: &crate::engine::auth::AgentCredentials,
    resolved: &crate::engine::agent_runtime::ResolvedAgentOptions,
    agent: RecoveryAgent,
    host_mounts: bool,
) -> SelectedCredential {
    use crate::engine::agent_runtime::ResolvedAgentOptions;
    let empty_overrides = Vec::new();
    let (pass, literal, overrides, staged) = match resolved {
        ResolvedAgentOptions::Container(o) => (
            &o.env_passthrough,
            &o.env_literal,
            &o.env_overrides,
            !o.refreshable_credentials.is_empty(),
        ),
        ResolvedAgentOptions::Sandbox(o) => {
            (&o.env_passthrough, &o.env_literal, &empty_overrides, false)
        }
    };
    let relevant = |name: &str| {
        let service = crate::engine::auth::service_for_credential(name);
        match agent {
            RecoveryAgent::Claude => {
                service == Some("anthropic")
                    || name.starts_with("ANTHROPIC_")
                    || name.starts_with("CLAUDE_CODE_USE_")
                    || name == "CLAUDE_CONFIG_DIR"
            }
            RecoveryAgent::Codex => {
                (service.is_some() && service != Some("github"))
                    || name.ends_with("API_KEY")
                    || name == "OPENAI_BASE_URL"
            }
            RecoveryAgent::Cursor => name == "CURSOR_API_KEY",
            RecoveryAgent::Antigravity => service == Some("google"),
            RecoveryAgent::Copilot => service == Some("github") || name.ends_with("API_KEY"),
            RecoveryAgent::OpenCode | RecoveryAgent::OpenCodeV2 | RecoveryAgent::Cline => {
                service.is_some() || name.ends_with("API_KEY")
            }
            RecoveryAgent::Custom => definition.auth_env.iter().any(|n| n == name),
        }
    };
    let caller = pass
        .iter()
        .any(|n| relevant(&n.0) && session.env().get(&n.0).is_some_and(|v| !v.is_empty()))
        || literal
            .iter()
            .any(|n| relevant(&n.key) && !n.value.is_empty())
        || overrides
            .iter()
            .any(|(n, v)| relevant(n) && !v.expose().is_empty());
    if caller {
        SelectedCredential::CallerEnv
    } else if staged {
        SelectedCredential::StagedHostOauthFile
    } else if matches!(
        credentials.delivery,
        crate::engine::auth::CredentialDelivery::File(_)
    ) {
        SelectedCredential::OneShotHostFile
    } else if credentials
        .env_vars
        .iter()
        .any(|(n, v)| relevant(n) && !v.is_empty())
    {
        SelectedCredential::HostOauthEnv
    } else if run.profile_state.is_some() || !host_mounts {
        SelectedCredential::PrivateProviderStore
    } else if matches!(
        agent,
        RecoveryAgent::Codex | RecoveryAgent::OpenCode | RecoveryAgent::Cline
    ) {
        SelectedCredential::LiveProviderStore
    } else {
        SelectedCredential::NoneSelected
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;
