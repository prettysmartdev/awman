//! Binding-diff read model for project approval review (WI 0118, F11).
//!
//! Types only. Layer 2 (`command::project::approval_diff`) computes a diff
//! from the private approved baseline ([`super::ApprovedBaseline`]) and a
//! freshly verified current record; frontends render it. The "before" side
//! always comes from the private approval record, never from the
//! agent-writable project file.
use super::{BindingMountScope, RepoBindingId, SetupSource};
use serde::{Deserialize, Serialize};

/// Whether a trustworthy "before" side exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingDiffBaseline {
    /// The approved metadata bytes were recorded and re-verified.
    Recorded,
    /// A legacy approval kept only a digest. `changes` is empty because the
    /// previous bindings are unknown, not because nothing changed; the
    /// reviewer is shown [`LEGACY_BASELINE_NOTICE`] and every current binding.
    LegacyUnavailable,
    /// The project has never been approved: everything current is new.
    NeverApproved,
}

/// The exact text shown when the baseline is [`BindingDiffBaseline::LegacyUnavailable`].
pub const LEGACY_BASELINE_NOTICE: &str = "previous binding details unavailable";

/// One binding as a reviewer sees it. Paths are display strings for the
/// caller that asked; a non-owner never receives a root it may not see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingDiffEntry {
    pub id: RepoBindingId,
    pub slug: String,
    /// Stored local root, or the remote URL.
    pub source: String,
    /// The canonical root the stored path resolves to now, when it differs
    /// from `source` (a symlink or reparse point) and could be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_root: Option<String>,
    pub mount_scope: BindingMountScope,
    pub is_primary: bool,
}

/// One difference between the approved baseline and the current record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum BindingChange {
    /// A binding ID that the baseline does not contain.
    Added { binding: BindingDiffEntry },
    /// A baseline binding ID that is gone.
    Removed { binding: BindingDiffEntry },
    /// Same binding ID, different stored root or remote.
    Moved {
        id: RepoBindingId,
        slug: String,
        from: String,
        to: String,
    },
    /// Same binding ID, different slug (and therefore guest path).
    SlugChanged {
        id: RepoBindingId,
        from: String,
        to: String,
    },
    /// Same binding ID, different stored mount scope.
    MountScopeChanged {
        id: RepoBindingId,
        slug: String,
        from: BindingMountScope,
        to: BindingMountScope,
    },
    /// The primary binding changed.
    PrimaryChanged {
        from: RepoBindingId,
        to: RepoBindingId,
    },
    /// The setup source changed.
    SetupSourceChanged { from: SetupSource, to: SetupSource },
    /// The display name changed (identity is unchanged).
    Renamed { from: String, to: String },
}

/// A reviewer-facing problem with a *current* binding that approval would
/// have to accept or that blocks it (Git common-directory alias, nested or
/// submodule root, protected root, unresolvable path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingDiffIssue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<RepoBindingId>,
    pub code: super::ProjectErrorCode,
    pub message: String,
}

/// The approval review read model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectBindingDiff {
    pub baseline: BindingDiffBaseline,
    /// Digest of the approved baseline, when any approval exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_digest: Option<String>,
    /// Digest of the current metadata this diff was computed against.
    pub current_digest: String,
    /// Revision of the current project file; approval must name it.
    pub current_revision: String,
    /// Empty unless `baseline` is `Recorded`.
    #[serde(default)]
    pub changes: Vec<BindingChange>,
    /// Every current binding, always complete.
    pub current: Vec<BindingDiffEntry>,
    pub current_setup_source: SetupSource,
    #[serde(default)]
    pub issues: Vec<BindingDiffIssue>,
}
impl ProjectBindingDiff {
    /// True when the reviewer must be told the previous bindings are unknown.
    pub fn previous_unavailable(&self) -> bool {
        self.baseline == BindingDiffBaseline::LegacyUnavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_diff_reports_unknown_previous_bindings_rather_than_no_changes() {
        let diff = ProjectBindingDiff {
            baseline: BindingDiffBaseline::LegacyUnavailable,
            approved_digest: Some("aa".into()),
            current_digest: "bb".into(),
            current_revision: "r1".into(),
            changes: vec![],
            current: vec![BindingDiffEntry {
                id: RepoBindingId::new(),
                slug: "app".into(),
                source: "/work/app".into(),
                canonical_root: None,
                mount_scope: BindingMountScope::GitRoot,
                is_primary: true,
            }],
            current_setup_source: SetupSource::PrimaryRepo,
            issues: vec![],
        };
        assert!(diff.previous_unavailable());
        let wire = serde_json::to_value(&diff).unwrap();
        assert_eq!(wire["baseline"], "legacy_unavailable");
        assert_eq!(wire["current"].as_array().unwrap().len(), 1);
        assert_eq!(
            serde_json::from_value::<ProjectBindingDiff>(wire).unwrap(),
            diff
        );
    }

    #[test]
    fn changes_are_tagged_by_kind_on_the_wire() {
        let change = BindingChange::SetupSourceChanged {
            from: SetupSource::PrimaryRepo,
            to: SetupSource::Project,
        };
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(wire["change"], "setup_source_changed");
        assert_eq!(wire["to"], "project");
    }
}
