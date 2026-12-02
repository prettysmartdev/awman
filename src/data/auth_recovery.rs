//! Sanitized live-auth recovery vocabulary. These records describe an episode;
//! they confer no credential or input authority. Layer 2 owns recovery policy.

use serde::{Deserialize, Serialize};

use crate::data::ids::ExecutionId;

pub const DEFAULT_ATTEMPT_BUDGET: u32 = 3;

/// Random owner-issued correlation ID, never a credential hash, account or path.
/// The owner maps it privately to the pinned provider/source/profile/precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CredentialAuthorityId(pub uuid::Uuid);

/// A budget outlives individual episodes and stream generations.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecoveryBudgetKey {
    pub execution_id: ExecutionId,
    pub authority_id: CredentialAuthorityId,
}

/// Numeric correlation only: never the workflow's name or task content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecoveryWorkflowStep {
    pub step_index: usize,
    pub step_attempt: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecoveryEpisodeId {
    /// Distinguishes separate blocks in the same generation.
    pub episode_id: uuid::Uuid,
    pub execution_id: ExecutionId,
    pub stream_generation: u64,
    pub authority_id: CredentialAuthorityId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_step: Option<RecoveryWorkflowStep>,
}

impl RecoveryEpisodeId {
    pub fn budget_key(&self) -> RecoveryBudgetKey {
        RecoveryBudgetKey {
            execution_id: self.execution_id.clone(),
            authority_id: self.authority_id,
        }
    }
}

/// Explicit rejection cause accepted by the refresh API. It requests a bounded
/// check independent of expiry; none of these values authorizes a host ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFailureReason {
    RootAuthBlocked,
    CredentialRejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRecoveryState {
    Checking,
    CredentialDelivered,
    ContinuationDelivered,
    AwaitingUserAuth,
    AutomaticExhausted,
    Unsupported,
    Resumed,
    Failed,
    Cancelled,
}

/// Closed codes only; raw errors, report text and login instructions must not
/// enter the projection. In particular, transient failures are not LoginNeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRecoveryReason {
    LoginNeeded,
    Offline,
    RateLimited,
    LockContended,
    Configuration,
    Unsupported,
    MethodUnqualified,
    HostCheckUnavailable,
    SourceUnreadable,
    CredentialUnchanged,
    RefreshDisabled,
    ProgramStatusDisabled,
    FrozenEnvironment,
    ProviderOwned,
    CallerOwned,
    NoStatusSignal,
    NoAdmissionBoundary,
    InputUnavailable,
    InputControlHeld,
    ManualInputSinceBlock,
    PromptNotReady,
    DeliveryFailed,
    UncertainDelivery,
    AttemptBudgetExhausted,
    BindingInvalidated,
    StreamEnded,
    ExecutionExited,
    UserCancelled,
    RunDeadline,
    LeaseExpired,
}

/// Render using fixed frontend copy. No URLs, device codes or host paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRecoveryNextAction {
    Wait,
    AuthenticateOnOwnerHost,
    AuthenticateInAgent,
    UpdateCallerCredential,
    CheckConfiguration,
    ContinueManually,
    RetryOwnerLocally,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRecoveryOutcome {
    ResumedAutomatically,
    ManualAuthRequired,
    ResumedAfterUserAuth,
}

/// The owner's proposed projection change, not an observation or authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRecoveryProgress {
    pub state: AuthRecoveryState,
    pub attempt_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AuthRecoveryReason>,
    pub next_action: AuthRecoveryNextAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AuthRecoveryOutcome>,
}

/// Revision starts at 1 and increases within an episode. Consumers compare the
/// entire episode identity before revisions. Deserialized records are views,
/// never trusted commands; the owner alone supplies validated evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRecoverySnapshot {
    pub episode: RecoveryEpisodeId,
    pub revision: u64,
    pub attempt_budget: u32,
    #[serde(flatten)]
    pub progress: AuthRecoveryProgress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecoveryProjectionError {
    #[error("invalid recovery attempt count or budget")]
    AttemptCount,
    #[error("recovery outcome does not match its state")]
    Outcome,
    #[error("recovery state requires a reason and an actionable next step")]
    ReasonRequired,
    #[error("recovery revision exhausted")]
    RevisionExhausted,
    #[error("recovery episode is already terminal")]
    Terminal,
}

impl AuthRecoverySnapshot {
    /// Applies representation invariants only. Method ordering, evidence,
    /// eligibility and budget resets remain the execution owner's decisions.
    pub fn new(
        episode: RecoveryEpisodeId,
        attempt_budget: u32,
        progress: AuthRecoveryProgress,
    ) -> Result<Self, RecoveryProjectionError> {
        validate_progress(&progress, attempt_budget)?;
        Ok(Self {
            episode,
            revision: 1,
            attempt_budget,
            progress,
        })
    }

    pub fn advance(
        &mut self,
        progress: AuthRecoveryProgress,
    ) -> Result<(), RecoveryProjectionError> {
        if matches!(
            self.progress.state,
            AuthRecoveryState::Resumed | AuthRecoveryState::Cancelled
        ) {
            return Err(RecoveryProjectionError::Terminal);
        }
        validate_progress(&progress, self.attempt_budget)?;
        if progress.attempt_count < self.progress.attempt_count {
            return Err(RecoveryProjectionError::AttemptCount);
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(RecoveryProjectionError::RevisionExhausted)?;
        self.progress = progress;
        self.revision = revision;
        Ok(())
    }
}

fn validate_progress(
    progress: &AuthRecoveryProgress,
    budget: u32,
) -> Result<(), RecoveryProjectionError> {
    if budget == 0 || progress.attempt_count > budget {
        return Err(RecoveryProjectionError::AttemptCount);
    }
    if matches!(
        progress.state,
        AuthRecoveryState::AwaitingUserAuth
            | AuthRecoveryState::AutomaticExhausted
            | AuthRecoveryState::Unsupported
            | AuthRecoveryState::Failed
            | AuthRecoveryState::Cancelled
    ) && progress.reason.is_none()
    {
        return Err(RecoveryProjectionError::ReasonRequired);
    }
    if progress.state == AuthRecoveryState::AwaitingUserAuth
        && matches!(
            progress.next_action,
            AuthRecoveryNextAction::Wait | AuthRecoveryNextAction::None
        )
    {
        return Err(RecoveryProjectionError::ReasonRequired);
    }
    let valid_outcome = match progress.state {
        AuthRecoveryState::Resumed => matches!(
            progress.outcome,
            Some(
                AuthRecoveryOutcome::ResumedAutomatically
                    | AuthRecoveryOutcome::ResumedAfterUserAuth
            )
        ),
        AuthRecoveryState::AwaitingUserAuth => {
            progress.outcome == Some(AuthRecoveryOutcome::ManualAuthRequired)
                && progress.reason == Some(AuthRecoveryReason::LoginNeeded)
        }
        _ => progress.outcome.is_none(),
    };
    if !valid_outcome {
        return Err(RecoveryProjectionError::Outcome);
    }
    Ok(())
}

/// Fixed copy shared by CLI, TUI and remote event renderers.
pub fn recovery_status_text(snapshot: &AuthRecoverySnapshot) -> String {
    let state = match snapshot.progress.state {
        AuthRecoveryState::Checking => "checking credentials",
        AuthRecoveryState::CredentialDelivered => "credential delivered; waiting for the agent",
        AuthRecoveryState::ContinuationDelivered => "continuation delivered; waiting for the agent",
        AuthRecoveryState::AwaitingUserAuth => "waiting for login",
        AuthRecoveryState::AutomaticExhausted => "automatic attempts exhausted",
        AuthRecoveryState::Unsupported => "unsupported",
        AuthRecoveryState::Resumed => "resumed",
        AuthRecoveryState::Failed => "failed",
        AuthRecoveryState::Cancelled => "ended",
    };
    let action = match snapshot.progress.next_action {
        AuthRecoveryNextAction::AuthenticateOnOwnerHost => "; log in on the execution owner's host",
        AuthRecoveryNextAction::AuthenticateInAgent => "; log in through the live agent",
        AuthRecoveryNextAction::UpdateCallerCredential => "; update the caller credential",
        AuthRecoveryNextAction::CheckConfiguration => "; check configuration",
        AuthRecoveryNextAction::ContinueManually => "; continue manually when ready",
        AuthRecoveryNextAction::RetryOwnerLocally => "; retry locally at the execution owner",
        _ => "",
    };
    format!(
        "Auth recovery: {state} ({}/{}){}{}",
        snapshot.progress.attempt_count,
        snapshot.attempt_budget,
        snapshot
            .progress
            .reason
            .map(|r| format!("; {r:?}"))
            .unwrap_or_default(),
        action
    )
}

#[cfg(test)]
mod tests;
