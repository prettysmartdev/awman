//! Project editor wire types: action projection, baseline, candidate,
//! preview, issues and the batch-save result (WI 0118, F11).
//!
//! Types only. Layer 2 (`command::project::editor` and
//! `command::project::actions`) produces and consumes them; the TUI,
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
    /// Reserved for the local owner; the caller is an API key.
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
    /// available instead (for example owner-shell guidance for an API key).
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
    /// widening keys are shown read-only). Legacy summary of
    /// `meta.capabilities.set`; Layer 2 keeps the two equal.
    pub settable: bool,
    /// Row shape (WI 0166): scalar, map header/member, list header/entry or
    /// object header. `key` is the header path for a header row and
    /// `<list key>.<n>` (a label, never a write path) for a list entry.
    #[serde(default, skip_serializing_if = "crate::data::config::show::is_default")]
    pub shape: crate::data::config::show::ConfigRowKind,
    /// Collection membership, separate set / add-member / remove-override
    /// capabilities, disposition, reasons, help and the file target. Bounded
    /// by the baseline's `ProjectActionProjection` and rechecked on save.
    #[serde(default, skip_serializing_if = "crate::data::config::show::is_default")]
    pub meta: crate::data::config::show::ConfigRowMeta,
}

/// The project details the settings rows were computed for. Applicability
/// (ignored-for-setup, path bases, the Dockerfile root) depends on these; a
/// frontend compares its draft with them and marks context-dependent rows as
/// pending validation while they differ. It never recomputes applicability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettingsContext {
    pub setup_source: SetupSource,
    pub primary: CandidatePrimary,
    /// The authorized project's `<project folder>/config.json`, for a caller
    /// allowed to see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_file: Option<String>,
}
impl ProjectSettingsContext {
    /// Whether the rows computed for this context still describe `metadata`.
    pub fn matches(&self, metadata: &CandidateMetadata) -> bool {
        self.setup_source == metadata.setup_source && self.primary == metadata.primary
    }
}

/// Configuration could not be resolved for the settings screen. Shown with
/// its recovery instead of an empty catalogue; metadata stays editable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettingsError {
    pub message: String,
    /// What the user can do about it.
    pub recovery: String,
}

/// The settings rows for one context: the baseline's, or a candidate's as
/// refreshed by preview. Effective values and provenance are always the
/// **saved** configuration's, never a live merge of the draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettingsView {
    pub context: ProjectSettingsContext,
    #[serde(default)]
    pub entries: Vec<ProjectConfigEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProjectSettingsError>,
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
    /// The setup source and primary `config` was computed for (WI 0166).
    /// Absent from an older producer, or when `config` is withheld.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_context: Option<ProjectSettingsContext>,
    /// Set when configuration could not be resolved: `config` is then empty
    /// because of the error, not because the project has no settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<ProjectSettingsError>,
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

    /// Set `key` — a list key or a concrete map-member key — to a complete
    /// typed JSON array (WI 0166). A typed array is stored as given; only a
    /// JSON *string* value is parsed like `config set` input, so list text
    /// (including the literal `null`) is never reparsed or comma-split.
    pub fn set_list(
        key: impl Into<String>,
        list: &crate::data::config::show::ConfigListEdit,
    ) -> Self {
        Self::Set {
            key: key.into(),
            value: list.to_value(),
        }
    }
}

/// Stage `change` in a draft's change list, one change per key.
///
/// `baseline` is the typed value the **project file** holds for the key when
/// the editor opened (`ProjectConfigEntry::project_value`), `None` when the
/// project layer does not set it. The result is the minimal draft:
///
/// - a repeated edit replaces the earlier change for the key, in place;
/// - a `Set` equal to the baseline clears the change (the value was
///   restored), compared as typed JSON;
/// - an `Unset` of a key the project file does not set clears the change:
///   it cancels an unsaved addition and can never erase another layer.
///
/// Returns whether the key is still changed after staging.
pub fn stage_config_change(
    changes: &mut Vec<CandidateConfigChange>,
    change: CandidateConfigChange,
    baseline: Option<&serde_json::Value>,
) -> bool {
    let restores_baseline = match &change {
        CandidateConfigChange::Set { value, .. } => baseline == Some(value),
        CandidateConfigChange::Unset { .. } => baseline.is_none(),
    };
    let existing = changes.iter().position(|c| c.key() == change.key());
    match (existing, restores_baseline) {
        (Some(at), true) => {
            changes.remove(at);
        }
        (Some(at), false) => changes[at] = change,
        (None, true) => {}
        (None, false) => changes.push(change),
    }
    !restores_baseline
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
    /// The settings rows recomputed for the candidate's authorized setup
    /// source and primary (WI 0166). `None` when the caller may not read
    /// project configuration, or from an older producer; a frontend then
    /// keeps context-dependent rows marked as pending validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ProjectSettingsView>,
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
    fn staging_coalesces_by_key_and_clears_a_restored_value() {
        use crate::data::config::show::ConfigListEdit;
        use serde_json::json;
        let set = |key: &str, value: serde_json::Value| CandidateConfigChange::Set {
            key: key.into(),
            value,
        };
        let unset = |key: &str| CandidateConfigChange::Unset { key: key.into() };
        let mut draft = vec![];

        // A new map member: added, edited, then removed before Save.
        let key = "agents.flags.my-agent";
        assert!(stage_config_change(
            &mut draft,
            set(key, json!(["--a"])),
            None
        ));
        assert!(stage_config_change(
            &mut draft,
            set("agents.default", json!("codex")),
            None
        ));
        assert!(stage_config_change(
            &mut draft,
            set(key, json!(["--dir", "a,b"])),
            None
        ));
        assert_eq!(
            draft,
            vec![
                set(key, json!(["--dir", "a,b"])),
                set("agents.default", json!("codex"))
            ],
            "a repeated edit replaces the change in place"
        );
        assert!(!stage_config_change(&mut draft, unset(key), None));
        assert_eq!(draft, vec![set("agents.default", json!("codex"))]);

        // A persisted value: removal stages Unset; restoring clears it.
        let stored = json!(["Plan first, then implement", "null"]);
        let list = "workflows.dynamic.guidance";
        assert!(stage_config_change(&mut draft, unset(list), Some(&stored)));
        assert_eq!(draft.last(), Some(&unset(list)));
        let edited = ConfigListEdit::append(Some(&stored), "third").unwrap();
        assert!(stage_config_change(
            &mut draft,
            CandidateConfigChange::set_list(list, &edited),
            Some(&stored)
        ));
        assert_eq!(
            draft.last(),
            Some(&set(
                list,
                json!(["Plan first, then implement", "null", "third"])
            ))
        );
        let restored = ConfigListEdit::remove(Some(&edited.to_value()), 2).unwrap();
        assert!(!stage_config_change(
            &mut draft,
            CandidateConfigChange::set_list(list, &restored),
            Some(&stored)
        ));
        assert_eq!(draft, vec![set("agents.default", json!("codex"))]);
        // A no-op edit creates no change; an explicit empty list is a change
        // and is not the same as removing the override.
        assert!(!stage_config_change(
            &mut draft,
            set(list, stored.clone()),
            Some(&stored)
        ));
        assert!(stage_config_change(
            &mut draft,
            set(list, json!([])),
            Some(&stored)
        ));
        assert_ne!(draft.last(), Some(&unset(list)));
    }

    #[test]
    fn settings_rows_and_context_survive_the_wire_and_default_for_older_payloads() {
        use crate::data::config::show::{
            ConfigDisposition, ConfigRowCapabilities, ConfigRowKind, ConfigRowMeta,
        };
        use serde_json::json;
        // An entry from before WI 0166 is a scalar that offers nothing new.
        let old: ProjectConfigEntry = serde_json::from_value(json!({
            "key": "agents.default", "project_value": "codex",
            "provenance": "project", "settable": true
        }))
        .unwrap();
        assert_eq!(old.shape, ConfigRowKind::Scalar);
        assert_eq!(old.meta, ConfigRowMeta::default());

        let header = ProjectConfigEntry {
            key: "agents.flags".into(),
            project_value: None,
            effective_value: None,
            provenance: "default".into(),
            settable: false,
            shape: ConfigRowKind::MapHeader {
                child_prefix: "agents.flags.".into(),
            },
            meta: ConfigRowMeta {
                collection: Some("agents.flags".into()),
                member_noun: Some("flags".into()),
                capabilities: ConfigRowCapabilities {
                    add_member: true,
                    ..Default::default()
                },
                disposition: ConfigDisposition::Collection,
                ..Default::default()
            },
        };
        let list = ProjectConfigEntry {
            key: "workflows.dynamic.guidance".into(),
            project_value: Some(json!(["Plan first, then implement", "a\nb", "null"])),
            effective_value: Some(json!(["global one", "Plan first, then implement"])),
            provenance: "project".into(),
            settable: true,
            shape: ConfigRowKind::ListHeader {
                child_prefix: "workflows.dynamic.guidance.".into(),
            },
            meta: ConfigRowMeta::default(),
        };
        let id = RepoBindingId::new();
        let view = ProjectSettingsView {
            context: ProjectSettingsContext {
                setup_source: SetupSource::PrimaryRepo,
                primary: CandidatePrimary::Existing(id),
                project_file: Some("/home/u/.awman/projects/shop/config.json".into()),
            },
            entries: vec![header, list],
            error: None,
        };
        let wire = serde_json::to_string(&view).unwrap();
        let back: ProjectSettingsView = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, view);
        assert_eq!(
            back.entries[1].project_value,
            Some(json!(["Plan first, then implement", "a\nb", "null"])),
            "a list stays a native array, never a joined string"
        );

        let mut metadata = CandidateMetadata {
            name: "Shop".into(),
            repos: vec![],
            primary: CandidatePrimary::Existing(id),
            setup_source: SetupSource::PrimaryRepo,
        };
        assert!(view.context.matches(&metadata));
        metadata.setup_source = SetupSource::Project;
        assert!(!view.context.matches(&metadata));
        metadata.setup_source = SetupSource::PrimaryRepo;
        metadata.primary = CandidatePrimary::Index(0);
        assert!(!view.context.matches(&metadata));

        // A preview from before WI 0166 carries no refreshed settings.
        let preview: ProjectEditorPreview =
            serde_json::from_value(json!({"ok": true, "baseline_revision": "r1"})).unwrap();
        assert_eq!(preview.settings, None);
        let failed = ProjectSettingsView {
            error: Some(ProjectSettingsError {
                message: "global config is not valid JSON".into(),
                recovery: "fix ~/.awman/config.json, then reopen the editor".into(),
            }),
            entries: vec![],
            ..view
        };
        let wire = serde_json::to_value(&failed).unwrap();
        assert!(!wire["error"]["recovery"].as_str().unwrap().is_empty());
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
