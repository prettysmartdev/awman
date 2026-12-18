//! Serializable checkout naming drafts shared by every frontend.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NamingRowId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamingFieldKind {
    Branch,
    Worktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamingFieldOrigin {
    Generated,
    Edited,
    Explicit,
    PullRequestHead,
    Existing,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingField {
    pub value: String,
    pub origin: NamingFieldOrigin,
    pub editable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// An available alternative Layer 2 computed for a field whose current
    /// value has an `error` (a later conflict). The editor prefills it when
    /// the user starts editing that field; it is never applied silently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// One repository of the draft. `worktree` is only the final folder name;
/// `parent` and `destination` are read-only context.
pub struct NamingReviewRow {
    pub id: NamingRowId,
    pub repository: String,
    pub is_primary: bool,
    pub branch: NamingField,
    pub worktree: NamingField,
    pub parent: String,
    pub destination: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingReview {
    pub rows: Vec<NamingReviewRow>,
    pub editable: bool,
    pub has_errors: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingEdit {
    pub row: NamingRowId,
    pub field: NamingFieldKind,
    pub value: String,
}

// ─── Review decision and editor contract (WI 0172 §8.2) ──────────────────────
//
// Frontends render these and send them back; they never compute a
// suggestion, prefix, suffix or validity. Layer 2
// (`command::commands::checkout_naming`) validates every committed value and
// re-issues the editor with the complete current draft.

/// Typed answer to the initial review (the workflow prerequisite report or a
/// standalone naming review). Serialized `continue` / `edit_names` / `cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteReviewDecision {
    /// Enter: accept every displayed name and continue (satisfy unmet
    /// prerequisites, or start when none are unmet).
    Continue,
    /// `n`: open the unified branch/worktree name editor.
    EditNames,
    /// The user's explicit cancel; aborts with no side effects.
    Cancel,
}

/// Where the editor's selection is. Echoed back with every action so that
/// re-issuing or reopening the editor restores the user's context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingEditorCursor {
    /// Index into `NamingEditorRequest::review.rows`.
    pub row: usize,
    pub field: NamingFieldKind,
    /// First visible line; a frontend-defined unit, opaque to Layer 2.
    #[serde(default)]
    pub scroll: usize,
    /// Keep the inspection viewport even if the selection is offscreen.
    /// Navigation/editing clears this; a conflict reveals its selected field.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inspecting: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for NamingEditorCursor {
    fn default() -> Self {
        Self {
            row: 0,
            field: NamingFieldKind::Branch,
            scroll: 0,
            inspecting: false,
        }
    }
}

/// One round of the unified name editor: the complete current draft for
/// every repository, with the cursor to restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingEditorRequest {
    /// Layer 2 wording for the modal title.
    pub title: String,
    /// The complete current draft (every repository, both fields).
    pub review: NamingReview,
    pub cursor: NamingEditorCursor,
    /// Layer 2 wording for the pinned key hints.
    pub hints: String,
    /// Label of the Done/Back action.
    pub done_label: String,
}

impl NamingEditorRequest {
    /// The field `cursor` points at, if it exists.
    pub fn field_at(&self, cursor: &NamingEditorCursor) -> Option<&NamingField> {
        let row = self.review.rows.get(cursor.row)?;
        Some(match cursor.field {
            NamingFieldKind::Branch => &row.branch,
            NamingFieldKind::Worktree => &row.worktree,
        })
    }

    /// Whether `action` answers this request: a commit must name an
    /// existing row whose field is editable.
    pub fn accepts(&self, action: &NamingEditorAction) -> bool {
        match action {
            NamingEditorAction::Done { .. } => true,
            NamingEditorAction::Commit { edit, .. } => self.review.rows.iter().any(|row| {
                row.id == edit.row
                    && match edit.field {
                        NamingFieldKind::Branch => row.branch.editable,
                        NamingFieldKind::Worktree => row.worktree.editable,
                    }
            }),
        }
    }
}

/// A frontend's answer to one [`NamingEditorRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum NamingEditorAction {
    /// Enter while editing a field: commit that one field's text, verbatim
    /// (an empty value is sent as-is). Layer 2 validates it, updates the
    /// draft and immediately re-issues the editor with the echoed cursor.
    Commit {
        edit: NamingEdit,
        cursor: NamingEditorCursor,
    },
    /// Done/Back, or Esc while not editing a field: return to the review
    /// with every committed edit kept. Never starts remediation.
    Done { cursor: NamingEditorCursor },
}

impl NamingEditorAction {
    pub fn cursor(&self) -> &NamingEditorCursor {
        match self {
            Self::Commit { cursor, .. } | Self::Done { cursor } => cursor,
        }
    }
}

impl NamingReview {
    /// The review as `--check-prerequisites` shows it: nothing editable.
    pub fn read_only(mut self) -> Self {
        self.editable = false;
        for row in &mut self.rows {
            row.branch.editable = false;
            row.worktree.editable = false;
        }
        self
    }

    /// Plain-text lines for text sinks (headless logs, the local CLI's
    /// overview, `render_lines`). One block per repository.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = vec!["Branch and worktree names".to_string()];
        for row in &self.rows {
            let primary = if row.is_primary && self.rows.len() > 1 {
                " (primary)"
            } else {
                ""
            };
            lines.push(format!("  {}{primary}", row.repository));
            for (label, field) in [("branch", &row.branch), ("worktree", &row.worktree)] {
                let value = if field.value.is_empty() {
                    "(empty)"
                } else {
                    &field.value
                };
                let mut line = format!("    {label:<9} {value}");
                if field.origin == NamingFieldOrigin::Edited {
                    line.push_str("  (edited)");
                }
                if let Some(note) = &field.note {
                    line.push_str(&format!("  ({note})"));
                }
                lines.push(line);
                if let Some(warning) = &field.warning {
                    lines.push(format!("      warning: {warning}"));
                }
                if let Some(error) = &field.error {
                    lines.push(format!("      error: {error}"));
                }
                if let Some(suggestion) = &field.suggestion {
                    lines.push(format!("      available: {suggestion}"));
                }
            }
            lines.push(format!("    {:<9} {}", "path", row.destination));
        }
        lines
    }
}
