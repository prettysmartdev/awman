//! Execution-local recovery policy. Observation and async completions are
//! serialized by the owner; no task, process or prompt replay exists here.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::AuthRecoveryCoordinator;
use crate::data::auth_recovery::*;
use crate::data::automation_observation::{
    BlockedReason, Observation, ObservationKind, ObservationSource,
};
use crate::data::config::AuthRefreshSettings;
use crate::data::ids::ExecutionId;
use crate::engine::agent_runtime::auth_recovery::{
    AuthRecoveryAdapter, RecoveryContinuationRequest, RecoveryContinuationResult,
    RecoveryDeliveryRequest,
};
use crate::engine::credential_refresh::rejection::*;

/// Established privately by the executing owner, never from report fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOwnerBinding {
    pub execution_id: ExecutionId,
    pub stream_generation: u64,
    pub authority_id: CredentialAuthorityId,
    pub workflow_step: Option<RecoveryWorkflowStep>,
}

#[derive(Debug, Clone, Copy)]
enum Operation {
    Read {
        observe_only: bool,
    },
    Refresh,
    Deliver(CheckedCredential),
    Continue(CheckedCredential),
    /// Ingress-only retry of a definitely refused continuation. Debited at
    /// dispatch; never a reread, host check or redelivery.
    RetryContinue(CheckedCredential),
}

enum Completion {
    Check(RejectionCheckResult),
    Delivery(CheckedCredential, RecoveryDeliveryResult),
    Continuation(RecoveryContinuationResult),
}

struct Pending {
    episode: RecoveryEpisodeId,
    operation: Operation,
    cancel: CancellationToken,
    task: JoinHandle<Completion>,
}

/// One coordinator per live execution. Keep this value across stream rebinds:
/// the execution/authority budget and uncertain-write ledger must survive them.
/// `advance` is cancellation-safe and can be selected beside the raw inbox.
pub struct RecoveryCoordinator {
    binding: RecoveryOwnerBinding,
    valid: bool,
    refresh: AuthRefreshSettings,
    status_enabled: bool,
    checker: Arc<dyn AuthRejectionRefresh>,
    adapter: Arc<dyn AuthRecoveryAdapter>,
    snapshot: Option<AuthRecoverySnapshot>,
    attempts: u32,
    sequence: u64,
    blocked_sequence: u64,
    root_auth: bool,
    descendant_veto: bool,
    user_authenticated: bool,
    login_action: AuthRecoveryNextAction,
    continuation_used: bool,
    uncertain_generations: HashSet<u64>,
    usable: Option<CheckedCredential>,
    consumed: Option<CheckedCredential>,
    consumed_after: u64,
    unsupported_reason: Option<AuthRecoveryReason>,
    work_sequence: Option<u64>,
    /// Root working/done seen since the current block: a later root auth
    /// block is a new block with its own input boundary and continuation.
    root_worked: bool,
    cancel: CancellationToken,
    execution_cancel: CancellationToken,
    next: Option<Operation>,
    due: Instant,
    pending: Option<Pending>,
}

impl RecoveryCoordinator {
    pub fn new(
        binding: RecoveryOwnerBinding,
        refresh: AuthRefreshSettings,
        program_status_enabled: bool,
        checker: Arc<dyn AuthRejectionRefresh>,
        adapter: Arc<dyn AuthRecoveryAdapter>,
    ) -> Self {
        let valid = binding.stream_generation > 0 && !binding.authority_id.0.is_nil();
        Self {
            binding,
            valid,
            refresh,
            status_enabled: program_status_enabled,
            checker,
            adapter,
            snapshot: None,
            attempts: 0,
            sequence: 0,
            blocked_sequence: 0,
            root_auth: false,
            descendant_veto: false,
            user_authenticated: false,
            continuation_used: false,
            login_action: AuthRecoveryNextAction::ContinueManually,
            uncertain_generations: HashSet::new(),
            usable: None,
            consumed: None,
            consumed_after: 0,
            unsupported_reason: None,
            work_sequence: None,
            root_worked: false,
            cancel: CancellationToken::new(),
            execution_cancel: CancellationToken::new(),
            next: None,
            due: Instant::now(),
            pending: None,
        }
    }

    /// A live owner binds cancellation before observing any agent output.
    /// Episode children cannot outlive execution/context cancellation, even
    /// while final queued observations are being drained for classification.
    pub fn with_execution_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.execution_cancel = cancel;
        self.cancel = self.execution_cancel.child_token();
        self
    }

    /// Capability reporting without fabricating an auth episode from silence.
    pub fn unavailable_reason(&self) -> Option<AuthRecoveryReason> {
        if !self.status_enabled {
            Some(AuthRecoveryReason::ProgramStatusDisabled)
        } else if !self.refresh.enabled {
            Some(AuthRecoveryReason::RefreshDisabled)
        } else if let Some(reason) = self.unsupported_reason {
            Some(reason)
        } else if self.refresh.attempt_budget == 0 {
            Some(AuthRecoveryReason::Configuration)
        } else if !self.valid {
            Some(AuthRecoveryReason::BindingInvalidated)
        } else if self.snapshot.is_none() {
            Some(AuthRecoveryReason::NoStatusSignal)
        } else {
            None
        }
    }

    /// Caller must have independently established the new owned source stream.
    /// Rebinding cannot select a different execution or credential authority.
    pub fn rebind(&mut self, binding: RecoveryOwnerBinding) -> bool {
        if binding.execution_id != self.binding.execution_id
            || binding.authority_id != self.binding.authority_id
            || binding.stream_generation <= self.binding.stream_generation
        {
            return false;
        }
        self.cancel(AuthRecoveryReason::BindingInvalidated);
        self.binding = binding;
        self.valid = true;
        self.snapshot = None;
        self.root_auth = false;
        self.descendant_veto = false;
        self.usable = None;
        self.consumed = None;
        self.work_sequence = None;
        self.root_worked = false;
        true
    }

    /// Only the owner may call after independently proving external credential
    /// change (not this checker's own refresh/delivery). No wire/OSC retry API.
    pub fn external_credential_changed(&mut self) {
        if !self.valid {
            return;
        }
        self.reset_budget();
    }

    /// Independent owner evidence of a human auth intervention. An external
    /// rotation may be automatic, so source change alone must not call this.
    pub fn record_user_authentication(&mut self, episode: &RecoveryEpisodeId) -> bool {
        if !self.valid || self.episode() != Some(episode) || self.terminal() {
            return false;
        }
        self.user_authenticated = true;
        true
    }

    /// Origin validation belongs to the local owner, never a viewer or agent.
    pub fn retry_owner_locally(&mut self) {
        self.reset_budget();
    }

    /// The owner knows whether this pinned source is on the host, inside the
    /// agent, or caller-managed. A bare LoginNeeded result cannot select it.
    pub fn set_login_action(&mut self, action: AuthRecoveryNextAction) -> bool {
        if !matches!(
            action,
            AuthRecoveryNextAction::AuthenticateOnOwnerHost
                | AuthRecoveryNextAction::AuthenticateInAgent
                | AuthRecoveryNextAction::UpdateCallerCredential
                | AuthRecoveryNextAction::ContinueManually
        ) {
            return false;
        }
        self.login_action = action;
        true
    }

    fn reset_budget(&mut self) {
        if !self.valid {
            return;
        }
        let continue_used = self.continuation_used;
        let active_episode = self.snapshot.is_some() && !self.terminal();
        self.cancel_operations();
        self.attempts = 0;
        if active_episode {
            self.open_episode();
            // A retry is not a fresh right to write on the same recovered block.
            self.continuation_used = continue_used;
            if !self.root_auth && self.automatic_enabled() {
                // Work may have self-resumed before an external change was
                // observed. Only a cheap check is allowed without a root block.
                self.next = Some(Operation::Read { observe_only: true });
            }
        }
    }

    fn automatic_enabled(&self) -> bool {
        !self.execution_cancel.is_cancelled()
            && self.status_enabled
            && self.refresh.enabled
            && self.refresh.attempt_budget > 0
    }

    /// Private evidence ingress for a qualified native consumption mechanism.
    /// A changed source or successful file write alone must never call this.
    /// The exact episode and the current authenticated version must match.
    pub fn record_credential_consumed(
        &mut self,
        episode: &RecoveryEpisodeId,
        credential: CheckedCredential,
    ) -> bool {
        if !self.valid || self.episode() != Some(episode) || self.usable != Some(credential) {
            return false;
        }
        self.consumed = Some(credential);
        self.consumed_after = self.sequence;
        self.maybe_resumed();
        true
    }

    /// Generic stuck policy pauses only while an active auth recovery or an
    /// evidenced login wait exists. The owner still enforces its own deadline.
    pub fn suspends_blocked_policy(&self) -> bool {
        // Active means an operation is in flight or scheduled. A delivered or
        // suppressed step with nothing left to do must not pause generic
        // policy indefinitely while the root stays blocked.
        let active = self.pending.is_some() || self.next.is_some();
        self.valid
            && !self.execution_cancel.is_cancelled()
            && self.root_auth
            && !self.descendant_veto
            && self
                .snapshot
                .as_ref()
                .is_some_and(|s| match s.progress.state {
                    AuthRecoveryState::AwaitingUserAuth => true,
                    AuthRecoveryState::Checking
                    | AuthRecoveryState::CredentialDelivered
                    | AuthRecoveryState::ContinuationDelivered => active,
                    _ => false,
                })
    }

    fn project(&mut self, state: AuthRecoveryState, reason: Option<AuthRecoveryReason>) {
        let next_action = match state {
            AuthRecoveryState::AwaitingUserAuth => self.login_action,
            AuthRecoveryState::AutomaticExhausted => AuthRecoveryNextAction::ContinueManually,
            AuthRecoveryState::Unsupported | AuthRecoveryState::Failed => {
                if reason == Some(AuthRecoveryReason::Configuration) {
                    AuthRecoveryNextAction::CheckConfiguration
                } else {
                    AuthRecoveryNextAction::ContinueManually
                }
            }
            AuthRecoveryState::Resumed | AuthRecoveryState::Cancelled => {
                AuthRecoveryNextAction::None
            }
            _ => AuthRecoveryNextAction::Wait,
        };
        let outcome = match state {
            AuthRecoveryState::AwaitingUserAuth => Some(AuthRecoveryOutcome::ManualAuthRequired),
            AuthRecoveryState::Resumed => Some(if self.user_authenticated {
                AuthRecoveryOutcome::ResumedAfterUserAuth
            } else {
                AuthRecoveryOutcome::ResumedAutomatically
            }),
            _ => None,
        };
        let progress = AuthRecoveryProgress {
            state,
            attempt_count: self.attempts,
            reason,
            next_action,
            outcome,
        };
        if let Some(snapshot) = &mut self.snapshot {
            if snapshot.progress != progress {
                // Counts are monotone and terminal projections are immutable.
                if snapshot.advance(progress).is_err() {
                    self.valid = false;
                    self.cancel.cancel();
                }
            }
        }
    }

    fn open_episode(&mut self) {
        self.cancel = self.execution_cancel.child_token();
        self.usable = None;
        self.consumed = None;
        self.work_sequence = None;
        self.root_worked = false;
        self.continuation_used = false;
        let episode = RecoveryEpisodeId {
            episode_id: uuid::Uuid::new_v4(),
            execution_id: self.binding.execution_id.clone(),
            stream_generation: self.binding.stream_generation,
            authority_id: self.binding.authority_id,
            workflow_step: self.binding.workflow_step,
        };
        let budget = self.refresh.attempt_budget.max(1);
        self.snapshot = AuthRecoverySnapshot::new(
            episode,
            budget,
            AuthRecoveryProgress {
                state: AuthRecoveryState::Checking,
                attempt_count: self.attempts,
                reason: None,
                next_action: AuthRecoveryNextAction::Wait,
                outcome: None,
            },
        )
        .ok();
        if !self.refresh.enabled {
            self.project(
                AuthRecoveryState::Unsupported,
                Some(AuthRecoveryReason::RefreshDisabled),
            );
        } else if let Some(reason) = self.unsupported_reason {
            self.project(AuthRecoveryState::Unsupported, Some(reason));
        } else if self.refresh.attempt_budget == 0 {
            self.project(
                AuthRecoveryState::Unsupported,
                Some(AuthRecoveryReason::Configuration),
            );
        } else {
            self.next = Some(Operation::Read {
                observe_only: self.attempts >= budget,
            });
            self.due = Instant::now();
            if self.attempts >= budget {
                self.project(
                    AuthRecoveryState::AutomaticExhausted,
                    Some(AuthRecoveryReason::AttemptBudgetExhausted),
                );
            }
        }
    }

    fn cancel_operations(&mut self) {
        self.cancel.cancel();
        if let Some(pending) = &self.pending {
            pending.cancel.cancel();
        }
        self.next = None;
    }

    fn terminal(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| {
            matches!(
                s.progress.state,
                AuthRecoveryState::Cancelled | AuthRecoveryState::Resumed
            )
        })
    }

    /// A permission/question block or descendant veto interrupts active work
    /// only. Evidenced login waits, exhaustion and unsupported remediation are
    /// kept rather than relabelled as a transient prompt failure.
    fn interrupt_active(&mut self) {
        if self.snapshot.as_ref().is_some_and(|s| {
            matches!(
                s.progress.state,
                AuthRecoveryState::Checking
                    | AuthRecoveryState::CredentialDelivered
                    | AuthRecoveryState::ContinuationDelivered
            )
        }) {
            self.project(
                AuthRecoveryState::Failed,
                Some(AuthRecoveryReason::PromptNotReady),
            );
        }
    }

    /// Delivery/ingress ports are not login evidence: only the checker's
    /// source verification may establish an `awaiting_user_auth` wait.
    fn port_reason(reason: AuthRecoveryReason, fallback: AuthRecoveryReason) -> AuthRecoveryReason {
        if reason == AuthRecoveryReason::LoginNeeded {
            fallback
        } else {
            reason
        }
    }

    /// A definite ingress refusal after a verified, delivered credential. No
    /// reread, host check or redelivery follows: only a bounded, debited
    /// continuation retry for refusals that can clear on their own.
    fn continuation_refused(&mut self, operation: Operation, reason: AuthRecoveryReason) {
        use AuthRecoveryReason as R;
        let reason = Self::port_reason(reason, R::PromptNotReady);
        if reason == R::ManualInputSinceBlock {
            // The human has acted on this block; automation stops here.
            self.project(AuthRecoveryState::Failed, Some(reason));
            self.next = None;
            return;
        }
        self.finish_attempt(reason);
        let state = self.snapshot.as_ref().map(|s| s.progress.state);
        self.next = match (state, operation) {
            (Some(AuthRecoveryState::Failed), Operation::Continue(credential))
            | (Some(AuthRecoveryState::Failed), Operation::RetryContinue(credential)) => {
                Some(Operation::RetryContinue(credential))
            }
            (Some(AuthRecoveryState::Unsupported), _) => None,
            _ => Some(Operation::Read { observe_only: true }),
        };
    }

    fn maybe_resumed(&mut self) {
        if self.valid
            && !self.terminal()
            && !self.descendant_veto
            && self.usable.is_some()
            && self.usable == self.consumed
            && self
                .work_sequence
                .is_some_and(|s| s > self.blocked_sequence && s > self.consumed_after)
        {
            self.cancel_operations();
            self.project(AuthRecoveryState::Resumed, None);
        }
    }

    fn delay(&self) -> Duration {
        // Also bound a misconfigured tiny/huge tick. No wall-clock injection in
        // production or component APIs; unit tests can set the internal due time.
        self.refresh
            .tick
            .clamp(Duration::from_secs(5), Duration::from_secs(60))
    }

    fn finish_attempt(&mut self, reason: AuthRecoveryReason) {
        use AuthRecoveryReason as R;
        let state = if reason == R::LoginNeeded {
            AuthRecoveryState::AwaitingUserAuth
        } else if matches!(
            reason,
            R::Unsupported
                | R::MethodUnqualified
                | R::HostCheckUnavailable
                | R::FrozenEnvironment
                | R::ProviderOwned
                | R::CallerOwned
                | R::NoAdmissionBoundary
                | R::InputUnavailable
                | R::RefreshDisabled
                | R::Configuration
        ) {
            AuthRecoveryState::Unsupported
        } else if self.attempts >= self.refresh.attempt_budget {
            AuthRecoveryState::AutomaticExhausted
        } else {
            AuthRecoveryState::Failed
        };
        if state == AuthRecoveryState::Unsupported {
            self.unsupported_reason = Some(reason);
        }
        self.project(state, Some(reason));
        self.due = Instant::now() + self.delay();
        self.next = Some(Operation::Read {
            observe_only: matches!(
                state,
                AuthRecoveryState::AutomaticExhausted
                    | AuthRecoveryState::Unsupported
                    | AuthRecoveryState::AwaitingUserAuth
            ),
        });
    }

    fn credential(&mut self, result: RejectionCheckResult, operation: Operation) {
        let observe_only = matches!(operation, Operation::Read { observe_only: true });
        if observe_only
            && result.host_check == HostCheckResult::SourceChangedExternally
            && matches!(result.verification, PostReadVerification::Changed(_))
            && self.root_auth
        {
            self.reset_budget();
        }
        match result.verification {
            PostReadVerification::Changed(credential)
            | PostReadVerification::Usable(credential) => {
                if credential.authority_id != self.binding.authority_id || credential.revision == 0
                {
                    self.cancel(AuthRecoveryReason::BindingInvalidated);
                    return;
                }
                if matches!(result.verification, PostReadVerification::Usable(_)) {
                    self.usable = Some(credential);
                } else {
                    self.usable = None;
                    self.consumed = None;
                }
                // Our own checker's change never resets the budget. A provider
                // that becomes usable while watched can use the remaining
                // budget for delivery, without acquiring host-ping permission.
                if observe_only
                    && (self.attempts >= self.refresh.attempt_budget
                        || !self.root_auth
                        || self.continuation_used
                        || self
                            .uncertain_generations
                            .contains(&self.binding.stream_generation))
                {
                    self.next = Some(Operation::Read { observe_only: true });
                    self.due = Instant::now() + self.delay();
                    return;
                }
                if observe_only {
                    self.attempts += 1; // debit before authorized delivery
                    self.project(AuthRecoveryState::Checking, None);
                }
                match result.delivery {
                    RecoveryDeliveryResult::Delivered => self.delivered(credential),
                    RecoveryDeliveryResult::NotAttempted => {
                        self.next = Some(Operation::Deliver(credential));
                    }
                    RecoveryDeliveryResult::Unavailable(reason) => self.finish_attempt(
                        Self::port_reason(reason, AuthRecoveryReason::DeliveryFailed),
                    ),
                    RecoveryDeliveryResult::Uncertain => {
                        self.finish_attempt(AuthRecoveryReason::UncertainDelivery)
                    }
                }
            }
            PostReadVerification::Unchanged => {
                if matches!(
                    operation,
                    Operation::Read {
                        observe_only: false
                    }
                ) {
                    self.next = Some(Operation::Refresh);
                } else if observe_only {
                    self.next = Some(Operation::Read { observe_only: true });
                    self.due = Instant::now() + self.delay();
                } else {
                    let reason = match result.host_check {
                        HostCheckResult::NotChecked(reason) => reason,
                        HostCheckResult::Checked | HostCheckResult::SourceChangedExternally => {
                            AuthRecoveryReason::CredentialUnchanged
                        }
                    };
                    self.finish_attempt(reason);
                }
            }
            PostReadVerification::Unavailable(reason) => {
                // Only the checker can establish repairability and eligibility.
                // A failed low-cost pre-read still permits its bounded check.
                if matches!(
                    operation,
                    Operation::Read {
                        observe_only: false
                    }
                ) && matches!(
                    reason,
                    AuthRecoveryReason::SourceUnreadable | AuthRecoveryReason::CredentialUnchanged
                ) {
                    self.next = Some(Operation::Refresh);
                } else if observe_only && reason == AuthRecoveryReason::LoginNeeded {
                    self.finish_attempt(reason);
                } else if observe_only {
                    // Keep exhausted/login projections; do not invent success.
                    self.next = Some(Operation::Read { observe_only: true });
                    self.due = Instant::now() + self.delay();
                } else {
                    self.finish_attempt(reason);
                }
            }
        }
    }

    fn delivered(&mut self, credential: CheckedCredential) {
        self.project(AuthRecoveryState::CredentialDelivered, None);
        if self
            .uncertain_generations
            .contains(&self.binding.stream_generation)
        {
            self.project(
                AuthRecoveryState::Failed,
                Some(AuthRecoveryReason::UncertainDelivery),
            );
            self.next = None;
        } else if self.usable != Some(credential) {
            // Changed is not authenticated. Leave the process to self-reload;
            // a later bounded read may establish authenticated usability.
            self.finish_attempt(AuthRecoveryReason::CredentialUnchanged);
        } else if self.continuation_used {
            self.next = None;
        } else {
            self.next = Some(Operation::Continue(credential));
        }
    }

    fn apply_completion(&mut self, operation: Operation, completion: Completion) {
        match completion {
            Completion::Check(result) => self.credential(result, operation),
            Completion::Delivery(credential, RecoveryDeliveryResult::Delivered) => {
                self.delivered(credential)
            }
            Completion::Delivery(_, RecoveryDeliveryResult::Unavailable(reason)) => self
                .finish_attempt(Self::port_reason(
                    reason,
                    AuthRecoveryReason::DeliveryFailed,
                )),
            Completion::Delivery(_, RecoveryDeliveryResult::Uncertain) => {
                self.finish_attempt(AuthRecoveryReason::UncertainDelivery)
            }
            Completion::Delivery(_, RecoveryDeliveryResult::NotAttempted) => {
                self.finish_attempt(AuthRecoveryReason::DeliveryFailed)
            }
            Completion::Continuation(RecoveryContinuationResult::Delivered) => {
                self.project(AuthRecoveryState::ContinuationDelivered, None);
                self.next = None;
            }
            Completion::Continuation(RecoveryContinuationResult::AlreadyResumed) => {
                // Suppress further writes, but this advisory is not resumption.
                self.next = None;
            }
            Completion::Continuation(RecoveryContinuationResult::Unavailable(reason)) => {
                self.continuation_used = false; // definitive refusal before ingress
                self.continuation_refused(operation, reason);
            }
            Completion::Continuation(RecoveryContinuationResult::Uncertain) => {
                self.uncertain_generations
                    .insert(self.binding.stream_generation);
                self.finish_attempt(AuthRecoveryReason::UncertainDelivery);
                self.next = Some(Operation::Read { observe_only: true });
            }
        }
        self.maybe_resumed();
    }

    /// Drive one episode-bound completion. Owners select this future alongside
    /// the raw inbox, cancellation, run deadline and worker lease. Dropping this
    /// future leaves the running operation and identity intact for the next poll.
    pub async fn advance(&mut self) {
        if self.pending.is_none() {
            let Some(operation) = self.next else {
                std::future::pending::<()>().await;
                return;
            };
            tokio::time::sleep_until(self.due.into()).await;
            if !self.valid
                || (!self.root_auth && !matches!(operation, Operation::Read { observe_only: true }))
                || self.terminal()
                || !self.automatic_enabled()
            {
                self.next = None;
                return;
            }
            self.next = None;
            let retry_continue = matches!(operation, Operation::RetryContinue(_));
            let operation = match operation {
                Operation::RetryContinue(credential) => Operation::Continue(credential),
                other => other,
            };
            if retry_continue && self.continuation_blocked() {
                return;
            }
            if retry_continue
                || matches!(
                    operation,
                    Operation::Read {
                        observe_only: false
                    }
                )
            {
                if self.attempts >= self.refresh.attempt_budget {
                    self.finish_attempt(AuthRecoveryReason::AttemptBudgetExhausted);
                    return;
                }
                self.attempts += 1; // debit before any recovery dispatch
                self.project(AuthRecoveryState::Checking, None);
            }
            let Some(episode) = self.episode().cloned() else {
                return;
            };
            let checker = self.checker.clone();
            let adapter = self.adapter.clone();
            let cancel = self.cancel.child_token();
            let task_cancel = cancel.clone();
            let task_episode = episode.clone();
            let blocked_sequence = self.blocked_sequence;
            if matches!(operation, Operation::Continue(_)) {
                if self.continuation_blocked() {
                    return;
                }
                // Reserve before dispatch. A panic or uncertain completion can
                // never grant a second write. Adapter revalidates at ingress.
                self.continuation_used = true;
            }
            let task = tokio::spawn(async move {
                match operation {
                    Operation::Read { .. } | Operation::Refresh => Completion::Check(
                        checker
                            .check_for_rejection(
                                RejectionCheckRequest {
                                    episode: task_episode,
                                    reason: AuthFailureReason::RootAuthBlocked,
                                    mode: if matches!(operation, Operation::Refresh) {
                                        RejectionCheckMode::RefreshIfNeeded
                                    } else {
                                        RejectionCheckMode::RereadOnly
                                    },
                                },
                                &task_cancel,
                            )
                            .await,
                    ),
                    Operation::Deliver(credential) => Completion::Delivery(
                        credential,
                        adapter
                            .deliver(
                                RecoveryDeliveryRequest {
                                    episode: task_episode,
                                    credential,
                                },
                                &task_cancel,
                            )
                            .await,
                    ),
                    Operation::Continue(credential) | Operation::RetryContinue(credential) => {
                        Completion::Continuation(
                            adapter
                                .continue_task(
                                    RecoveryContinuationRequest {
                                        episode: task_episode,
                                        credential,
                                        blocked_sequence,
                                    },
                                    &task_cancel,
                                )
                                .await,
                        )
                    }
                }
            });
            self.pending = Some(Pending {
                episode,
                operation,
                cancel,
                task,
            });
        }
        let result = (&mut self.pending.as_mut().expect("pending dispatch").task).await;
        let pending = self.pending.take().expect("completed dispatch");
        // Uncertain writes fence the generation even if the episode was just
        // cancelled/replaced. Completions otherwise never mutate a new episode.
        if matches!(pending.operation, Operation::Continue(_))
            && (result.is_err()
                || matches!(
                    &result,
                    Ok(Completion::Continuation(
                        RecoveryContinuationResult::Uncertain
                    ))
                ))
        {
            self.uncertain_generations
                .insert(pending.episode.stream_generation);
        }
        if pending.cancel.is_cancelled() || !self.valid || self.episode() != Some(&pending.episode)
        {
            return;
        }
        match result {
            Ok(completion) => self.apply_completion(pending.operation, completion),
            Err(_) => {
                self.finish_attempt(AuthRecoveryReason::UncertainDelivery);
                if matches!(pending.operation, Operation::Continue(_)) {
                    // A possible write is fenced like Uncertain: watch only.
                    self.next = Some(Operation::Read { observe_only: true });
                }
            }
        }
    }

    fn continuation_blocked(&self) -> bool {
        self.continuation_used
            || self.descendant_veto
            || self
                .uncertain_generations
                .contains(&self.binding.stream_generation)
    }
}

impl AuthRecoveryCoordinator for RecoveryCoordinator {
    fn on_observation(&mut self, observation: Observation) {
        let binding = &observation.binding;
        if !self.status_enabled
            || !self.valid
            || binding.execution_id != self.binding.execution_id
            || binding.source != ObservationSource::Osc7501
            || binding.generation != self.binding.stream_generation
            || binding.sequence <= self.sequence
        {
            return;
        }
        self.sequence = binding.sequence;
        match observation.kind {
            ObservationKind::OscInvalidated { ref reason } if reason.contains("ended") => {
                self.cancel(AuthRecoveryReason::StreamEnded)
            }
            ObservationKind::OscInvalidated { .. }
            | ObservationKind::SourceLost { .. }
            | ObservationKind::ProtocolFailure { .. } => {
                self.cancel(AuthRecoveryReason::BindingInvalidated)
            }
            ObservationKind::Blocked(BlockedReason::Auth) => {
                // Root work after the block ends that block, even without
                // qualified consumption evidence. A later block is new: it
                // gets its own input boundary and at most one continuation,
                // while the execution/authority budget carries over.
                let worked = std::mem::take(&mut self.root_worked);
                self.work_sequence = None;
                let was_auth = self.root_auth;
                self.root_auth = true;
                if self.snapshot.is_none() || self.terminal() || worked {
                    let reopened = self.snapshot.is_some() && !self.terminal();
                    if self.terminal() || worked {
                        self.user_authenticated = false;
                    }
                    self.cancel_operations();
                    self.blocked_sequence = binding.sequence;
                    self.open_episode();
                    if reopened && self.attempts > 0 && self.next.is_some() {
                        self.due = Instant::now() + self.delay(); // bounded backoff
                    }
                } else if (self.cancel.is_cancelled() || !was_auth) && self.automatic_enabled() {
                    self.cancel = self.execution_cancel.child_token();
                    self.next = Some(Operation::Read {
                        observe_only: self.attempts >= self.refresh.attempt_budget,
                    });
                    self.due = Instant::now() + self.delay();
                }
            }
            ObservationKind::Blocked(BlockedReason::Permission | BlockedReason::Input) => {
                self.root_auth = false;
                self.work_sequence = None;
                self.cancel_operations();
                self.interrupt_active();
            }
            ObservationKind::OscDescendantVeto(veto) => {
                self.descendant_veto = veto;
                self.work_sequence = None;
                if veto {
                    // Preserve cheap observation but stop any pending ingress.
                    self.cancel_operations();
                    self.interrupt_active();
                } else if self.root_auth && self.cancel.is_cancelled() && self.automatic_enabled() {
                    self.cancel = self.execution_cancel.child_token();
                    self.next = Some(Operation::Read {
                        observe_only: self.attempts >= self.refresh.attempt_budget,
                    });
                    self.due = Instant::now() + self.delay();
                }
            }
            ObservationKind::OscWorking | ObservationKind::OscDone => {
                self.root_auth = false;
                self.root_worked = true;
                self.work_sequence = (!self.descendant_veto).then_some(binding.sequence);
                self.cancel_operations(); // self-resumption suppresses input
                self.maybe_resumed();
                if !self.terminal() && self.snapshot.is_some() {
                    // OSC work retires the wait but cannot qualify native
                    // consumption or claim automatic/user-assisted resumption.
                    self.project(
                        AuthRecoveryState::Failed,
                        Some(AuthRecoveryReason::MethodUnqualified),
                    );
                }
            }
            ObservationKind::OscIdle | ObservationKind::OscError => {
                self.root_auth = false;
                self.work_sequence = None;
                self.cancel_operations();
                if !self.terminal() && self.snapshot.is_some() {
                    self.project(
                        AuthRecoveryState::Failed,
                        Some(AuthRecoveryReason::PromptNotReady),
                    );
                }
            }
            _ => {}
        }
    }

    fn cancel(&mut self, reason: AuthRecoveryReason) {
        self.cancel_operations();
        if !self.terminal() {
            self.project(AuthRecoveryState::Cancelled, Some(reason));
        }
        self.valid = false;
        self.root_auth = false;
    }
    fn snapshot(&self) -> Option<&AuthRecoverySnapshot> {
        self.snapshot.as_ref()
    }
    fn episode(&self) -> Option<&RecoveryEpisodeId> {
        self.snapshot.as_ref().map(|s| &s.episode)
    }
}

impl Drop for RecoveryCoordinator {
    fn drop(&mut self) {
        self.cancel_operations();
    }
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
