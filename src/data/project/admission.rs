//! Target-issued project admission: token, snapshot version and the private
//! admission record (WI 0118, F07/L1–L3).
//!
//! Types and pure checks only; no storage, no clock, no randomness. Layer 2
//! (`command::project::admission`) mints, stores, consumes and rechecks.
//! Contract (see `aspec/architecture/security.md`, "Target-issued
//! admission"):
//!
//! - The token is 256 random bits, opaque, and shown to the caller once.
//!   Only its SHA-256 is stored; comparison is constant-time. A token is
//!   never logged, never placed in an error and has no `Serialize` impl.
//! - A record binds one target, one caller, one run and at most one queued
//!   job, together with the identities that were sealed in the run snapshot.
//! - An unstarted admission expires 24 hours after issue or at an earlier
//!   queue deadline. Starting consumes the enqueue right.
//! - Every recheck (dequeue, restart, retry, launch) may narrow or revoke;
//!   none may widen or repin.
pub mod store;
use super::{ProjectId, SetupSource};
use crate::data::project::ProjectErrorCode;
use serde::{Deserialize, Serialize};

/// Version of the sealed admission snapshot and record layout.
pub const ADMISSION_SNAPSHOT_VERSION: u32 = 1;
/// Token entropy in bytes (256 bits).
pub const ADMISSION_TOKEN_BYTES: usize = 32;
/// Lifetime of an admission that has not started, in seconds (24 hours).
pub const ADMISSION_UNSTARTED_TTL_SECS: u64 = 24 * 60 * 60;
/// Wire prefix of a token, so a leaked value is recognizable to scanners.
pub const ADMISSION_TOKEN_PREFIX: &str = "awpa_";

/// The snapshot/record version a daemon wrote. Only an exact supported
/// version is accepted; an unknown version refuses, it is never migrated
/// silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AdmissionSnapshotVersion(pub u32);
impl AdmissionSnapshotVersion {
    pub const CURRENT: Self = Self(ADMISSION_SNAPSHOT_VERSION);
    pub fn is_supported(self) -> bool {
        self == Self::CURRENT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid project admission token")]
pub struct AdmissionTokenError;

/// The opaque bearer value. Deliberately not `Serialize`, `Display`,
/// `PartialEq` or `Clone`: it is exposed once with [`Self::expose`], and
/// compared only through [`AdmissionTokenHash::matches`].
pub struct AdmissionToken([u8; ADMISSION_TOKEN_BYTES]);
impl AdmissionToken {
    /// Wrap 32 bytes from the operating system's CSPRNG. The caller (Layer
    /// 2) supplies the entropy; this type never generates it.
    pub fn from_entropy(bytes: [u8; ADMISSION_TOKEN_BYTES]) -> Self {
        Self(bytes)
    }
    /// The wire form, for the one response that returns it to the caller.
    pub fn expose(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(ADMISSION_TOKEN_PREFIX.len() + 2 * self.0.len());
        out.push_str(ADMISSION_TOKEN_PREFIX);
        for byte in self.0 {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
    /// Parse a presented token. The error says nothing about the input.
    pub fn parse(text: &str) -> Result<Self, AdmissionTokenError> {
        let hex = text
            .strip_prefix(ADMISSION_TOKEN_PREFIX)
            .ok_or(AdmissionTokenError)?;
        if hex.len() != 2 * ADMISSION_TOKEN_BYTES || !hex.is_ascii() {
            return Err(AdmissionTokenError);
        }
        let mut bytes = [0u8; ADMISSION_TOKEN_BYTES];
        for (i, pair) in hex.as_bytes().chunks_exact(2).enumerate() {
            let digit = |c: u8| match c {
                b'0'..=b'9' => Ok(c - b'0'),
                b'a'..=b'f' => Ok(c - b'a' + 10),
                _ => Err(AdmissionTokenError),
            };
            bytes[i] = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Ok(Self(bytes))
    }
    pub fn hash(&self) -> AdmissionTokenHash {
        AdmissionTokenHash(crate::data::fs::hash::sha256_hex(self.0))
    }
}
impl std::fmt::Debug for AdmissionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdmissionToken(<redacted>)")
    }
}

/// SHA-256 (lowercase hex) of a token: the only form that is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AdmissionTokenHash(String);
impl AdmissionTokenHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// Constant-time comparison with the hash of a presented token.
    pub fn matches(&self, presented: &AdmissionToken) -> bool {
        use subtle::ConstantTimeEq;
        bool::from(self.0.as_bytes().ct_eq(presented.hash().0.as_bytes()))
    }
}

/// What one admission is bound to. Every field must match at every recheck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionBinding {
    /// The issuing target's own stable identity; a token presented to any
    /// other target is refused.
    pub target: String,
    /// The authenticated principal the token was issued to (an identifier,
    /// never a credential).
    pub caller: String,
    pub project_id: ProjectId,
    /// The run whose sealed snapshot this admission authorizes.
    pub run_id: uuid::Uuid,
    /// The one queued job, recorded when the enqueue right is consumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

/// The identities sealed at issue. A recheck compares the target's current
/// state with these; equal binding IDs with different roots are not equal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionIdentities {
    /// Project file revision at issue.
    pub revision: String,
    /// Approved metadata digest at issue.
    pub metadata_digest: String,
    /// Digest over every binding's canonical root, scope and on-disk identity.
    pub bindings_digest: String,
    pub setup_source: SetupSource,
    /// On-disk identity of the setup root.
    pub setup_identity: String,
}

/// Lifecycle of one admission. Transitions only move forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AdmissionState {
    /// Issued; no job has been created with it yet.
    Issued,
    /// The enqueue right was consumed by exactly one job that has not started.
    Enqueued,
    /// The job started. A recorded retry or restart of the same run may
    /// reference it until `Terminal`.
    Started,
    /// Terminal completion and owned cleanup finished; nothing may reuse it.
    Terminal,
    /// Revoked by the target (deletion, approval change, policy).
    Revoked { reason: String },
}

/// The private, target-owned admission record. Stored outside every mount,
/// keyed by token hash; it never contains the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRecord {
    pub version: AdmissionSnapshotVersion,
    pub token_hash: AdmissionTokenHash,
    pub binding: AdmissionBinding,
    pub identities: AdmissionIdentities,
    /// Unix seconds.
    pub issued_at: u64,
    /// Unix seconds; an earlier queue deadline supplied at issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_deadline: Option<u64>,
    pub state: AdmissionState,
}
impl PartialEq for AdmissionTokenHash {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        bool::from(self.0.as_bytes().ct_eq(other.0.as_bytes()))
    }
}
impl Eq for AdmissionTokenHash {}
impl AdmissionRecord {
    /// When an unstarted admission stops being usable: 24 hours after issue
    /// or the queue deadline, whichever is earlier.
    pub fn unstarted_expiry(&self) -> u64 {
        let ttl = self.issued_at.saturating_add(ADMISSION_UNSTARTED_TTL_SECS);
        self.queue_deadline
            .map_or(ttl, |deadline| deadline.min(ttl))
    }
    /// Whether the admission expired before starting. A started admission is
    /// bounded by its run reaching `Terminal`, not by this clock.
    pub fn is_expired(&self, now_unix: u64) -> bool {
        matches!(
            self.state,
            AdmissionState::Issued | AdmissionState::Enqueued
        ) && now_unix >= self.unstarted_expiry()
    }
    /// Whether a job may still be created with this admission.
    pub fn enqueue_right_available(&self, now_unix: u64) -> bool {
        self.state == AdmissionState::Issued && !self.is_expired(now_unix)
    }
}

/// Where an admission is rechecked. Every checkpoint runs the full check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionCheckpoint {
    Enqueue,
    Dequeue,
    Restart,
    Retry,
    Launch,
}

/// Why an admission was refused. Codes are stable; messages never echo the
/// presented token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionRefusal {
    /// Malformed, unknown or forged token.
    Unknown,
    /// The enqueue right was already consumed, or the run is terminal.
    Replayed,
    Expired,
    Revoked,
    TargetMismatch,
    CallerMismatch,
    RunMismatch,
    JobMismatch,
    UnsupportedVersion,
    /// Revision, metadata, binding or setup identity changed since issue.
    ProjectChanged,
    /// A source's on-disk identity changed.
    SourceChanged,
    /// The frozen image is missing or no longer the immutable object sealed.
    ImageChanged,
    /// Frozen configuration or definitions cannot be restored unchanged.
    ConfigChanged,
    /// The current mount union would exceed the admitted one.
    WouldWiden,
    /// The caller is no longer authorized for a binding.
    Unauthorized,
    /// A capability this target does not offer (custom definitions without
    /// frozen delivery, secret values without provider references, Windows
    /// named projects, Docker Sandboxes, WSP project leases).
    Unsupported,
}
impl AdmissionRefusal {
    pub fn code(self) -> ProjectErrorCode {
        match self {
            Self::Unknown => ProjectErrorCode::ProjectAdmissionUnknown,
            Self::Replayed => ProjectErrorCode::ProjectAdmissionReplayed,
            Self::Expired => ProjectErrorCode::ProjectAdmissionExpired,
            Self::Revoked => ProjectErrorCode::ProjectAdmissionRevoked,
            Self::TargetMismatch => ProjectErrorCode::ProjectAdmissionTargetMismatch,
            Self::CallerMismatch => ProjectErrorCode::ProjectAdmissionCallerMismatch,
            Self::RunMismatch => ProjectErrorCode::ProjectAdmissionRunMismatch,
            Self::JobMismatch => ProjectErrorCode::ProjectAdmissionJobMismatch,
            Self::UnsupportedVersion => ProjectErrorCode::ProjectAdmissionVersionUnsupported,
            Self::ProjectChanged => ProjectErrorCode::ProjectAdmissionProjectChanged,
            Self::SourceChanged => ProjectErrorCode::ProjectAdmissionSourceChanged,
            Self::ImageChanged => ProjectErrorCode::ProjectAdmissionImageChanged,
            Self::ConfigChanged => ProjectErrorCode::ProjectAdmissionConfigChanged,
            Self::WouldWiden => ProjectErrorCode::ProjectAdmissionWouldWiden,
            Self::Unauthorized => ProjectErrorCode::ProjectAdmissionUnauthorized,
            Self::Unsupported => ProjectErrorCode::ProjectAdmissionUnsupported,
        }
    }
}

/// `POST /v1/projects/{id}/admissions` request body: job intent only. It
/// carries no path, authority, image or configuration; the target derives
/// all of those from its own stored project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectAdmissionRequest {
    /// Defaults to the project's primary binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<super::RepoBindingId>,
    /// Relative subdirectory of the primary binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    /// Agents the job may run; the target prepares and seals an image for
    /// each. Empty = the project's configured default agent.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Admit a read-only run (every project mount clamped read-only).
    #[serde(default)]
    pub read_only: bool,
    /// Unix seconds; shortens the 24-hour unstarted lifetime, never extends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_deadline: Option<u64>,
}

/// The one response that carries the token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAdmissionResponse {
    /// The opaque token ([`AdmissionToken::expose`]). Not stored anywhere.
    pub admission_token: String,
    pub run_id: uuid::Uuid,
    pub snapshot_version: AdmissionSnapshotVersion,
    /// Unix seconds: when the unstarted admission expires.
    pub expires_at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: AdmissionState, queue_deadline: Option<u64>) -> AdmissionRecord {
        AdmissionRecord {
            version: AdmissionSnapshotVersion::CURRENT,
            token_hash: AdmissionToken::from_entropy([7; 32]).hash(),
            binding: AdmissionBinding {
                target: "target-a".into(),
                caller: "key:ci".into(),
                project_id: ProjectId::new(),
                run_id: uuid::Uuid::nil(),
                job_id: None,
            },
            identities: AdmissionIdentities {
                revision: "r".into(),
                metadata_digest: "m".into(),
                bindings_digest: "b".into(),
                setup_source: SetupSource::PrimaryRepo,
                setup_identity: "1:2".into(),
            },
            issued_at: 1_000,
            queue_deadline,
            state,
        }
    }

    #[test]
    fn a_token_round_trips_and_only_its_hash_is_serializable() {
        let token = AdmissionToken::from_entropy([0xab; 32]);
        let wire = token.expose();
        assert_eq!(wire.len(), ADMISSION_TOKEN_PREFIX.len() + 64);
        let parsed = AdmissionToken::parse(&wire).unwrap();
        assert!(token.hash().matches(&parsed));
        assert!(!token
            .hash()
            .matches(&AdmissionToken::from_entropy([0xac; 32])));
        assert_eq!(format!("{token:?}"), "AdmissionToken(<redacted>)");
        let stored = serde_json::to_string(&token.hash()).unwrap();
        assert!(!stored.contains(&wire[ADMISSION_TOKEN_PREFIX.len()..]));
    }

    #[test]
    fn malformed_tokens_are_refused_without_detail() {
        for bad in [
            "",
            "awpa_",
            "abab",
            &format!("awpa_{}", "g".repeat(64)),
            &format!("awpa_{}", "A".repeat(64)),
            &format!("awpa_{}", "a".repeat(63)),
            &format!("awpa_{}", "é".repeat(32)),
        ] {
            assert_eq!(
                AdmissionToken::parse(bad).unwrap_err().to_string(),
                "invalid project admission token"
            );
        }
    }

    #[test]
    fn an_unstarted_admission_expires_at_the_earlier_of_24h_and_the_queue_deadline() {
        let day = record(AdmissionState::Issued, None);
        assert_eq!(day.unstarted_expiry(), 1_000 + ADMISSION_UNSTARTED_TTL_SECS);
        assert!(day.enqueue_right_available(1_000));
        assert!(!day.is_expired(1_000 + ADMISSION_UNSTARTED_TTL_SECS - 1));
        assert!(day.is_expired(1_000 + ADMISSION_UNSTARTED_TTL_SECS));
        let early = record(AdmissionState::Enqueued, Some(1_500));
        assert_eq!(early.unstarted_expiry(), 1_500);
        assert!(early.is_expired(1_500));
        // A deadline never extends the lifetime.
        let late = record(AdmissionState::Issued, Some(u64::MAX));
        assert_eq!(
            late.unstarted_expiry(),
            1_000 + ADMISSION_UNSTARTED_TTL_SECS
        );
    }

    #[test]
    fn starting_consumes_the_enqueue_right_and_stops_the_unstarted_clock() {
        for state in [
            AdmissionState::Enqueued,
            AdmissionState::Started,
            AdmissionState::Terminal,
            AdmissionState::Revoked { reason: "x".into() },
        ] {
            assert!(!record(state, None).enqueue_right_available(1_000));
        }
        assert!(!record(AdmissionState::Started, Some(1_500)).is_expired(u64::MAX));
    }

    #[test]
    fn only_the_current_snapshot_version_is_supported() {
        assert!(AdmissionSnapshotVersion::CURRENT.is_supported());
        assert!(!AdmissionSnapshotVersion(0).is_supported());
        assert!(!AdmissionSnapshotVersion(ADMISSION_SNAPSHOT_VERSION + 1).is_supported());
    }

    #[test]
    fn the_request_refuses_client_supplied_paths_and_authorities() {
        let with_path = serde_json::json!({ "agents": [], "workdir": "/etc" });
        assert!(serde_json::from_value::<ProjectAdmissionRequest>(with_path).is_err());
        let empty: ProjectAdmissionRequest = serde_json::from_str("{}").unwrap();
        assert!(empty.agents.is_empty() && !empty.read_only);
    }
}

impl std::fmt::Debug for ProjectAdmissionResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectAdmissionResponse")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}
/// Supported queued intent. No argv, client paths, image or config overrides.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectEnqueueRequest {
    pub admission_token: String,
    pub session_id: String,
    pub prompt: String,
}
impl std::fmt::Debug for ProjectEnqueueRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProjectEnqueueRequest(<redacted>)")
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRevokeRequest {
    pub revoke_run: uuid::Uuid,
}
