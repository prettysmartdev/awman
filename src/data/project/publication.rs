//! Secondary-repository publication: selector, per-binding grant and
//! per-repository outcome (WI 0118, F17).
//!
//! Types and pure matching only. Layer 2 admits an explicit publication
//! action; `WorkflowEngine` owns step state and `GitEngine` the Git
//! mechanics. Contract (see `aspec/architecture/security.md`, "Secondary
//! repository publication"):
//!
//! - A selector names a bound repository; it is not authority.
//! - A grant is for exactly one binding, one normalized remote and a set of
//!   operations, with its own credential. The primary repository's
//!   credential is never a fallback.
//! - Automatic merge, push and pull-request creation stay primary-only.
use super::RepoBindingId;
use serde::{Deserialize, Serialize};

/// A workflow step's stable choice of bound repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", content = "value", rename_all = "snake_case")]
pub enum BoundRepoSelector {
    /// The project's primary repository (the implicit selection).
    Primary,
    /// A binding by slug, as written in a workflow file (`repo = "<slug>"`).
    /// Resolved case-insensitively against the pinned project; an unknown
    /// slug is a preflight error.
    Slug(String),
    /// A binding by stable ID, as persisted in run state after resolution.
    Binding(RepoBindingId),
}
impl BoundRepoSelector {
    pub fn is_primary(&self) -> bool {
        matches!(self, Self::Primary)
    }
}

/// What a grant may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationOperation {
    /// Push the run's branch to the granted remote (never forced).
    Push,
    /// Create or reuse a pull request for the run's branch.
    PullRequest,
}

/// The suffix every secondary-publication token variable must have. The
/// owner dedicates such a variable to publication; a workflow can never name
/// an unrelated process secret (an API key, a cloud credential) and have it
/// sent to a Git host.
pub const PUBLICATION_TOKEN_ENV_SUFFIX: &str = "_PUBLISH_TOKEN";

/// Whether `name` is a valid, dedicated publication token variable.
pub fn is_publication_token_env(name: &str) -> bool {
    crate::data::config::workflows::valid_env_name(name)
        && name.len() > PUBLICATION_TOKEN_ENV_SUFFIX.len()
        && name.ends_with(PUBLICATION_TOKEN_ENV_SUFFIX)
}

/// Which credential a grant carries. A reference, never a value: token
/// bytes and key material stay in the secret-typed carriers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicationCredentialRef {
    /// A token read from this environment variable name for this binding.
    TokenEnv { name: String },
    /// A token produced by an approved host command, by its approval key.
    TokenCommand { approval: String },
    /// A selected SSH key, by its stored selection name.
    SshKey { name: String },
}

/// Authority to publish one bound repository. Ephemeral command state, like
/// every workflow prerequisite grant; it is rechecked on resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecondaryPublicationGrant {
    pub binding: RepoBindingId,
    /// The normalized remote URL the grant was approved for. The binding's
    /// current remote must still normalize to exactly this value.
    pub remote: String,
    pub operations: Vec<PublicationOperation>,
    pub credential: PublicationCredentialRef,
}

/// Why a publication action is not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationDenial {
    /// No grant names this binding.
    NoGrant,
    /// A grant exists but not for this operation.
    OperationNotGranted,
    /// The binding has no remote to publish to.
    NoRemote,
    /// The binding's current remote differs from the granted one.
    RemoteMismatch,
    /// The retained checkout has uncommitted changes.
    DirtyCheckout,
    /// The grant's credential could not be obtained or was refused.
    CredentialUnavailable,
}
impl PublicationDenial {
    pub fn code(self) -> &'static str {
        match self {
            Self::NoGrant => "secondary_publication_no_grant",
            Self::OperationNotGranted => "secondary_publication_operation_not_granted",
            Self::NoRemote => "secondary_publication_no_remote",
            Self::RemoteMismatch => "secondary_publication_remote_mismatch",
            Self::DirtyCheckout => "secondary_publication_dirty_checkout",
            Self::CredentialUnavailable => "secondary_publication_credential_unavailable",
        }
    }
}

impl SecondaryPublicationGrant {
    /// Whether this grant authorizes `operation` on `binding` whose current
    /// normalized remote is `current_remote`. Both sides must already be
    /// normalized by the same Layer 1 routine; this compares exactly.
    pub fn check(
        &self,
        binding: RepoBindingId,
        current_remote: Option<&str>,
        operation: PublicationOperation,
    ) -> Result<(), PublicationDenial> {
        if self.binding != binding {
            return Err(PublicationDenial::NoGrant);
        }
        if !self.operations.contains(&operation) {
            return Err(PublicationDenial::OperationNotGranted);
        }
        match current_remote {
            None | Some("") => Err(PublicationDenial::NoRemote),
            Some(remote) if remote == self.remote => Ok(()),
            Some(_) => Err(PublicationDenial::RemoteMismatch),
        }
    }
}

/// What happened to one repository's publication. Recorded per binding in
/// workflow state so a resume can retry idempotently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PublicationStatus {
    /// No explicit action asked for this repository.
    NotRequested,
    /// The branch is on the remote at `head`; a retry with the same head is
    /// a no-op.
    Pushed { branch: String, head: String },
    /// A pull request exists for the branch (created now or found).
    PullRequest {
        branch: String,
        head: String,
        url: String,
        /// False when an existing pull request was reused.
        created: bool,
    },
    /// Not admitted; nothing was sent.
    Denied { reason: PublicationDenial },
    /// Admitted but the remote operation failed; safe to retry.
    Failed { message: String },
}
impl PublicationStatus {
    pub fn is_published(&self) -> bool {
        matches!(self, Self::Pushed { .. } | Self::PullRequest { .. })
    }
}

/// One repository's line in a run's publication report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPublicationOutcome {
    pub binding: RepoBindingId,
    pub slug: String,
    pub status: PublicationStatus,
    /// The checkout that still holds the work when it was not published
    /// (display path), so the user can find it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_checkout: Option<String>,
    /// The last successful publication, kept when a later action for the
    /// same binding is denied or fails, so a push is never reported as lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_published: Option<PublicationStatus>,
}

/// Owner-private decisions, never credential values. Re-read before every
/// explicit action, including resume and retry. Never mounted into containers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationGrantFile {
    pub grants: Vec<SecondaryPublicationGrant>,
}
impl PublicationGrantFile {
    pub fn path(data_home: &std::path::Path) -> std::path::PathBuf {
        data_home.join("secondary-publication-grants.json")
    }
    pub fn load(data_home: &std::path::Path) -> Result<Self, crate::data::error::DataError> {
        crate::data::fs::private_files::read_private_json(&Self::path(data_home))
            .map(|value| value.unwrap_or_default())
    }
    pub fn save(&self, data_home: &std::path::Path) -> Result<(), crate::data::error::DataError> {
        Self::update(data_home, |stored| *stored = self.clone())
    }
    pub fn update(
        data_home: &std::path::Path,
        update: impl FnOnce(&mut Self),
    ) -> Result<(), crate::data::error::DataError> {
        use crate::data::fs::private_files::*;
        create_private_dir(data_home)?;
        let path = Self::path(data_home);
        let _lock = lock_private_exclusive(&path.with_extension("lock"), || Ok(()))?;
        let mut stored = Self::load(data_home)?;
        update(&mut stored);
        write_private_json_atomic(&path, &stored, || Ok(()))
    }
}

/// Workflow-authored request for a separate owner consent question. Even a
/// valid request never grants authority on its own (headless defaults deny).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationRequest {
    pub remote: String,
    pub token_env: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(binding: RepoBindingId) -> SecondaryPublicationGrant {
        SecondaryPublicationGrant {
            binding,
            remote: "https://example.test/org/lib".into(),
            operations: vec![PublicationOperation::Push],
            credential: PublicationCredentialRef::TokenEnv {
                name: "LIB_TOKEN".into(),
            },
        }
    }

    #[test]
    fn a_grant_authorizes_only_its_binding_remote_and_operations() {
        let binding = RepoBindingId::new();
        let grant = grant(binding);
        let remote = Some("https://example.test/org/lib");
        assert_eq!(
            grant.check(binding, remote, PublicationOperation::Push),
            Ok(())
        );
        assert_eq!(
            grant.check(RepoBindingId::new(), remote, PublicationOperation::Push),
            Err(PublicationDenial::NoGrant)
        );
        assert_eq!(
            grant.check(binding, remote, PublicationOperation::PullRequest),
            Err(PublicationDenial::OperationNotGranted)
        );
        assert_eq!(
            grant.check(binding, None, PublicationOperation::Push),
            Err(PublicationDenial::NoRemote)
        );
        assert_eq!(
            grant.check(
                binding,
                Some("https://example.test/org/other"),
                PublicationOperation::Push
            ),
            Err(PublicationDenial::RemoteMismatch)
        );
    }

    #[test]
    fn a_selector_is_written_by_slug_and_is_not_a_grant() {
        let selector: BoundRepoSelector =
            serde_json::from_value(serde_json::json!({ "by": "slug", "value": "lib" })).unwrap();
        assert_eq!(selector, BoundRepoSelector::Slug("lib".into()));
        assert!(!selector.is_primary());
        assert!(BoundRepoSelector::Primary.is_primary());
    }

    #[test]
    fn only_a_completed_push_or_pull_request_counts_as_published() {
        assert!(PublicationStatus::Pushed {
            branch: "b".into(),
            head: "h".into()
        }
        .is_published());
        assert!(!PublicationStatus::Denied {
            reason: PublicationDenial::NoGrant
        }
        .is_published());
        assert!(!PublicationStatus::NotRequested.is_published());
        assert_eq!(
            PublicationDenial::RemoteMismatch.code(),
            "secondary_publication_remote_mismatch"
        );
    }
    #[test]
    fn an_empty_remote_cannot_authorize_publication() {
        let binding = RepoBindingId::new();
        let grant = SecondaryPublicationGrant {
            binding,
            remote: String::new(),
            operations: vec![PublicationOperation::Push],
            credential: PublicationCredentialRef::TokenEnv {
                name: "LIB_TOKEN".into(),
            },
        };
        assert_eq!(
            grant.check(binding, Some(""), PublicationOperation::Push),
            Err(PublicationDenial::NoRemote)
        );
    }
}
