use super::*;
use crate::data::automation_observation::ObservationBinding;
use std::collections::VecDeque;
use std::sync::Mutex;

struct Checker {
    results: Mutex<VecDeque<RejectionCheckResult>>,
    calls: Arc<Mutex<Vec<&'static str>>>,
}
#[async_trait::async_trait]
impl AuthRejectionRefresh for Checker {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        assert!(!cancel.is_cancelled());
        self.calls.lock().unwrap().push(match request.mode {
            RejectionCheckMode::RereadOnly => "read",
            RejectionCheckMode::RefreshIfNeeded => "refresh",
        });
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(unchanged())
    }
}
struct Adapter {
    calls: Arc<Mutex<Vec<&'static str>>>,
    continuation: RecoveryContinuationResult,
}
#[async_trait::async_trait]
impl AuthRecoveryAdapter for Adapter {
    async fn deliver(
        &self,
        request: RecoveryDeliveryRequest,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        assert!(!cancel.is_cancelled());
        assert_eq!(
            request.episode.authority_id,
            request.credential.authority_id
        );
        self.calls.lock().unwrap().push("deliver");
        RecoveryDeliveryResult::Delivered
    }
    async fn continue_task(
        &self,
        _: RecoveryContinuationRequest,
        cancel: &CancellationToken,
    ) -> RecoveryContinuationResult {
        assert!(!cancel.is_cancelled());
        self.calls.lock().unwrap().push("continue same task");
        self.continuation
    }
}
fn unchanged() -> RejectionCheckResult {
    RejectionCheckResult {
        verification: PostReadVerification::Unchanged,
        delivery: RecoveryDeliveryResult::NotAttempted,
        host_check: HostCheckResult::Checked,
    }
}
fn unavailable(reason: AuthRecoveryReason) -> RejectionCheckResult {
    RejectionCheckResult {
        verification: PostReadVerification::Unavailable(reason),
        ..unchanged()
    }
}
fn setup() -> (
    RecoveryCoordinator,
    Arc<Checker>,
    Arc<Mutex<Vec<&'static str>>>,
) {
    setup_with(RecoveryContinuationResult::Delivered)
}
fn setup_with(
    continuation: RecoveryContinuationResult,
) -> (
    RecoveryCoordinator,
    Arc<Checker>,
    Arc<Mutex<Vec<&'static str>>>,
) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let checker = Arc::new(Checker {
        results: Mutex::new(VecDeque::new()),
        calls: calls.clone(),
    });
    let binding = RecoveryOwnerBinding {
        execution_id: ExecutionId::new(),
        stream_generation: 1,
        authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
        workflow_step: None,
    };
    let coordinator = RecoveryCoordinator::new(
        binding,
        AuthRefreshSettings {
            enabled: true,
            threshold: Duration::from_secs(1200),
            tick: Duration::from_secs(60),
            attempt_budget: 3,
        },
        true,
        checker.clone(),
        Arc::new(Adapter {
            calls: calls.clone(),
            continuation,
        }),
    );
    (coordinator, checker, calls)
}
fn observe(coordinator: &mut RecoveryCoordinator, kind: ObservationKind) {
    let observation = Observation {
        binding: ObservationBinding {
            execution_id: coordinator.binding.execution_id.clone(),
            source: ObservationSource::Osc7501,
            generation: coordinator.binding.stream_generation,
            sequence: coordinator.sequence + 1,
        },
        kind,
    };
    coordinator.on_observation(observation);
}
fn block(coordinator: &mut RecoveryCoordinator) {
    observe(coordinator, ObservationKind::Blocked(BlockedReason::Auth));
}
fn state(coordinator: &RecoveryCoordinator) -> AuthRecoveryState {
    coordinator.snapshot().unwrap().progress.state
}
fn credential(coordinator: &RecoveryCoordinator) -> CheckedCredential {
    CheckedCredential {
        authority_id: coordinator.binding.authority_id,
        revision: 1,
    }
}
async fn advance(coordinator: &mut RecoveryCoordinator) {
    // Time is injected only by this unit module, not by production/component APIs.
    coordinator.due = Instant::now();
    coordinator.advance().await;
}

#[test]
fn only_current_bound_root_auth_opens_an_episode() {
    let (mut coordinator, _, _) = setup();
    for kind in [
        ObservationKind::OscIdle,
        ObservationKind::OscWorking,
        ObservationKind::OscError,
        ObservationKind::Blocked(BlockedReason::Permission),
        ObservationKind::Blocked(BlockedReason::Input),
        ObservationKind::OscDescendantVeto(true),
    ] {
        observe(&mut coordinator, kind);
        assert!(coordinator.snapshot().is_none());
    }
    let good = Observation {
        binding: ObservationBinding {
            execution_id: coordinator.binding.execution_id.clone(),
            source: ObservationSource::Osc7501,
            generation: 1,
            sequence: coordinator.sequence + 2,
        },
        kind: ObservationKind::Blocked(BlockedReason::Auth),
    };
    let mut wrong = good.clone();
    wrong.binding.execution_id = ExecutionId::new();
    coordinator.on_observation(wrong);
    let mut wrong = good.clone();
    wrong.binding.generation = 2;
    coordinator.on_observation(wrong);
    let mut wrong = good.clone();
    wrong.binding.source = ObservationSource::Native;
    coordinator.on_observation(wrong);
    let mut wrong = good.clone();
    wrong.binding.sequence = coordinator.sequence;
    coordinator.on_observation(wrong);
    assert!(coordinator.snapshot().is_none());
    coordinator.on_observation(good);
    assert_eq!(state(&coordinator), AuthRecoveryState::Checking);
}

#[test]
fn opt_out_and_absent_signal_do_not_manufacture_a_recovery() {
    let (mut coordinator, _, _) = setup();
    assert_eq!(
        coordinator.unavailable_reason(),
        Some(AuthRecoveryReason::NoStatusSignal)
    );
    coordinator.status_enabled = false;
    block(&mut coordinator);
    assert!(coordinator.snapshot().is_none());
    assert_eq!(
        coordinator.unavailable_reason(),
        Some(AuthRecoveryReason::ProgramStatusDisabled)
    );
    coordinator.status_enabled = true;
    coordinator.refresh.enabled = false;
    block(&mut coordinator);
    assert_eq!(state(&coordinator), AuthRecoveryState::Unsupported);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::RefreshDisabled)
    );
    assert!(coordinator.next.is_none());
    assert_eq!(coordinator.attempts, 0);
}

#[test]
fn invalidation_requires_owner_rebind_and_keeps_budget() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.attempts = 2;
    coordinator.project(AuthRecoveryState::Checking, None);
    let old = coordinator.episode().unwrap().clone();
    observe(
        &mut coordinator,
        ObservationKind::OscInvalidated {
            reason: "clear is not success".into(),
        },
    );
    assert_eq!(state(&coordinator), AuthRecoveryState::Cancelled);
    assert!(coordinator.cancel.is_cancelled());
    block(&mut coordinator);
    assert_eq!(coordinator.episode(), Some(&old));
    let mut binding = coordinator.binding.clone();
    assert!(!coordinator.rebind(binding.clone()));
    binding.stream_generation += 1;
    assert!(coordinator.rebind(binding));
    block(&mut coordinator);
    assert_eq!(coordinator.attempts, 2);
    assert_ne!(coordinator.episode(), Some(&old));
    assert_eq!(coordinator.snapshot().unwrap().progress.outcome, None);
}

#[tokio::test(start_paused = true)]
async fn ordered_methods_never_restart_and_delivery_is_not_resumption() {
    let (mut coordinator, checker, calls) = setup();
    let credential = credential(&coordinator);
    checker.results.lock().unwrap().extend([
        unchanged(),
        RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            ..unchanged()
        },
    ]);
    block(&mut coordinator);
    for _ in 0..4 {
        advance(&mut coordinator).await;
    }
    assert_eq!(
        *calls.lock().unwrap(),
        ["read", "refresh", "deliver", "continue same task"]
    );
    assert_eq!(
        state(&coordinator),
        AuthRecoveryState::ContinuationDelivered
    );
    assert_eq!(coordinator.attempts, 1);
    assert!(coordinator.snapshot().unwrap().progress.outcome.is_none());
    let episode = coordinator.episode().unwrap().clone();
    // Even usable credentials plus work reports do not qualify consumption.
    observe(&mut coordinator, ObservationKind::OscWorking);
    assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
    assert!(coordinator.record_credential_consumed(&episode, credential));
    assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
    observe(&mut coordinator, ObservationKind::OscWorking);
    assert_eq!(state(&coordinator), AuthRecoveryState::Resumed);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.outcome,
        Some(AuthRecoveryOutcome::ResumedAutomatically)
    );
}

#[tokio::test(start_paused = true)]
async fn duplicate_reports_cannot_refill_budget_and_exhaustion_only_rereads() {
    let (mut coordinator, _, calls) = setup();
    block(&mut coordinator);
    let episode = coordinator.episode().cloned();
    for _ in 0..3 {
        advance(&mut coordinator).await; // debit and reread
        for _ in 0..50 {
            block(&mut coordinator);
        }
        advance(&mut coordinator).await; // one rejection check
    }
    assert_eq!(coordinator.attempts, 3);
    assert_eq!(coordinator.episode(), episode.as_ref());
    assert_eq!(state(&coordinator), AuthRecoveryState::AutomaticExhausted);
    for _ in 0..4 {
        advance(&mut coordinator).await;
    }
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| **c == "refresh")
            .count(),
        3
    );
    assert_eq!(coordinator.attempts, 3);
    assert!(coordinator.snapshot().unwrap().progress.outcome.is_none());
    assert!(!coordinator.suspends_blocked_policy());
    coordinator.retry_owner_locally();
    assert_eq!(coordinator.attempts, 0);
    assert_ne!(coordinator.episode(), episode.as_ref());
}

#[tokio::test(start_paused = true)]
async fn distinct_transient_reasons_have_bounded_rechecks_without_login() {
    for reason in [
        AuthRecoveryReason::Offline,
        AuthRecoveryReason::RateLimited,
        AuthRecoveryReason::LockContended,
    ] {
        let (mut coordinator, checker, _) = setup();
        checker
            .results
            .lock()
            .unwrap()
            .push_back(unavailable(reason));
        block(&mut coordinator);
        advance(&mut coordinator).await;
        assert_eq!(state(&coordinator), AuthRecoveryState::Failed);
        assert_eq!(
            coordinator.snapshot().unwrap().progress.reason,
            Some(reason)
        );
        assert_eq!(coordinator.snapshot().unwrap().progress.outcome, None);
        assert!(coordinator.due > Instant::now());
        assert!((Duration::from_secs(5)..=Duration::from_secs(60)).contains(&coordinator.delay()));
    }
}

#[test]
fn login_requires_evidence_and_intervention_survives_intermediate_states() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.finish_attempt(AuthRecoveryReason::LoginNeeded);
    assert_eq!(state(&coordinator), AuthRecoveryState::AwaitingUserAuth);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.outcome,
        Some(AuthRecoveryOutcome::ManualAuthRequired)
    );
    coordinator.external_credential_changed();
    assert!(coordinator.record_user_authentication(&coordinator.episode().unwrap().clone()));
    let credential = credential(&coordinator);
    coordinator.usable = Some(credential);
    coordinator.project(AuthRecoveryState::CredentialDelivered, None);
    let episode = coordinator.episode().unwrap().clone();
    assert!(coordinator.record_credential_consumed(&episode, credential));
    observe(&mut coordinator, ObservationKind::OscIdle);
    assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
    observe(&mut coordinator, ObservationKind::OscDone);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.outcome,
        Some(AuthRecoveryOutcome::ResumedAfterUserAuth)
    );
}

#[test]
fn clear_error_idle_and_advisory_are_not_resumption_evidence() {
    for kind in [
        ObservationKind::OscIdle,
        ObservationKind::OscError,
        ObservationKind::OscInvalidated {
            reason: "clear".into(),
        },
    ] {
        let (mut coordinator, _, _) = setup();
        block(&mut coordinator);
        let credential = credential(&coordinator);
        coordinator.usable = Some(credential);
        let episode = coordinator.episode().unwrap().clone();
        assert!(coordinator.record_credential_consumed(&episode, credential));
        coordinator.apply_completion(
            Operation::Continue(credential),
            Completion::Continuation(RecoveryContinuationResult::AlreadyResumed),
        );
        assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
        observe(&mut coordinator, kind);
        assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
    }
}

#[test]
fn uncertain_continuation_survives_retry_and_new_episode() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    let credential = credential(&coordinator);
    coordinator.continuation_used = true;
    coordinator.apply_completion(
        Operation::Continue(credential),
        Completion::Continuation(RecoveryContinuationResult::Uncertain),
    );
    coordinator.retry_owner_locally();
    coordinator.usable = Some(credential);
    coordinator.delivered(credential);
    assert!(coordinator.next.is_none());
    assert!(coordinator.continuation_used);
    assert!(coordinator.uncertain_generations.contains(&1));
    // A different block in this generation still cannot write.
    coordinator.continuation_used = false;
    coordinator.delivered(credential);
    assert!(coordinator.next.is_none());
}

#[test]
fn permission_mid_recovery_cancels_and_preserves_original_input_boundary() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    let boundary = coordinator.blocked_sequence;
    let token = coordinator.cancel.child_token();
    observe(
        &mut coordinator,
        ObservationKind::Blocked(BlockedReason::Permission),
    );
    assert!(token.is_cancelled());
    assert!(coordinator.next.is_none());
    assert!(!coordinator.suspends_blocked_policy());
    block(&mut coordinator);
    assert_eq!(coordinator.blocked_sequence, boundary);
    assert_eq!(coordinator.attempts, 0);
}

#[tokio::test(start_paused = true)]
async fn source_change_is_not_authentication_or_a_budget_reset() {
    let (mut coordinator, checker, calls) = setup();
    let credential = credential(&coordinator);
    checker
        .results
        .lock()
        .unwrap()
        .push_back(RejectionCheckResult {
            verification: PostReadVerification::Changed(credential),
            ..unchanged()
        });
    block(&mut coordinator);
    advance(&mut coordinator).await;
    advance(&mut coordinator).await;
    assert_eq!(*calls.lock().unwrap(), ["read", "deliver"]);
    assert_eq!(coordinator.attempts, 1);
    assert!(coordinator.usable.is_none());
    assert!(!coordinator
        .record_credential_consumed(&coordinator.episode().unwrap().clone(), credential));
    assert!(!calls.lock().unwrap().contains(&"continue same task"));
}

#[tokio::test(start_paused = true)]
async fn monitor_delivery_is_not_repeated_and_foreign_handles_cancel() {
    let (mut coordinator, checker, calls) = setup();
    let credential = credential(&coordinator);
    checker
        .results
        .lock()
        .unwrap()
        .push_back(RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            delivery: RecoveryDeliveryResult::Delivered,
            ..unchanged()
        });
    block(&mut coordinator);
    advance(&mut coordinator).await;
    advance(&mut coordinator).await;
    assert_eq!(*calls.lock().unwrap(), ["read", "continue same task"]);
    let (mut coordinator, checker, _) = setup();
    checker
        .results
        .lock()
        .unwrap()
        .push_back(RejectionCheckResult {
            verification: PostReadVerification::Changed(credential),
            ..unchanged()
        });
    block(&mut coordinator);
    advance(&mut coordinator).await;
    assert_eq!(state(&coordinator), AuthRecoveryState::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn cancelled_completion_cannot_mutate_a_new_episode() {
    let (mut coordinator, _, calls) = setup();
    block(&mut coordinator);
    let old_episode = coordinator.episode().unwrap().clone();
    let credential = credential(&coordinator);
    let cancel = coordinator.cancel.child_token();
    coordinator.pending = Some(Pending {
        episode: old_episode,
        operation: Operation::Refresh,
        cancel,
        task: tokio::spawn(async move {
            Completion::Check(RejectionCheckResult {
                verification: PostReadVerification::Usable(credential),
                ..unchanged()
            })
        }),
    });
    coordinator.retry_owner_locally();
    let new_episode = coordinator.episode().unwrap().clone();
    let before = coordinator.snapshot().cloned();
    coordinator.advance().await;
    assert_eq!(coordinator.episode(), Some(&new_episode));
    assert_eq!(coordinator.snapshot(), before.as_ref());
    assert!(coordinator.usable.is_none());
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stale_uncertainty_fences_new_episode_before_it_can_write() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    let old_episode = coordinator.episode().unwrap().clone();
    let credential = credential(&coordinator);
    coordinator.continuation_used = true;
    coordinator.pending = Some(Pending {
        episode: old_episode,
        operation: Operation::Continue(credential),
        cancel: coordinator.cancel.child_token(),
        task: tokio::spawn(async {
            Completion::Continuation(RecoveryContinuationResult::Uncertain)
        }),
    });
    coordinator.retry_owner_locally();
    let before = coordinator.snapshot().cloned();
    coordinator.advance().await;
    assert_eq!(coordinator.snapshot(), before.as_ref());
    assert!(coordinator.uncertain_generations.contains(&1));
    coordinator.usable = Some(credential);
    coordinator.delivered(credential);
    assert!(coordinator.next.is_none());
}

#[test]
fn veto_clear_is_not_a_fresh_work_report() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    let credential = credential(&coordinator);
    coordinator.usable = Some(credential);
    observe(&mut coordinator, ObservationKind::OscDescendantVeto(true));
    observe(&mut coordinator, ObservationKind::OscWorking);
    observe(&mut coordinator, ObservationKind::OscDescendantVeto(false));
    let episode = coordinator.episode().unwrap().clone();
    coordinator.record_credential_consumed(&episode, credential);
    assert_ne!(state(&coordinator), AuthRecoveryState::Resumed);
    observe(&mut coordinator, ObservationKind::OscWorking);
    assert_eq!(state(&coordinator), AuthRecoveryState::Resumed);
}

#[test]
fn automatic_external_change_does_not_claim_a_human_login() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.external_credential_changed();
    let credential = credential(&coordinator);
    coordinator.usable = Some(credential);
    let episode = coordinator.episode().unwrap().clone();
    coordinator.record_credential_consumed(&episode, credential);
    observe(&mut coordinator, ObservationKind::OscWorking);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.outcome,
        Some(AuthRecoveryOutcome::ResumedAutomatically)
    );
}

#[test]
fn rebind_after_exhaustion_keeps_only_cheap_observation() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.attempts = 3;
    coordinator.finish_attempt(AuthRecoveryReason::AttemptBudgetExhausted);
    observe(
        &mut coordinator,
        ObservationKind::OscInvalidated {
            reason: "reset".into(),
        },
    );
    let mut binding = coordinator.binding.clone();
    binding.stream_generation = 2;
    binding.workflow_step = Some(RecoveryWorkflowStep {
        step_index: 7,
        step_attempt: 12,
    });
    assert!(coordinator.rebind(binding));
    block(&mut coordinator);
    assert_eq!(state(&coordinator), AuthRecoveryState::AutomaticExhausted);
    assert_eq!(coordinator.attempts, 3);
    assert!(matches!(
        coordinator.next,
        Some(Operation::Read { observe_only: true })
    ));
}

#[tokio::test(start_paused = true)]
async fn watched_provider_can_deliver_new_usable_material_without_a_host_check() {
    let (mut coordinator, checker, calls) = setup();
    let credential = credential(&coordinator);
    checker.results.lock().unwrap().extend([
        unavailable(AuthRecoveryReason::ProviderOwned),
        RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            ..unchanged()
        },
    ]);
    block(&mut coordinator);
    advance(&mut coordinator).await;
    assert_eq!(state(&coordinator), AuthRecoveryState::Unsupported);
    assert_eq!(coordinator.attempts, 1);
    advance(&mut coordinator).await;
    advance(&mut coordinator).await;
    advance(&mut coordinator).await;
    assert_eq!(
        *calls.lock().unwrap(),
        ["read", "read", "deliver", "continue same task"]
    );
    assert_eq!(coordinator.attempts, 2);
    assert_eq!(
        state(&coordinator),
        AuthRecoveryState::ContinuationDelivered
    );
}

// ---- Adversarial review regressions (coordinator-review.md) ----

#[tokio::test(start_paused = true)]
async fn later_block_after_root_work_is_a_new_episode_with_its_own_boundary() {
    // CR-1: a second auth block in the same generation must not inherit the
    // old boundary or the consumed continuation, nor refill the budget.
    let (mut coordinator, checker, calls) = setup();
    let credential = credential(&coordinator);
    checker.results.lock().unwrap().extend([
        unchanged(),
        RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            ..unchanged()
        },
    ]);
    block(&mut coordinator);
    for _ in 0..4 {
        advance(&mut coordinator).await;
    }
    assert_eq!(
        state(&coordinator),
        AuthRecoveryState::ContinuationDelivered
    );
    let old_episode = coordinator.episode().unwrap().clone();
    let old_boundary = coordinator.blocked_sequence;
    observe(&mut coordinator, ObservationKind::OscWorking);
    block(&mut coordinator);
    assert_ne!(coordinator.episode(), Some(&old_episode));
    assert!(coordinator.blocked_sequence > old_boundary);
    assert!(!coordinator.continuation_used);
    assert_eq!(coordinator.attempts, 1);
    assert_eq!(coordinator.snapshot().unwrap().progress.attempt_count, 1);
    assert!(matches!(
        coordinator.next,
        Some(Operation::Read {
            observe_only: false
        })
    ));
    assert!(coordinator.due > Instant::now(), "re-blocks keep backoff");
    assert!(coordinator.suspends_blocked_policy());
    // A duplicate report without intervening root work is the same block.
    let episode = coordinator.episode().unwrap().clone();
    block(&mut coordinator);
    assert_eq!(coordinator.episode(), Some(&episode));
    assert_eq!(
        *calls.lock().unwrap(),
        ["read", "refresh", "deliver", "continue same task"]
    );
}

#[test]
fn nothing_scheduled_does_not_suspend_generic_blocked_policy() {
    // CR-2: an idle Checking/Delivered projection is not active recovery.
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    let credential = credential(&coordinator);
    coordinator.usable = Some(credential);
    assert!(coordinator.suspends_blocked_policy()); // first attempt scheduled
    coordinator.apply_completion(
        Operation::Continue(credential),
        Completion::Continuation(RecoveryContinuationResult::AlreadyResumed),
    );
    assert!(coordinator.next.is_none());
    assert!(coordinator.root_auth);
    assert!(!coordinator.suspends_blocked_policy());
    coordinator.apply_completion(
        Operation::Continue(credential),
        Completion::Continuation(RecoveryContinuationResult::Delivered),
    );
    assert_eq!(
        state(&coordinator),
        AuthRecoveryState::ContinuationDelivered
    );
    assert!(!coordinator.suspends_blocked_policy());
    // An evidenced login wait still suspends generic policy.
    coordinator.finish_attempt(AuthRecoveryReason::LoginNeeded);
    assert!(coordinator.suspends_blocked_policy());
}

#[tokio::test(start_paused = true)]
async fn refused_continuation_retries_ingress_only_without_host_checks() {
    // CR-3: a definite ingress refusal after verified delivery never falls
    // back to a reread/host check/redelivery and stays within budget.
    let (mut coordinator, checker, calls) = setup_with(RecoveryContinuationResult::Unavailable(
        AuthRecoveryReason::InputControlHeld,
    ));
    let credential = credential(&coordinator);
    checker
        .results
        .lock()
        .unwrap()
        .push_back(RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            ..unchanged()
        });
    block(&mut coordinator);
    for _ in 0..3 {
        advance(&mut coordinator).await;
    }
    assert_eq!(state(&coordinator), AuthRecoveryState::Failed);
    assert!(matches!(
        coordinator.next,
        Some(Operation::RetryContinue(_))
    ));
    for _ in 0..5 {
        advance(&mut coordinator).await;
    }
    let calls = calls.lock().unwrap().clone();
    assert!(!calls.contains(&"refresh"), "{calls:?}");
    assert_eq!(calls.iter().filter(|c| **c == "deliver").count(), 1);
    assert_eq!(
        calls.iter().filter(|c| **c == "continue same task").count(),
        3
    );
    assert_eq!(coordinator.attempts, 3);
    assert_eq!(state(&coordinator), AuthRecoveryState::AutomaticExhausted);

    for (reason, expected) in [
        (
            AuthRecoveryReason::ManualInputSinceBlock,
            AuthRecoveryState::Failed,
        ),
        (
            AuthRecoveryReason::InputUnavailable,
            AuthRecoveryState::Unsupported,
        ),
    ] {
        let (mut coordinator, _, _) = setup();
        block(&mut coordinator);
        coordinator.attempts = 1;
        let refused = self::credential(&coordinator);
        coordinator.apply_completion(
            Operation::Continue(refused),
            Completion::Continuation(RecoveryContinuationResult::Unavailable(reason)),
        );
        assert_eq!(state(&coordinator), expected);
        assert_eq!(
            coordinator.snapshot().unwrap().progress.reason,
            Some(reason)
        );
        assert!(
            coordinator.next.is_none(),
            "{reason:?} must stop automation"
        );
        assert!(!coordinator.suspends_blocked_policy());
    }
}

#[test]
fn port_refusals_are_never_login_evidence() {
    // CR-4: only the checker's verification may open an awaiting_user_auth wait.
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.attempts = 1;
    let credential = credential(&coordinator);
    coordinator.apply_completion(
        Operation::Deliver(credential),
        Completion::Delivery(
            credential,
            RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::LoginNeeded),
        ),
    );
    assert_eq!(state(&coordinator), AuthRecoveryState::Failed);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::DeliveryFailed)
    );
    coordinator.credential(
        RejectionCheckResult {
            verification: PostReadVerification::Usable(credential),
            delivery: RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::LoginNeeded),
            host_check: HostCheckResult::Checked,
        },
        Operation::Read {
            observe_only: false,
        },
    );
    assert_ne!(state(&coordinator), AuthRecoveryState::AwaitingUserAuth);
    coordinator.apply_completion(
        Operation::Continue(credential),
        Completion::Continuation(RecoveryContinuationResult::Unavailable(
            AuthRecoveryReason::LoginNeeded,
        )),
    );
    assert_ne!(state(&coordinator), AuthRecoveryState::AwaitingUserAuth);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::PromptNotReady)
    );
    assert!(coordinator.snapshot().unwrap().progress.outcome.is_none());
}

#[test]
fn prompt_blocks_and_vetoes_keep_login_and_exhaustion_remediation() {
    // CR-5: permission/question blocks keep their own policy without erasing
    // manual_auth_required or the exhausted retry-locally action.
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.finish_attempt(AuthRecoveryReason::LoginNeeded);
    for kind in [
        ObservationKind::Blocked(BlockedReason::Permission),
        ObservationKind::Blocked(BlockedReason::Input),
        ObservationKind::OscDescendantVeto(true),
    ] {
        observe(&mut coordinator, kind);
        assert_eq!(state(&coordinator), AuthRecoveryState::AwaitingUserAuth);
        assert_eq!(
            coordinator.snapshot().unwrap().progress.outcome,
            Some(AuthRecoveryOutcome::ManualAuthRequired)
        );
        assert!(!coordinator.suspends_blocked_policy());
    }
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.attempts = 3;
    coordinator.finish_attempt(AuthRecoveryReason::AttemptBudgetExhausted);
    observe(&mut coordinator, ObservationKind::OscDescendantVeto(true));
    observe(
        &mut coordinator,
        ObservationKind::Blocked(BlockedReason::Permission),
    );
    assert_eq!(state(&coordinator), AuthRecoveryState::AutomaticExhausted);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.next_action,
        AuthRecoveryNextAction::ContinueManually
    );
    // Active work is still interrupted as before.
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    observe(&mut coordinator, ObservationKind::OscDescendantVeto(true));
    assert_eq!(state(&coordinator), AuthRecoveryState::Failed);
}

async fn panicking_continuation() -> Completion {
    panic!("adapter panicked at ingress")
}

#[tokio::test(start_paused = true)]
async fn panicked_continuation_is_fenced_and_only_watched() {
    // CR-6: a panic is a possible write; no full attempt may follow it.
    let (mut coordinator, _, calls) = setup();
    block(&mut coordinator);
    coordinator.attempts = 1;
    let credential = credential(&coordinator);
    coordinator.continuation_used = true;
    coordinator.next = None;
    coordinator.pending = Some(Pending {
        episode: coordinator.episode().unwrap().clone(),
        operation: Operation::Continue(credential),
        cancel: coordinator.cancel.child_token(),
        task: tokio::spawn(panicking_continuation()),
    });
    coordinator.advance().await;
    assert!(coordinator.uncertain_generations.contains(&1));
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::UncertainDelivery)
    );
    assert!(matches!(
        coordinator.next,
        Some(Operation::Read { observe_only: true })
    ));
    assert_eq!(coordinator.attempts, 1);
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn only_evidenced_outside_change_refills_exhausted_budget_and_unsupported_stays_specific() {
    let (mut coordinator, _, _) = setup();
    block(&mut coordinator);
    coordinator.attempts = 3;
    coordinator.finish_attempt(AuthRecoveryReason::AttemptBudgetExhausted);
    let old = coordinator.episode().unwrap().clone();
    let credential = credential(&coordinator);
    coordinator.credential(
        RejectionCheckResult {
            verification: PostReadVerification::Changed(credential),
            delivery: RecoveryDeliveryResult::Delivered,
            host_check: HostCheckResult::SourceChangedExternally,
        },
        Operation::Read { observe_only: true },
    );
    assert_ne!(coordinator.episode(), Some(&old));
    assert_eq!(coordinator.attempts, 1);
    assert_eq!(state(&coordinator), AuthRecoveryState::Failed);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::CredentialUnchanged)
    );
    assert!(coordinator.snapshot().unwrap().progress.outcome.is_none());
    coordinator.finish_attempt(AuthRecoveryReason::MethodUnqualified);
    observe(&mut coordinator, ObservationKind::OscWorking);
    block(&mut coordinator);
    assert_eq!(state(&coordinator), AuthRecoveryState::Unsupported);
    assert_eq!(
        coordinator.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::MethodUnqualified)
    );
    assert_eq!(
        coordinator.snapshot().unwrap().progress.next_action,
        AuthRecoveryNextAction::ContinueManually
    );
}

#[test]
fn execution_cancellation_immediately_cancels_episode_children_and_cannot_be_rearmed() {
    let (coordinator, _, _) = setup();
    let execution = CancellationToken::new();
    let mut coordinator = coordinator.with_execution_cancellation(execution.clone());
    block(&mut coordinator);
    let in_flight = coordinator.cancel.clone();
    execution.cancel();
    assert!(in_flight.is_cancelled());
    assert!(
        !coordinator.automatic_enabled(),
        "cancelled owners cannot dispatch queued work"
    );
    assert!(!coordinator.suspends_blocked_policy());
    coordinator.open_episode();
    assert!(
        coordinator.cancel.is_cancelled(),
        "queued final evidence cannot rearm a cancelled execution"
    );
}
