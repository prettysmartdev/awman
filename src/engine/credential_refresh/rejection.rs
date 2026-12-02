//! Shared rejection-check interface. Implemented by the refresh monitor, not
//! by frontends. Requests do not override authority, source locks or backoff.

use crate::data::auth_recovery::{
    AuthFailureReason, AuthRecoveryReason, CredentialAuthorityId, RecoveryEpisodeId,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionCheckMode {
    RereadOnly,
    /// Trigger (d), subject to the monitor's source lock, backoff and independent
    /// verification of a first-party OAuth source owned by awman.
    RefreshIfNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectionCheckRequest {
    pub episode: RecoveryEpisodeId,
    pub reason: AuthFailureReason,
    pub mode: RejectionCheckMode,
}

/// Owner-local handle to a post-read snapshot retained privately by the monitor.
/// No fingerprint or material crosses this interface. A handle is not proof of
/// native consumption; delivery must resolve it against the current authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedCredential {
    pub authority_id: CredentialAuthorityId,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostReadVerification {
    /// Selected credential material changed, with a successful post-read.
    Changed(CheckedCredential),
    /// A qualified authenticated check proved the selected credential usable.
    Usable(CheckedCredential),
    /// A successful read, but no qualifying change or authenticated check.
    Unchanged,
    Unavailable(AuthRecoveryReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDeliveryResult {
    NotAttempted,
    Delivered,
    Unavailable(AuthRecoveryReason),
    /// May have written. No continuation/retry can infer success from this.
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCheckResult {
    /// Reread proved an outside change; no awman host check intervened.
    SourceChangedExternally,
    NotChecked(AuthRecoveryReason),
    Checked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectionCheckResult {
    pub verification: PostReadVerification,
    /// Monitor-managed lease delivery, independently of source verification.
    pub delivery: RecoveryDeliveryResult,
    pub host_check: HostCheckResult,
}

/// Who refreshes the selected credential. Only `Awman` can ever reach a host
/// check; the other owners are refused before any read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRefreshOwner {
    Awman,
    Provider,
    Caller,
}

/// Effective auth mode after the launch's precedence rules. A caller API key
/// that outranks a subscription makes the authority `ApiKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialAuthMode {
    OAuth,
    ApiKey,
}

/// Whether the effective host-ping arguments, inherited environment/settings,
/// plugins and startup hooks were shown unable to run tools (security.md).
/// `Unproven` is the default and the only value any production path supplies
/// today; it leaves the host check `NotChecked(MethodUnqualified)` while the
/// cheap reread still runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostPingQualification {
    #[default]
    Unproven,
    NoToolsQualified,
}

/// The execution owner's private proof of what this authority may use. A
/// binding alone qualifies nothing: without an enrollment every check is
/// `Unavailable(MethodUnqualified)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectionEligibility {
    /// `agents.auth.refresh.enabled` from the owner-validated process binding.
    pub refresh_enabled: bool,
    pub refresh_owner: CredentialRefreshOwner,
    pub auth_mode: CredentialAuthMode,
    pub host_ping: HostPingQualification,
}

impl RejectionCheckResult {
    /// No source was read, nothing was delivered, no host check ran.
    pub fn refused(reason: AuthRecoveryReason) -> Self {
        Self {
            verification: PostReadVerification::Unavailable(reason),
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: HostCheckResult::NotChecked(reason),
        }
    }
}

/// Refresh mechanisms only. The caller owns attempt accounting, cancellation
/// on invalidation, and eligibility. Implementations must also resolve and
/// revalidate the registered authority; a caller-supplied UUID is no privilege.
#[async_trait::async_trait]
pub trait AuthRejectionRefresh: Send + Sync {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult;
}

/// The monitor is shared through `Arc<Self>`, so the trait lives on the
/// handle, following `CredentialLeaseFactory`.
#[async_trait::async_trait]
impl AuthRejectionRefresh for std::sync::Arc<super::CredentialRefreshMonitor> {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        super::CredentialRefreshMonitor::check_for_rejection(self, request, cancel).await
    }
}
