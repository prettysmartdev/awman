//! Recovery observation and transport seams (Layer 1). Policy and the
//! execution-owned coordinator live in `command::automation::auth_recovery`.

use crate::data::auth_recovery::{AuthRecoveryReason, RecoveryEpisodeId};
use crate::data::automation_observation::Observation;
use crate::engine::credential_refresh::rejection::{CheckedCredential, RecoveryDeliveryResult};
use tokio_util::sync::CancellationToken;

pub const AUTH_RECOVERY_CONTINUATION: &str =
    "Authentication has been refreshed. Continue the current task from where you stopped.";

/// Receives every bound OscLifecycle observation in receive order, before
/// display debounce. Callbacks enqueue only; never perform refresh under an
/// I/O/tracker lock. Loss/overflow must invalidate, never silently drop evidence.
pub trait RecoveryObservationSink: Send + Sync {
    fn observe(&self, observation: Observation);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryDeliveryRequest {
    pub episode: RecoveryEpisodeId,
    pub credential: CheckedCredential,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryContinuationRequest {
    pub episode: RecoveryEpisodeId,
    pub credential: CheckedCredential,
    /// Host receive clock at the original root auth block.
    pub blocked_sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryContinuationResult {
    Delivered,
    AlreadyResumed,
    Unavailable(AuthRecoveryReason),
    /// Recorded across episodes in this generation; never retry this write.
    Uncertain,
}

/// The delivery step implements this port using the existing admission lock
/// and writer ingress. No arbitrary prompt argument or fresh-agent fallback.
/// Plain/ungated executions must return NoAdmissionBoundary for continuation.
#[async_trait::async_trait]
pub trait AuthRecoveryAdapter: Send + Sync {
    async fn deliver(
        &self,
        request: RecoveryDeliveryRequest,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult;

    async fn continue_task(
        &self,
        request: RecoveryContinuationRequest,
        cancel: &CancellationToken,
    ) -> RecoveryContinuationResult;
}
