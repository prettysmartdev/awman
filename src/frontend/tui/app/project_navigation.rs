//! Presentation of command-owned project operations over the flat tab list.
use super::*;
use crate::command::instance::{OpenProjectTabRequest, OpenedTab};
use crate::data::frontend_protocol::*;
use crate::data::instance_snapshot::{ProjectsProjection, StripTarget};
use crate::data::project::ProjectErrorCode;
use crate::data::project::RepoBindingId;
use crate::data::project::{ProjectBatchSave, ProjectManagementAction};
use crate::frontend::tui::dialogs::project_editor::{
    DeleteAction, EditorAction, ProjectDeleteConfirm, ProjectEditor,
};
use crate::frontend::tui::dialogs::project_wizard::{self, Page, ProjectWizard, WizardAction};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::{Duration, Instant};

#[derive(Default)]
enum SelectionMode {
    #[default]
    Manual,
    AwaitingRepeat,
    Cycling {
        last_press: Instant,
    },
}

/// How a failed operation's issues are listed below its message.
#[derive(Clone, Copy)]
enum IssueLabels {
    /// Each issue's message alone.
    Plain,
    /// Each issue prefixed with the wizard input it is about.
    WizardField,
}

/// A failed project operation's message, then each issue on its own line.
fn operation_error(
    code: &str,
    message: &str,
    issues: &[ProjectIssueWire],
    labels: IssueLabels,
) -> String {
    use crate::frontend::tui::project_remediation::{with_remediation, with_wire_remediation};
    let mut error = format!("{} ({code})", with_wire_remediation(message, code));
    for issue in issues {
        error.push('\n');
        if let IssueLabels::WizardField = labels {
            error.push_str(&project_wizard::field_label(issue.field));
            error.push_str(": ");
        }
        error.push_str(&with_remediation(&issue.message, issue.code));
    }
    error
}

pub struct ProjectNavigation {
    pub projection: ProjectsProjection,
    pub highlight: Option<usize>,
    /// Local selection until the Squad tab-set attachment is wired up.
    pub squad_selected: bool,
    selection_mode: SelectionMode,
    pub wizard: Option<ProjectWizard>,
    pub error: Option<String>,
    /// WI 0118: the project editor for a highlighted project (never switches to it).
    pub editor: Option<ProjectEditor>,
    /// WI 0118: the deletion confirmation for a highlighted project.
    pub delete: Option<ProjectDeleteConfirm>,
    pending: Option<std::sync::mpsc::Receiver<Reply>>,
    pending_op: PendingOp,
}
/// Which request the in-flight reply answers, so it reaches the right dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingOp {
    Other,
    EditorOpen,
    /// A fresh baseline for an open draft whose preview found a newer
    /// revision. The draft is kept.
    EditorRefresh,
    EditorPreview,
    EditorSave,
    Approve,
    Delete,
}
// One reply is in flight at a time; boxing the opened tab buys nothing.
#[allow(clippy::large_enum_variant)]
enum Reply {
    Operation(ProjectResult),
    Tab {
        result: Result<OpenedTab, crate::command::error::CommandError>,
    },
}
impl ProjectNavigation {
    pub fn new(projection: ProjectsProjection) -> Self {
        Self {
            projection,
            highlight: None,
            squad_selected: false,
            selection_mode: SelectionMode::Manual,
            wizard: None,
            error: None,
            editor: None,
            delete: None,
            pending: None,
            pending_op: PendingOp::Other,
        }
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn modal(&self) -> bool {
        self.wizard.is_some() || self.editor.is_some() || self.delete.is_some()
    }
    pub fn selection_hint(&self) -> &'static str {
        match self.selection_mode {
            SelectionMode::Manual => "Enter/Ctrl-P select",
            SelectionMode::AwaitingRepeat => "Ctrl-P cycle · Enter select",
            SelectionMode::Cycling { .. } => "Ctrl-P cycle · pause >1s or Enter select",
        }
    }
    pub fn cancel_cycle(&mut self) {
        self.selection_mode = SelectionMode::Manual;
    }
}

impl App {
    pub fn visible_tab_indices(&self) -> Vec<usize> {
        if self.projects.squad_selected {
            return self.squad_tab_indices();
        }
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| !self.outside_projects(tab))
            .filter_map(|(i, tab)| {
                let source = self
                    .owner_views
                    .source(tab.session_id)
                    .unwrap_or(tab.session_id);
                let id = self.backend.tab_id(&source);
                if source != tab.session_id
                    && (id.is_none() || !self.tabs.iter().any(|tab| tab.session_id == source))
                {
                    return None;
                }
                let project = id
                    .as_ref()
                    .and_then(|id| self.projects.projection.project_of(id))
                    .flatten();
                (project == self.projects.projection.selected).then_some(i)
            })
            .collect()
    }
    pub fn project_empty(&self) -> bool {
        self.visible_tab_indices().is_empty()
    }
    pub fn project_strip_width(&self, width: u16) -> u16 {
        let longest = self
            .projects
            .projection
            .entries
            .iter()
            .map(|entry| unicode_width::UnicodeWidthStr::width(entry.name.as_str()))
            .max()
            .unwrap_or(0);
        project_strip_width(width, true, self.projects.highlight.is_some(), longest)
    }
    pub fn project_modal(&self) -> bool {
        self.projects.modal()
    }

    pub fn project_shortcut(&mut self) {
        self.projects.error = None;
        self.refresh_project_projection();
        self.projects.selection_mode = SelectionMode::AwaitingRepeat;
        self.projects.highlight = Some(if self.projects.squad_selected {
            self.projects.projection.entries.len() + 1
        } else if self.projects.projection.entries.len() == 1 {
            1
        } else {
            self.projects
                .projection
                .entries
                .iter()
                .position(|e| e.id == self.projects.projection.selected)
                .unwrap_or(0)
        });
        self.needs_redraw = true;
    }
    fn open_project_wizard(&mut self) {
        self.projects.cancel_cycle();
        self.projects.highlight = None;
        self.projects.wizard = Some(ProjectWizard::new(
            self.active_tab()
                .session
                .working_dir()
                .display()
                .to_string(),
        ));
    }
    fn project_operation(&mut self, request: ProjectRequest) {
        self.project_operation_as(request, PendingOp::Other)
    }
    fn project_operation_as(&mut self, request: ProjectRequest, op: PendingOp) {
        if self.projects.busy() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.projects.pending = Some(rx);
        self.projects.pending_op = op;
        let backend = self.backend.clone();
        self.runtime_handle.spawn_blocking(move || {
            let _ = tx.send(Reply::Operation(backend.project_request(request)));
        });
        self.needs_redraw = true;
    }
    fn open_project_tab_view(&mut self, primary: Option<RepoBindingId>, subdir: Option<String>) {
        let Some(project_id) = self.projects.projection.selected else {
            return;
        };
        if self.projects.busy() {
            return;
        }
        let mut pty_size = Self::new_tab_pty_size();
        if let Some((cols, rows)) = terminal_size() {
            pty_size = super::super::event_loop::compute_container_inner_size(
                cols.saturating_sub(self.project_strip_width(cols)),
                rows,
            );
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.projects.pending = Some(rx);
        let backend = self.backend.clone();
        self.runtime_handle.spawn_blocking(move || {
            let result = backend.open_project_tab(OpenProjectTabRequest {
                project_id,
                primary,
                subdir,
                pty_size,
            });
            let _ = tx.send(Reply::Tab { result });
        });
    }
    pub(super) fn open_empty_selected_project_tab(&mut self) {
        if self.projects.projection.selected.is_some()
            && self.project_empty()
            && self
                .projects
                .projection
                .entry(self.projects.projection.selected)
                .is_some_and(|entry| {
                    matches!(
                        &entry.status,
                        crate::data::instance_snapshot::ProjectEntryStatus::Ready
                    )
                })
        {
            self.open_project_tab_view(None, None);
        }
    }
    /// Ctrl-T (or Enter on an empty project) in a named project. Every tab
    /// in a project gets the same repositories and starts in its primary
    /// repository, so there is nothing to ask: the tab opens straight away.
    pub fn offer_project_tab(&mut self) {
        self.open_project_tab_view(None, None);
    }

    /// Runs before PTY forwarding. Existing command/local modals retain their keys.
    pub fn intercept_project_key(&mut self, key: KeyEvent) -> bool {
        self.intercept_project_key_at(key, Instant::now())
    }

    fn intercept_project_key_at(&mut self, key: KeyEvent, now: Instant) -> bool {
        let ctrl_p = key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL;
        if !ctrl_p || self.active_dialog.is_some() || self.projects.modal() {
            self.projects.cancel_cycle();
        }
        if self.active_dialog.is_some() {
            return false;
        }
        if self.projects.modal() && self.projects.busy() {
            return true;
        }
        if let Some(wizard) = self.projects.wizard.as_mut() {
            let action = wizard.key(key);
            match action {
                WizardAction::None => {}
                WizardAction::Cancel => self.projects.wizard = None,
                WizardAction::Validate => {
                    let draft = self.projects.wizard.as_ref().unwrap().draft.clone();
                    self.projects.wizard.as_mut().unwrap().validation = None;
                    self.projects.wizard.as_mut().unwrap().error = None;
                    self.project_operation(ProjectRequest::Validate { draft });
                }
                WizardAction::Create => {
                    let draft = self.projects.wizard.as_ref().unwrap().draft.clone();
                    self.project_operation(ProjectRequest::Create { draft });
                }
                WizardAction::OpenTab => self.open_project_tab_view(None, None),
                WizardAction::Finish => self.projects.wizard = None,
            }
            self.needs_redraw = true;
            return true;
        }
        if self.projects.editor.is_some() {
            self.editor_key(key);
            return true;
        }
        if let Some(dialog) = self.projects.delete.as_mut() {
            match dialog.key(key) {
                DeleteAction::None => {}
                DeleteAction::Cancel => self.projects.delete = None,
                DeleteAction::Confirm => {
                    dialog.error = None;
                    let request = ProjectRequest::Delete {
                        project_id: dialog.project_id,
                        revision: dialog.revision.clone(),
                    };
                    self.project_operation_as(request, PendingOp::Delete);
                }
            }
            self.needs_redraw = true;
            return true;
        }
        if let Some(highlight) = self.projects.highlight {
            if self.projects.busy() {
                return true;
            }
            let count = self.projects.projection.entries.len();
            if ctrl_p && !matches!(self.projects.selection_mode, SelectionMode::Manual) {
                if count > 0 {
                    self.projects.highlight = Some((highlight + 1) % count);
                    self.projects.selection_mode = SelectionMode::Cycling { last_press: now };
                    self.needs_redraw = true;
                }
                return true;
            }
            // Selection mode owns Ctrl-E/Ctrl-D before tab or terminal
            // handling. Both act on the *highlighted* named project without
            // selecting it, and only when Layer 2's projection offers them;
            // on Default or `+ New Project` they do nothing.
            if key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char('e') | KeyCode::Char('d'))
            {
                if key.code == KeyCode::Char('e') {
                    self.open_highlighted_editor(highlight);
                } else {
                    self.confirm_highlighted_delete(highlight);
                }
                self.needs_redraw = true;
                return true;
            }
            if key.modifiers == KeyModifiers::SHIFT
                && matches!(key.code, KeyCode::Left | KeyCode::Right)
                && !self.project_empty()
                && self
                    .active_tab()
                    .last_overview_hlayout
                    .is_some_and(|layout| layout.overflows())
            {
                return false;
            }
            match super::super::keymap::map_project_selection_key(key) {
                super::super::keymap::ProjectSelectionKey::Previous => {
                    self.projects.highlight = Some(highlight.saturating_sub(1))
                }
                super::super::keymap::ProjectSelectionKey::Next => {
                    self.projects.highlight = Some((highlight + 1).min(count + 1))
                }
                super::super::keymap::ProjectSelectionKey::Cancel => self.projects.highlight = None,
                super::super::keymap::ProjectSelectionKey::Confirm => {
                    self.confirm_project_selection(key.code == KeyCode::Enter);
                }
                _ => {}
            }
            return true;
        }
        // Empty projects have no command/PTY target. They keep the tab affordance
        // and navigation available without routing into a hidden project's tab.
        if self.project_empty() {
            if key.code == KeyCode::Char('x') {
                if let Some(id) = self.projects.projection.selected {
                    if self
                        .projects
                        .projection
                        .entry(Some(id))
                        .is_some_and(|entry| {
                            !matches!(
                                &entry.status,
                                crate::data::instance_snapshot::ProjectEntryStatus::Ready
                            )
                        })
                    {
                        self.project_operation(ProjectRequest::Close { project_id: id });
                        return true;
                    }
                }
            }
            if key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL {
                self.project_shortcut();
            } else if key.code == KeyCode::Enter
                || (key.code == KeyCode::Char('t') && key.modifiers == KeyModifiers::CONTROL)
            {
                if self.projects.projection.selected.is_some() {
                    if let Some(status) = self
                        .projects
                        .projection
                        .entry(self.projects.projection.selected)
                        .map(|entry| entry.status.clone())
                    {
                        match status {
                            crate::data::instance_snapshot::ProjectEntryStatus::Ready => {
                                self.offer_project_tab()
                            }
                            crate::data::instance_snapshot::ProjectEntryStatus::NeedsApproval => {
                                self.status_bar.text =
                                    "Project metadata needs approval before opening a tab".into()
                            }
                            crate::data::instance_snapshot::ProjectEntryStatus::Unavailable {
                                message,
                                ..
                            } => self.status_bar.text = message,
                        }
                    }
                } else {
                    super::super::key_handler::tab::handle(
                        self,
                        super::super::keymap::Action::OpenNewTabDialog,
                    );
                }
            } else if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
                self.active_dialog = Some(Dialog::QuitConfirm);
            }
            return true;
        }
        false
    }

    fn confirm_project_selection(&mut self, allow_new: bool) {
        self.projects.cancel_cycle();
        let Some(highlight) = self.projects.highlight else {
            return;
        };
        let targets = self.projects.projection.strip_targets();
        let project_id = match targets.get(highlight) {
            Some(StripTarget::Squad) => {
                self.select_squad_project();
                return;
            }
            Some(StripTarget::NewProject) if allow_new => {
                self.open_project_wizard();
                return;
            }
            Some(StripTarget::Default) => None,
            Some(StripTarget::Named(id)) => Some(*id),
            _ => return,
        };
        self.leave_squad_project();
        self.project_operation(ProjectRequest::Select { project_id });
    }

    /// A left click on the project strip: the same selection as moving the
    /// highlight there and pressing Enter (`+ new project` opens the wizard,
    /// Squad shows its tab group).
    pub fn click_strip_target(&mut self, target: usize) {
        if self.projects.busy() || self.projects.modal() || self.active_dialog.is_some() {
            return;
        }
        self.projects.highlight = Some(target);
        self.confirm_project_selection(true);
        self.needs_redraw = true;
    }

    /// Selection boundary for the daemon-held Squad tab set.
    pub fn select_squad_project(&mut self) {
        self.projects.highlight = None;
        self.projects.cancel_cycle();
        self.enter_squad_project(true);
        self.needs_redraw = true;
    }

    pub fn poll_project_selection(&mut self, now: Instant) {
        if self.projects.highlight.is_none()
            || self.active_dialog.is_some()
            || self.projects.modal()
            || self.projects.busy()
        {
            self.projects.cancel_cycle();
            return;
        }
        if let SelectionMode::Cycling { last_press } = self.projects.selection_mode {
            if now.saturating_duration_since(last_press) > Duration::from_secs(1) {
                self.confirm_project_selection(false);
            }
        }
    }

    /// The highlighted named project's entry, if the projection offers
    /// `action` for it. Default and `+ New Project` have no such entry.
    fn highlighted_offering(
        &self,
        highlight: usize,
        action: ProjectManagementAction,
    ) -> Option<&crate::data::instance_snapshot::ProjectEntry> {
        self.projects
            .projection
            .entries
            .get(highlight)
            .filter(|entry| entry.id.is_some() && entry.actions.is_available(action))
    }

    fn open_highlighted_editor(&mut self, highlight: usize) {
        let Some(project_id) = self
            .highlighted_offering(highlight, ProjectManagementAction::OpenEditor)
            .and_then(|entry| entry.id)
        else {
            // A named project whose record cannot be read has no editor;
            // show Layer 2's repair diagnostic instead of doing nothing.
            if let Some(entry) = self
                .projects
                .projection
                .entries
                .get(highlight)
                .filter(|entry| entry.id.is_some())
            {
                if let crate::data::instance_snapshot::ProjectEntryStatus::Unavailable {
                    message,
                    ..
                } = &entry.status
                {
                    let text = format!("{}: {message}", entry.name);
                    self.status_bar.text = text.clone();
                    self.projects.error = Some(text);
                }
            }
            return;
        };
        self.projects.error = None;
        self.project_operation_as(
            ProjectRequest::EditorOpen { project_id },
            PendingOp::EditorOpen,
        );
    }

    fn confirm_highlighted_delete(&mut self, highlight: usize) {
        let Some(entry) = self.highlighted_offering(highlight, ProjectManagementAction::Delete)
        else {
            return;
        };
        let (Some(project_id), Some(revision)) = (entry.id, entry.revision.clone()) else {
            return;
        };
        let dialog = ProjectDeleteConfirm {
            project_id,
            name: entry.name.clone(),
            revision,
            hint: entry
                .actions
                .get(ProjectManagementAction::Delete)
                .map(|a| a.hint.clone())
                .unwrap_or_default(),
            repos: entry
                .repos
                .iter()
                .map(|r| format!("{} — {}", r.slug, r.root_display))
                .collect(),
            delete_focused: false,
            error: None,
        };
        self.projects.error = None;
        self.projects.delete = Some(dialog);
    }

    fn editor_key(&mut self, key: KeyEvent) {
        let Some(editor) = self.projects.editor.as_mut() else {
            return;
        };
        let project_id = editor.project_id;
        self.needs_redraw = true;
        match editor.key(key) {
            EditorAction::None => {}
            EditorAction::Close => self.projects.editor = None,
            EditorAction::Preview => {
                let candidate = editor.draft.clone();
                self.project_operation_as(
                    ProjectRequest::EditorPreview {
                        project_id,
                        candidate,
                    },
                    PendingOp::EditorPreview,
                );
            }
            EditorAction::Save => {
                let candidate = editor.draft.clone();
                self.project_operation_as(
                    ProjectRequest::EditorSave {
                        project_id,
                        candidate,
                    },
                    PendingOp::EditorSave,
                );
            }
            EditorAction::Approve { revision } => {
                editor.notice = None;
                self.project_operation_as(
                    ProjectRequest::Approve {
                        project_id,
                        revision,
                    },
                    PendingOp::Approve,
                );
            }
        }
    }

    /// Route a reply to the editor or deletion dialog that asked for it.
    /// Returns the reply when it belongs to another flow.
    fn editor_reply(&mut self, op: PendingOp, result: ProjectResult) -> Option<ProjectResult> {
        match (op, result) {
            (
                PendingOp::EditorOpen,
                ProjectResult::Ok {
                    response: ProjectResponse::Editor { baseline },
                },
            ) => {
                match self.projects.editor.as_mut() {
                    // Reopened after approval: start a fresh draft.
                    Some(editor) if editor.project_id == baseline.project_id => {
                        let notice = editor.notice.take();
                        *editor = ProjectEditor::new(*baseline);
                        editor.notice = notice;
                    }
                    _ => self.projects.editor = Some(ProjectEditor::new(*baseline)),
                }
                None
            }
            (
                PendingOp::EditorPreview,
                ProjectResult::Ok {
                    response: ProjectResponse::EditorPreview { preview },
                },
            ) => {
                let refresh = self
                    .projects
                    .editor
                    .as_mut()
                    .map(|editor| (editor.project_id, editor.previewed(preview)));
                if let Some((project_id, true)) = refresh {
                    // Another save landed first: fetch the newer baseline
                    // without replacing the draft, so `r` can review it.
                    self.project_operation_as(
                        ProjectRequest::EditorOpen { project_id },
                        PendingOp::EditorRefresh,
                    );
                }
                None
            }
            (
                PendingOp::EditorRefresh,
                ProjectResult::Ok {
                    response: ProjectResponse::Editor { baseline },
                },
            ) => {
                if let Some(editor) = self.projects.editor.as_mut() {
                    if editor.project_id == baseline.project_id {
                        editor.baseline_refreshed(*baseline);
                    }
                }
                None
            }
            (
                PendingOp::EditorSave,
                ProjectResult::Ok {
                    response: ProjectResponse::EditorSave { result },
                },
            ) => {
                match result {
                    ProjectBatchSave::Saved { baseline, .. } => {
                        self.status_bar.text = format!("Saved project {}", baseline.name);
                        self.projects.editor = None;
                        self.refresh_project_projection();
                    }
                    ProjectBatchSave::Refused { issues, baseline } => {
                        if let Some(editor) = self.projects.editor.as_mut() {
                            editor.refused(issues, baseline.map(|b| *b));
                        }
                    }
                }
                None
            }
            (
                PendingOp::Approve,
                ProjectResult::Ok {
                    response: ProjectResponse::Project { .. } | ProjectResponse::Done,
                },
            ) => {
                self.refresh_project_projection();
                if let Some(editor) = self.projects.editor.as_mut() {
                    editor.notice = Some("Approved. The project is available again.".into());
                    let project_id = editor.project_id;
                    self.project_operation_as(
                        ProjectRequest::EditorOpen { project_id },
                        PendingOp::EditorOpen,
                    );
                }
                None
            }
            (
                PendingOp::Delete,
                ProjectResult::Ok {
                    response: ProjectResponse::Done,
                },
            ) => {
                if let Some(dialog) = self.projects.delete.take() {
                    self.status_bar.text = format!("Deleted project {}", dialog.name);
                }
                self.refresh_project_projection();
                None
            }
            (
                PendingOp::EditorOpen
                | PendingOp::EditorRefresh
                | PendingOp::EditorPreview
                | PendingOp::EditorSave
                | PendingOp::Approve
                | PendingOp::Delete,
                ProjectResult::Error {
                    code,
                    message,
                    issues,
                },
            ) => {
                if op == PendingOp::Delete {
                    if let Some(dialog) = self.projects.delete.as_mut() {
                        let mut error =
                            operation_error(&code, &message, &issues, IssueLabels::Plain);
                        if let Some(step) = crate::data::project::ProjectErrorCode::from_wire(&code)
                            .and_then(crate::frontend::tui::project_remediation::delete_remediation)
                        {
                            error.push('\n');
                            error.push_str(step);
                        }
                        dialog.error = Some(error);
                        return None;
                    }
                } else if let Some(editor) = self.projects.editor.as_mut() {
                    // A failed operation needs the scrollable review, not a
                    // clipped one-line notice. Keep the entire draft intact,
                    // and mark each issue on its own field.
                    let refused = std::iter::once(crate::data::project::ProjectEditorIssue {
                        code: crate::data::project::ProjectErrorCode::from_wire(&code).unwrap_or(
                            crate::data::project::ProjectErrorCode::ProjectOperationUnavailable,
                        ),
                        field: crate::data::project::ProjectEditorField::General,
                        message,
                    })
                    .chain(
                        issues
                            .into_iter()
                            .map(|i| crate::data::project::ProjectEditorIssue {
                                code: i.code,
                                field: project_wizard::editor_field(i.field),
                                message: i.message,
                            }),
                    )
                    .collect();
                    editor.refused(refused, None);
                    return None;
                }
                let error = operation_error(&code, &message, &issues, IssueLabels::Plain);
                self.status_bar.text = error.clone();
                self.projects.error = Some(error);
                None
            }
            (_, other) => Some(other),
        }
    }

    pub fn refresh_project_projection(&mut self) {
        let highlighted_project = self.projects.highlight.and_then(|index| {
            self.projects
                .projection
                .entries
                .get(index)
                .map(|entry| entry.id)
        });
        let highlighted_plus =
            self.projects.highlight == Some(self.projects.projection.entries.len());
        let highlighted_squad =
            self.projects.highlight == Some(self.projects.projection.entries.len() + 1);
        let mut projection = self.backend.projects();
        projection.squad = self.squad_projection();
        // Local backends deliberately leave presentation-owned attention to us.
        for entry in &mut projection.entries {
            let local = self
                .tabs
                .iter()
                .filter(|tab| {
                    self.backend
                        .tab_id(&tab.session_id)
                        .is_some_and(|id| entry.tabs.contains(&id))
                })
                .filter(|tab| {
                    tab.stuck || self.pending_dialog_requests.contains_key(&tab.session_id)
                })
                .count() as u32;
            entry.attention = entry.attention.max(local);
        }
        let selection_changed = projection.selected != self.projects.projection.selected;
        if projection != self.projects.projection {
            self.needs_redraw = true;
        }
        self.projects.projection = projection;
        if self.projects.highlight.is_some() {
            self.projects.highlight = Some(if highlighted_squad {
                self.projects.projection.entries.len() + 1
            } else if highlighted_plus {
                self.projects.projection.entries.len()
            } else {
                highlighted_project
                    .and_then(|id| {
                        self.projects
                            .projection
                            .entries
                            .iter()
                            .position(|entry| entry.id == id)
                    })
                    .unwrap_or_else(|| {
                        self.projects
                            .projection
                            .entries
                            .iter()
                            .position(|entry| entry.id == self.projects.projection.selected)
                            .unwrap_or(0)
                    })
            });
        }
        let visible = self.visible_tab_indices();
        if (selection_changed && !self.squad_selected()) || !visible.contains(&self.active_tab) {
            let last = self
                .projects
                .projection
                .entry(self.projects.projection.selected)
                .and_then(|e| e.last_tab.as_ref());
            if let Some(idx) = visible
                .iter()
                .copied()
                .find(|i| self.backend.tab_id(&self.tabs[*i].session_id).as_ref() == last)
                .or_else(|| visible.first().copied())
            {
                self.active_tab = idx;
            }
            self.focus = Focus::CommandBox;
            self.command_input.set_text("");
            self.suggestion_row.clear();
        }
    }

    pub fn poll_project_operations(&mut self) {
        let reply = match self.projects.pending.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(reply)) => reply,
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                Reply::Operation(ProjectResult::error(
                    ProjectErrorCode::ProjectUnavailable,
                    "The project operation stopped before returning a result",
                ))
            }
            _ => return,
        };
        self.projects.pending = None;
        self.needs_redraw = true;
        let op = std::mem::replace(&mut self.projects.pending_op, PendingOp::Other);
        let reply = match reply {
            Reply::Operation(result) if op != PendingOp::Other => {
                match self.editor_reply(op, result) {
                    Some(result) => Reply::Operation(result),
                    None => return,
                }
            }
            other => other,
        };
        match reply {
            Reply::Operation(ProjectResult::Error {
                code,
                message,
                issues,
            }) => {
                let error = operation_error(&code, &message, &issues, IssueLabels::WizardField);
                if let Some(wizard) = self.projects.wizard.as_mut() {
                    wizard.error = Some(error);
                } else {
                    self.status_bar.text = error.clone();
                    self.projects.error = Some(error);
                }
            }
            Reply::Operation(ProjectResult::Ok { response }) => match response {
                ProjectResponse::Validation { validation } => {
                    if let Some(wizard) = self.projects.wizard.as_mut() {
                        wizard.validation = Some(validation);
                        wizard.error = None;
                    }
                }
                ProjectResponse::Project { project, next } => {
                    let created = self.projects.wizard.is_some();
                    if let Some(wizard) = self.projects.wizard.as_mut() {
                        wizard.created = Some(project.id);
                        wizard.offer_audit = next.contains(&ProjectNextStep::RefreshAudit);
                        wizard.error = None;
                        wizard.go(Page::Created);
                    }
                    self.projects.highlight = None;
                    self.refresh_project_projection();
                    if created {
                        self.open_empty_selected_project_tab();
                    }
                }
                ProjectResponse::Selected { focus_tab } => {
                    self.projects.error = None;
                    self.refresh_project_projection();
                    if let Some(idx) = focus_tab.and_then(|id| {
                        self.tabs.iter().position(|tab| {
                            self.backend.tab_id(&tab.session_id) == Some(id.clone())
                        })
                    }) {
                        self.active_tab = idx;
                    }
                    self.projects.highlight = None;
                    // Switching never opens a tab: a project whose tabs were
                    // all closed stays in its empty state until the user asks.
                }
                ProjectResponse::Done => self.refresh_project_projection(),
                _ => {}
            },
            Reply::Tab { result: Err(error) } => {
                if self.projects.wizard.is_none() {
                    self.status_bar.text = error.to_string();
                    self.projects.error = Some(error.to_string());
                }
                if let Some(wizard) = self.projects.wizard.as_mut() {
                    wizard.error = Some(error.to_string());
                }
            }
            Reply::Tab { result: Ok(opened) } => {
                let keep_created = self
                    .projects
                    .wizard
                    .as_ref()
                    .is_some_and(|w| w.page == Page::Created);
                let (tab, startup) = Tab::from_opened(opened);
                self.tabs.push(tab);
                self.active_tab = self.tabs.len() - 1;
                if keep_created {
                    self.projects.wizard.as_mut().unwrap().first_tab_opened = true;
                } else {
                    self.projects.wizard = None;
                }
                self.refresh_project_projection();
                self.bind_startup(self.active_tab, startup, Self::new_tab_pty_size());
            }
        }
    }
}

/// Leave at least one content column, even on tiny terminals.
pub fn project_strip_width(width: u16, visible: bool, selecting: bool, longest_name: usize) -> u16 {
    if !visible {
        return 0;
    }
    let desired = if selecting {
        let width = longest_name.saturating_add(5).max(17);
        width.saturating_add(usize::from(width.is_multiple_of(2)))
    } else {
        7
    };
    let available = if selecting && width >= 40 {
        width.saturating_sub(20)
    } else {
        width.saturating_sub(1)
    };
    let capped = desired.min(available as usize);
    capped.saturating_sub(usize::from(capped > 1 && capped.is_multiple_of(2))) as u16
}

#[cfg(test)]
mod tests;
