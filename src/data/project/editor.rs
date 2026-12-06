//! Project editor wire types: action projection, baseline, candidate,
//! preview, issues and the batch-save result (WI 0118, F11).
//!
//! Types only. Layer 2 (`command::project::editor` and
//! `command::project::actions`) produces and consumes them; the TUI, browser,
//! CLI and HTTP API carry them unchanged. Contract (see
//! `aspec/architecture/security.md`, "Project editor batch save"):
//!
//! - A candidate is the *whole* intended result plus the revision the editor
//!   opened. It is validated as a whole; there is no per-section write.
//! - Save is a compare-and-swap against `opening_revision` and writes the
//!   one project file once, or not at all.
//! - `config` changes are owner-only. A non-owner candidate that carries any
//!   is refused as a whole; the metadata part is not applied either.
use super::{BindingMountScope, ProjectBindingDiff, ProjectId, RepoBindingId, SetupSource};
use serde::{Deserialize, Serialize};

// ─── Action projection ──────────────────────────────────────────────────────

/// A management action a frontend may offer for one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectManagementAction {
    /// Open the editor (read the baseline).
    OpenEditor,
    /// Save metadata changes (name, repositories, primary, setup source).
    EditMetadata,
    /// Save ordinary project configuration values. Owner-only.
    EditConfig,
    /// Accept changed metadata after review. Owner-only.
    Approve,
    /// Delete the project-owned folder. Owner-only.
    Delete,
}

/// Why an action is not offered. Frontends show `hint`; they branch only on
/// availability, never on these codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectActionUnavailable {
    /// Not a named project (Default, or the `+ New Project` row).
    NotANamedProject,
    /// Reserved for the local owner; the caller is a browser or an API key.
    OwnerOnly,
    /// The caller is a read-only observer.
    Observer,
    /// The caller is not authorized for every resulting binding.
    BindingUnauthorized,
    /// The base is not approved; only explicit approval may proceed.
    NeedsApproval,
    /// A session, job, run or writable setup mount holds a lease.
    InUse,
    /// A crashed use has not been reconciled.
    UnreconciledUse,
    /// The record is malformed or unsupported and cannot be edited by type.
    Malformed,
    /// Nothing to do (for example approval of an already approved project).
    NotApplicable,
}

/// One action's availability and contextual help, decided by Layer 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectActionState {
    pub action: ProjectManagementAction,
    /// `None` = available to this caller right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<ProjectActionUnavailable>,
    /// Short label for a key hint or button (for example `Edit`).
    pub label: String,
    /// Contextual help: what the action does, or why and where it is
    /// available instead (for example owner-shell guidance for a browser).
    pub hint: String,
}
impl ProjectActionState {
    pub fn is_available(&self) -> bool {
        self.unavailable.is_none()
    }
}

/// Every management action for one project and one caller. A frontend shows
/// a control or key hint only for an action that is present and available;
/// an absent action is unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectActionProjection {
    #[serde(default)]
    pub actions: Vec<ProjectActionState>,
}
impl ProjectActionProjection {
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
    pub fn get(&self, action: ProjectManagementAction) -> Option<&ProjectActionState> {
        self.actions.iter().find(|a| a.action == action)
    }
    /// Fail closed: an action the projection does not list is not available.
    pub fn is_available(&self, action: ProjectManagementAction) -> bool {
        self.get(action)
            .is_some_and(ProjectActionState::is_available)
    }
}

// ─── Baseline (what the editor opens) ───────────────────────────────────────

/// One repository row of the editor's project-details section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorRepo {
    pub id: RepoBindingId,
    pub slug: String,
    /// Display root or remote URL, filtered for the caller.
    pub source: String,
    pub mount_scope: BindingMountScope,
    pub guest_path: String,
    pub is_primary: bool,
}

/// One ordinary project configuration key: what the project file sets, what
/// a session in this project would resolve, and which layer supplies it.
/// Never contains `project.*` metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfigEntry {
    /// Dotted config key, as `config get` names it.
    pub key: String,
    /// The value in the project file, when the project layer sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_value: Option<serde_json::Value>,
    /// The effective value for a session in this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_value: Option<serde_json::Value>,
    /// The layer that supplies `effective_value` (`default`, `global`,
    /// `project`, `repo`, ...), as config provenance names it.
    pub provenance: String,
    /// Whether the project layer may set this key at all (global-only and
    /// widening keys are shown read-only).
    pub settable: bool,
}

/// Everything the editor shows before the user changes anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEditorBaseline {
    pub project_id: ProjectId,
    /// The revision a candidate must name as `opening_revision`.
    pub revision: String,
    pub name: String,
    /// The project-owned folder (display); deletion removes exactly this.
    pub project_dir: String,
    pub repos: Vec<EditorRepo>,
    pub primary: RepoBindingId,
    pub setup_source: SetupSource,
    /// Empty for a caller that may not read project configuration.
    #[serde(default)]
    pub config: Vec<ProjectConfigEntry>,
    pub actions: ProjectActionProjection,
    /// Present when the project needs approval or is otherwise unavailable:
    /// the review the repair entry shows. The editor is read-only then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_review: Option<ProjectBindingDiff>,
    /// True when the base is unapproved: no candidate may be saved until
    /// the explicit approval flow succeeds.
    #[serde(default)]
    pub read_only: bool,
}

// ─── Candidate (what the editor submits) ────────────────────────────────────

/// A repository in a candidate: an existing binding kept by ID, or a new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateRepo {
    /// Keep an existing binding. Its root cannot be changed in place; a
    /// different root is a removal plus an addition.
    Existing {
        id: RepoBindingId,
        /// A changed mount scope is re-authorized like a new binding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mount_scope: Option<BindingMountScope>,
    },
    /// Add a binding; resolved and authorized like project creation.
    New {
        repo: crate::data::frontend_protocol::RepoDraftWire,
    },
}

/// Which repository of the candidate is primary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CandidatePrimary {
    Existing(RepoBindingId),
    /// Index into the candidate's `repos` (for a `New` entry).
    Index(usize),
    /// The chosen primary was removed from the draft and no other has been
    /// chosen yet. Layer 2 reports `project_primary_required`; a frontend
    /// never guesses a replacement.
    Unselected,
}

/// The complete intended metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMetadata {
    pub name: String,
    /// The complete resulting repository list, in order. A baseline binding
    /// that is not listed is removed.
    pub repos: Vec<CandidateRepo>,
    pub primary: CandidatePrimary,
    pub setup_source: SetupSource,
}

/// One ordinary project-config change. Owner-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CandidateConfigChange {
    Set {
        key: String,
        value: serde_json::Value,
    },
    Unset {
        key: String,
    },
}
impl CandidateConfigChange {
    pub fn key(&self) -> &str {
        match self {
            Self::Set { key, .. } | Self::Unset { key } => key,
        }
    }
}

/// The editor's whole draft. Preview and save take the same value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEditorCandidate {
    /// The baseline revision the draft was started from. Save is a
    /// compare-and-swap against it; it is never refreshed implicitly.
    pub opening_revision: String,
    pub metadata: CandidateMetadata,
    /// Ordinary project configuration changes (never `project.*`). A
    /// non-empty list from a caller without owner authority refuses the
    /// whole candidate.
    #[serde(default)]
    pub config: Vec<CandidateConfigChange>,
}
impl ProjectEditorCandidate {
    /// Whether the candidate asks for anything only the local owner may do.
    /// Layer 2 decides authority; this only names what was asked.
    pub fn touches_owner_only_config(&self) -> bool {
        !self.config.is_empty()
    }
}

// ─── Preview, issues and save result ────────────────────────────────────────

/// Which draft input an issue is about, so a section screen can mark it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "at", rename_all = "snake_case")]
pub enum ProjectEditorField {
    Name,
    /// Index into the candidate's `repos`.
    Repo(usize),
    Primary,
    SetupSource,
    /// A config key.
    Config(String),
    /// The opening revision is stale.
    Revision,
    /// The caller's authority (owner-only content, observer, binding).
    Authority,
    /// A lifecycle or writable-setup lease blocks the save.
    Lease,
    General,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEditorIssue {
    /// Stable code (`project_revision_conflict`, `project_in_use`,
    /// `project_owner_only`, a validation code, ...).
    pub code: super::ProjectErrorCode,
    pub field: ProjectEditorField,
    pub message: String,
}

/// One pending change in the final review, already worded by Layer 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChange {
    pub field: ProjectEditorField,
    /// What changes, for display (`Name`, `agents.default`, ...).
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// A binding the save would authorize, re-authorize or drop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedBinding {
    /// Absent for a binding the candidate adds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RepoBindingId>,
    pub slug: String,
    pub source: String,
    pub mount_scope: BindingMountScope,
    pub guest_path: String,
    pub effect: BindingEffect,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingEffect {
    Added,
    Removed,
    /// Kept; re-authorized as part of the whole result.
    Reauthorized,
    /// Kept with a changed mount scope or primary role.
    Changed,
}

/// The validation of one whole candidate. `ok` means a save of exactly this
/// candidate against `baseline_revision` would be admitted right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEditorPreview {
    pub ok: bool,
    /// The current revision the candidate was validated against. When it
    /// differs from the candidate's `opening_revision` the preview carries a
    /// `Revision` issue and the editor must refresh its baseline.
    pub baseline_revision: String,
    #[serde(default)]
    pub issues: Vec<ProjectEditorIssue>,
    #[serde(default)]
    pub metadata_changes: Vec<PendingChange>,
    #[serde(default)]
    pub config_changes: Vec<PendingChange>,
    #[serde(default)]
    pub affected_bindings: Vec<AffectedBinding>,
}

/// The result of a batch save. A refusal changes nothing on disk and leaves
/// approval untouched; the frontend keeps its draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ProjectBatchSave {
    /// The one project file was written once and approved by this caller.
    Saved {
        /// The new revision; the next candidate opens from it.
        revision: String,
        /// The refreshed baseline for a frontend that stays in the editor.
        baseline: Box<ProjectEditorBaseline>,
    },
    /// Nothing was written.
    Refused {
        issues: Vec<ProjectEditorIssue>,
        /// A fresh baseline to retry against, when the caller may read one.
        /// The frontend never merges a draft into it automatically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baseline: Option<Box<ProjectEditorBaseline>>,
    },
}
impl ProjectBatchSave {
    pub fn is_saved(&self) -> bool {
        matches!(self, Self::Saved { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review finding: a draft whose primary was removed must reach Layer 2
    /// over the real frame codec (as an explicit unselected primary) instead
    /// of failing frame decoding with an out-of-range index.
    #[test]
    fn an_unselected_primary_survives_the_frame_codec() {
        use crate::data::frontend_protocol::{Codec, FrontendFrame};
        let payload = r#"{"seq":1,"type":"project","request_id":"22222222-2222-4222-8222-222222222222","request":{"op":"editor_save","project_id":"11111111-1111-4111-8111-111111111111","candidate":{"opening_revision":"r1","metadata":{"name":"Shop","repos":[],"primary":{"kind":"unselected"},"setup_source":"project"},"config":[]}}}"#;
        let decoded = Codec::default().decode::<FrontendFrame>(payload);
        assert!(decoded.is_ok(), "{decoded:?}");
        assert_eq!(
            serde_json::to_value(CandidatePrimary::Unselected).unwrap(),
            serde_json::json!({"kind": "unselected"})
        );
        let negative =
            payload.replace(r#"{"kind":"unselected"}"#, r#"{"kind":"index","value":-1}"#);
        assert!(Codec::default().decode::<FrontendFrame>(&negative).is_err());
    }

    fn state(
        action: ProjectManagementAction,
        unavailable: Option<ProjectActionUnavailable>,
    ) -> ProjectActionState {
        ProjectActionState {
            action,
            unavailable,
            label: "x".into(),
            hint: "y".into(),
        }
    }

    #[test]
    fn an_action_missing_from_the_projection_is_unavailable() {
        let projection = ProjectActionProjection {
            actions: vec![
                state(ProjectManagementAction::OpenEditor, None),
                state(
                    ProjectManagementAction::Delete,
                    Some(ProjectActionUnavailable::OwnerOnly),
                ),
            ],
        };
        assert!(projection.is_available(ProjectManagementAction::OpenEditor));
        assert!(!projection.is_available(ProjectManagementAction::Delete));
        assert!(!projection.is_available(ProjectManagementAction::Approve));
        assert!(
            !ProjectActionProjection::default().is_available(ProjectManagementAction::OpenEditor)
        );
    }

    #[test]
    fn a_candidate_round_trips_and_names_owner_only_content() {
        let id = RepoBindingId::new();
        let mut candidate = ProjectEditorCandidate {
            opening_revision: "r1".into(),
            metadata: CandidateMetadata {
                name: "Shop".into(),
                repos: vec![CandidateRepo::Existing {
                    id,
                    mount_scope: None,
                }],
                primary: CandidatePrimary::Existing(id),
                setup_source: SetupSource::PrimaryRepo,
            },
            config: vec![],
        };
        assert!(!candidate.touches_owner_only_config());
        let wire = serde_json::to_string(&candidate).unwrap();
        assert_eq!(
            serde_json::from_str::<ProjectEditorCandidate>(&wire).unwrap(),
            candidate
        );
        // A candidate from an older frontend has no `config` field at all.
        let without_config: serde_json::Value = {
            let mut v = serde_json::to_value(&candidate).unwrap();
            v.as_object_mut().unwrap().remove("config");
            v
        };
        assert!(
            !serde_json::from_value::<ProjectEditorCandidate>(without_config)
                .unwrap()
                .touches_owner_only_config()
        );
        candidate.config.push(CandidateConfigChange::Unset {
            key: "agents.default".into(),
        });
        assert!(candidate.touches_owner_only_config());
        assert_eq!(candidate.config[0].key(), "agents.default");
    }

    #[test]
    fn a_refused_save_is_not_saved_and_keeps_field_level_issues() {
        let refused = ProjectBatchSave::Refused {
            issues: vec![ProjectEditorIssue {
                code: super::super::ProjectErrorCode::ProjectRevisionConflict,
                field: ProjectEditorField::Revision,
                message: "the project changed since the editor opened".into(),
            }],
            baseline: None,
        };
        assert!(!refused.is_saved());
        let wire = serde_json::to_value(&refused).unwrap();
        assert_eq!(wire["outcome"], "refused");
        assert_eq!(wire["issues"][0]["field"]["field"], "revision");
    }
}
