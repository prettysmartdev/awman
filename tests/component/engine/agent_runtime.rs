//! Production scanner -> shared lifecycle -> owner coordinator, with credential
//! and ingress ports replaced by in-memory fakes. No host agents or credentials.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use awman::command::automation::auth_recovery::{
    coordinator::{RecoveryCoordinator, RecoveryOwnerBinding},
    AuthRecoveryCoordinator,
};
use awman::data::auth_recovery::{AuthRecoveryReason, AuthRecoveryState, CredentialAuthorityId};
use awman::data::automation_observation::{BlockedReason, Observation, ObservationKind};
use awman::data::config::AuthRefreshSettings;
use awman::data::ids::ExecutionId;
use awman::engine::agent_runtime::auth_recovery::{
    AuthRecoveryAdapter, RecoveryContinuationRequest, RecoveryContinuationResult,
    RecoveryDeliveryRequest, RecoveryObservationSink,
};
use awman::engine::agent_runtime::program_status::{
    ProgramStatusBridgeConfig, ProgramStatusStream, ProgramStatusTracker, RecoveryObservationQueue,
};
use awman::engine::credential_refresh::rejection::*;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Observations(Mutex<Vec<Observation>>);
impl RecoveryObservationSink for Observations {
    fn observe(&self, observation: Observation) {
        self.0.lock().unwrap().push(observation);
    }
}
impl Observations {
    fn drain(&self, owner: &mut RecoveryCoordinator) {
        for observation in std::mem::take(&mut *self.0.lock().unwrap()) {
            owner.on_observation(observation);
        }
    }
}
struct NoMethod;
#[async_trait::async_trait]
impl AuthRejectionRefresh for NoMethod {
    async fn check_for_rejection(
        &self,
        _: RejectionCheckRequest,
        _: &CancellationToken,
    ) -> RejectionCheckResult {
        RejectionCheckResult {
            verification: PostReadVerification::Unavailable(AuthRecoveryReason::MethodUnqualified),
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: HostCheckResult::NotChecked(AuthRecoveryReason::MethodUnqualified),
        }
    }
}
struct NoIngress;
#[async_trait::async_trait]
impl AuthRecoveryAdapter for NoIngress {
    async fn deliver(
        &self,
        _: RecoveryDeliveryRequest,
        _: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        panic!("unqualified method must not deliver");
    }
    async fn continue_task(
        &self,
        _: RecoveryContinuationRequest,
        _: &CancellationToken,
    ) -> RecoveryContinuationResult {
        panic!("unqualified method must not write");
    }
}
fn settings() -> AuthRefreshSettings {
    AuthRefreshSettings {
        enabled: true,
        threshold: Duration::from_secs(1200),
        tick: Duration::from_secs(60),
        attempt_budget: 3,
    }
}
fn owner(
    execution_id: ExecutionId,
    status_enabled: bool,
    checker: Arc<dyn AuthRejectionRefresh>,
    adapter: Arc<dyn AuthRecoveryAdapter>,
) -> RecoveryCoordinator {
    RecoveryCoordinator::new(
        RecoveryOwnerBinding {
            execution_id,
            stream_generation: 1,
            authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
            workflow_step: None,
        },
        settings(),
        status_enabled,
        checker,
        adapter,
    )
}
fn report(body: &str) -> Vec<u8> {
    format!("\x1b]7501;{body}\x07").into_bytes()
}
fn feed(stream: &mut ProgramStatusStream, body: &str) {
    stream.feed(&report(body), |_| {});
}

#[test]
fn split_malformed_nested_and_duplicate_reports_keep_raw_root_evidence() {
    let execution = ExecutionId::new();
    let tracker = ProgramStatusTracker::shared();
    let seen = Arc::new(Observations::default());
    let mut stdout = ProgramStatusStream::new(tracker.clone(), Default::default())
        .with_recovery_observer(execution.clone(), seen.clone());
    let mut stderr = ProgramStatusStream::new(tracker.clone(), Default::default())
        .with_recovery_observer(execution.clone(), seen.clone());
    let mut owner = owner(execution, true, Arc::new(NoMethod), Arc::new(NoIngress));
    for chunk in report("state=blocked:kind=auth").chunks(2) {
        stdout.feed(chunk, |_| {});
    }
    feed(&mut stderr, "id=sub/one:state=blocked:kind=auth");
    feed(
        &mut stdout,
        "id=sub/one/deeper:state=blocked:kind=permission",
    );
    feed(&mut stderr, "id=../escape:state=blocked:kind=auth");
    feed(&mut stdout, "state=unknown:kind=auth");
    let observations = seen.0.lock().unwrap().clone();
    assert_eq!(observations.len(), 2); // root auth, then one descendant veto
    assert_eq!(
        observations[0].kind,
        ObservationKind::Blocked(BlockedReason::Auth)
    );
    assert_eq!(
        observations[1].kind,
        ObservationKind::OscDescendantVeto(true)
    );
    assert_eq!(
        observations[0].binding.generation,
        observations[1].binding.generation
    );
    assert!(observations[0].binding.sequence < observations[1].binding.sequence);
    seen.drain(&mut owner);
    let episode = owner.episode().unwrap().clone();
    for _ in 0..100 {
        feed(&mut stdout, "state=blocked:kind=auth:msg=ZGlmZmVyZW50");
    }
    assert_eq!(
        seen.0.lock().unwrap().len(),
        100,
        "raw duplicates precede display debounce"
    );
    seen.drain(&mut owner);
    assert_eq!(owner.episode(), Some(&episode));
    assert_eq!(owner.snapshot().unwrap().progress.attempt_count, 0);
    // A descendant can dominate the display; the raw root remains distinct.
    assert!(tracker.lock().unwrap().reporting());
}

#[test]
fn descendant_auth_metadata_and_error_prose_never_open_an_episode() {
    let execution = ExecutionId::new();
    let seen = Arc::new(Observations::default());
    let mut stream = ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
        .with_recovery_observer(execution.clone(), seen.clone());
    let mut owner = owner(execution, true, Arc::new(NoMethod), Arc::new(NoIngress));
    stream.feed(b"401 failed to authenticate: run login", |_| {});
    for body in [
        "id=child:state=blocked:kind=auth",
        "state=error:app=claude:msg=YXV0aA==",
        "state=blocked:kind=permission",
        "state=blocked:kind=question",
    ] {
        feed(&mut stream, body);
    }
    seen.drain(&mut owner);
    assert!(owner.episode().is_none());
    assert_eq!(
        owner.unavailable_reason(),
        Some(AuthRecoveryReason::NoStatusSignal)
    );
}

#[test]
fn clear_reset_disconnect_and_end_cancel_without_claiming_recovery() {
    for ending in ["clear", "reset", "disconnect", "end"] {
        let execution = ExecutionId::new();
        let seen = Arc::new(Observations::default());
        let mut stream =
            ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
                .with_recovery_observer(execution.clone(), seen.clone());
        let mut owner = owner(execution, true, Arc::new(NoMethod), Arc::new(NoIngress));
        feed(&mut stream, "state=blocked:kind=auth");
        seen.drain(&mut owner);
        let episode = owner.episode().cloned();
        match ending {
            "clear" => feed(&mut stream, "state=clear"),
            "reset" => {
                stream.feed(b"\x1bc", |_| {});
            }
            "disconnect" => stream.disconnect(),
            _ => {
                stream.finish();
            }
        }
        feed(&mut stream, "state=done");
        feed(&mut stream, "state=blocked:kind=auth");
        seen.drain(&mut owner);
        assert_eq!(owner.episode(), episode.as_ref());
        assert_eq!(
            owner.snapshot().unwrap().progress.state,
            AuthRecoveryState::Cancelled
        );
        assert_eq!(owner.snapshot().unwrap().progress.outcome, None);
    }
}

#[tokio::test]
async fn bounded_raw_queue_loss_is_an_explicit_binding_invalidation() {
    let execution = ExecutionId::new();
    let (sink, mut inbox) = RecoveryObservationQueue::bounded(execution.clone(), 1, 1);
    let mut stream = ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
        .with_recovery_observer(execution.clone(), sink);
    let mut owner = owner(execution, true, Arc::new(NoMethod), Arc::new(NoIngress));
    feed(&mut stream, "state=blocked:kind=auth");
    owner.on_observation(inbox.recv().await.unwrap());
    feed(&mut stream, "state=blocked:kind=auth");
    feed(&mut stream, "state=working"); // overflow must discard both queued facts
    let lost = inbox.recv().await.unwrap();
    assert!(matches!(lost.kind, ObservationKind::SourceLost { .. }));
    owner.on_observation(lost);
    assert_eq!(
        owner.snapshot().unwrap().progress.state,
        AuthRecoveryState::Cancelled
    );
    assert!(inbox.recv().await.is_none());
}

#[tokio::test]
async fn disabled_and_absent_status_report_no_qualified_signal_without_side_effects() {
    for enabled in [false, true] {
        let execution = ExecutionId::new();
        let seen = Arc::new(Observations::default());
        let tracker = ProgramStatusTracker::shared();
        let mut stream = ProgramStatusStream::new(
            tracker.clone(),
            ProgramStatusBridgeConfig {
                enabled,
                answer_queries: true,
            },
        )
        .with_recovery_observer(execution.clone(), seen.clone());
        let mut owner = owner(execution, enabled, Arc::new(NoMethod), Arc::new(NoIngress));
        stream.feed(b"authentication failed in unstructured output", |_| {
            panic!("no query")
        });
        if !enabled {
            feed(&mut stream, "state=blocked:kind=auth");
            let forward = stream.feed(b"\x1b]7501;?\x07", |_| panic!("disabled query reply"));
            assert!(forward.is_empty());
            assert!(!tracker.lock().unwrap().reporting());
        }
        seen.drain(&mut owner);
        assert!(owner.snapshot().is_none());
        assert_eq!(
            owner.unavailable_reason(),
            Some(if enabled {
                AuthRecoveryReason::NoStatusSignal
            } else {
                AuthRecoveryReason::ProgramStatusDisabled
            })
        );
    }
    let execution = ExecutionId::new();
    let seen = Arc::new(Observations::default());
    let mut stream = ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
        .with_recovery_observer(execution.clone(), seen.clone());
    let mut owner = owner(execution, true, Arc::new(NoMethod), Arc::new(NoIngress));
    feed(&mut stream, "state=blocked:kind=auth");
    seen.drain(&mut owner);
    owner.advance().await;
    assert_eq!(
        owner.snapshot().unwrap().progress.state,
        AuthRecoveryState::Unsupported
    );
    assert_eq!(
        owner.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::MethodUnqualified)
    );
    assert!(!owner.suspends_blocked_policy());
}

struct InFlightCheck {
    entered: tokio::sync::Notify,
    cancelled: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl AuthRejectionRefresh for InFlightCheck {
    async fn check_for_rejection(
        &self,
        _: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        self.entered.notify_one();
        cancel.cancelled().await;
        self.cancelled.notify_one();
        RejectionCheckResult {
            verification: PostReadVerification::Unchanged,
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: HostCheckResult::NotChecked(AuthRecoveryReason::BindingInvalidated),
        }
    }
}

#[tokio::test]
async fn permission_block_during_pending_check_cancels_before_delivery() {
    let execution = ExecutionId::new();
    let (sink, mut inbox) = RecoveryObservationQueue::bounded(execution.clone(), 1, 8);
    let mut stream = ProgramStatusStream::new(ProgramStatusTracker::shared(), Default::default())
        .with_recovery_observer(execution.clone(), sink);
    let checker = Arc::new(InFlightCheck {
        entered: Default::default(),
        cancelled: Default::default(),
    });
    let mut owner = owner(execution, true, checker.clone(), Arc::new(NoIngress));
    feed(&mut stream, "state=blocked:kind=auth");
    owner.on_observation(inbox.recv().await.unwrap());
    // Exercise the actual cancellation-safe owner loop: advance is polled until
    // checker entry, then dropped when a new raw report is ready.
    tokio::select! {
        biased;
        _ = checker.entered.notified() => {}
        _ = owner.advance() => panic!("checker must still be pending"),
    }
    feed(&mut stream, "state=blocked:kind=permission");
    owner.on_observation(inbox.recv().await.unwrap());
    let deadline = awman_test_support::wait::DeadlineBudget::new(Duration::from_secs(2));
    tokio::time::timeout(deadline.remaining(), checker.cancelled.notified())
        .await
        .unwrap();
    owner.advance().await; // discard the cancelled episode-bound completion
    assert_eq!(
        owner.snapshot().unwrap().progress.state,
        AuthRecoveryState::Failed
    );
    assert_eq!(
        owner.snapshot().unwrap().progress.reason,
        Some(AuthRecoveryReason::PromptNotReady)
    );
    assert!(!owner.suspends_blocked_policy());
    assert!(owner.snapshot().unwrap().progress.outcome.is_none());
}

#[test]
fn replacing_readers_preserves_generation_and_rejects_old_chunks_and_drop() {
    let execution = ExecutionId::new();
    let tracker = ProgramStatusTracker::shared();
    let seen = Arc::new(Observations::default());
    let mut old = ProgramStatusStream::new(tracker.clone(), Default::default())
        .with_recovery_observer(execution.clone(), seen.clone());
    feed(&mut old, "state=blocked:kind=auth");
    let first = tracker.lock().unwrap().recovery_generation().unwrap();
    tracker.lock().unwrap().reset();
    let mut new = ProgramStatusStream::new(tracker.clone(), Default::default())
        .with_recovery_observer(execution, seen.clone());
    let fresh = tracker.lock().unwrap().recovery_generation().unwrap();
    assert!(fresh > first);
    seen.0.lock().unwrap().clear();
    feed(&mut old, "state=blocked:kind=auth");
    drop(old); // cannot invalidate the new reader
    assert!(seen.0.lock().unwrap().is_empty());
    feed(&mut new, "state=blocked:kind=auth");
    let records = seen.0.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].binding.generation, fresh);
}

#[tokio::test]
async fn queue_loss_across_clear_names_old_binding_and_fresh_sink_can_rebind() {
    let execution = ExecutionId::new();
    let tracker = ProgramStatusTracker::shared();
    let (sink, mut inbox) = RecoveryObservationQueue::bounded(execution.clone(), 1, 1);
    let mut stream = ProgramStatusStream::new(tracker.clone(), Default::default())
        .with_recovery_observer(execution.clone(), sink);
    let mut owner = owner(
        execution.clone(),
        true,
        Arc::new(NoMethod),
        Arc::new(NoIngress),
    );
    feed(&mut stream, "state=blocked:kind=auth");
    owner.on_observation(inbox.recv().await.unwrap());
    let old_episode = owner.episode().unwrap().clone();
    feed(&mut stream, "state=clear");
    feed(&mut stream, "state=blocked:kind=auth"); // now source generation 2
    let lost = inbox.recv().await.unwrap();
    assert_eq!(
        lost.binding.generation, 1,
        "loss must invalidate the old owner binding"
    );
    owner.on_observation(lost);
    assert_eq!(
        owner.snapshot().unwrap().progress.state,
        AuthRecoveryState::Cancelled
    );
    let generation = tracker.lock().unwrap().recovery_generation().unwrap();
    assert!(generation > 1);
    let (sink, mut inbox) = RecoveryObservationQueue::bounded(execution.clone(), generation, 4);
    let mut fresh = ProgramStatusStream::new(tracker, Default::default())
        .with_recovery_observer(execution.clone(), sink);
    assert!(owner.rebind(RecoveryOwnerBinding {
        execution_id: execution,
        stream_generation: generation,
        authority_id: old_episode.authority_id,
        workflow_step: None,
    }));
    feed(&mut fresh, "state=blocked:kind=auth");
    owner.on_observation(inbox.recv().await.unwrap());
    assert_eq!(
        owner.snapshot().unwrap().progress.state,
        AuthRecoveryState::Checking
    );
    assert_ne!(owner.episode(), Some(&old_episode));
}
