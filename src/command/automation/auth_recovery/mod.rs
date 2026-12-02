//! Execution-owned auth recovery policy (Layer 2).
//!
//! The observation-coordinator step implements `coordinator.rs` behind this
//! shared interface. Engine modules provide only observation/transport seams.

use crate::data::auth_recovery::{AuthRecoverySnapshot, RecoveryEpisodeId};
use crate::data::automation_observation::Observation;

pub mod coordinator;

/// Synchronous owner-loop interface: observations are already stamped by
/// OscLifecycle, never reconstructed from debounced status or report text.
/// Async work must carry a cancellation token and return an episode-bound
/// completion to that same loop before it can update the projection.
pub trait AuthRecoveryCoordinator: Send {
    fn on_observation(&mut self, observation: Observation);
    fn cancel(&mut self, reason: crate::data::auth_recovery::AuthRecoveryReason);
    fn snapshot(&self) -> Option<&AuthRecoverySnapshot>;
    fn episode(&self) -> Option<&RecoveryEpisodeId>;
}

pub mod owner;
