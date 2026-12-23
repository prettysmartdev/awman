//! Pure-presentation dialog widgets for the TUI.
//!
//! Each dialog captures keyboard input while open, renders centered in the
//! terminal, and returns a typed Layer 2 enum value when the user responds.
//! Cancellable with Esc.

pub(crate) mod config_edit;
pub(crate) mod host_settings;
pub(crate) mod project_editor;
pub(crate) mod project_wizard;
pub mod squad_task_editor;
pub use crate::data::config::show::{ConfigShowRejectedEdit, ConfigShowRow};
pub use crate::data::dialog::*;

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::command::commands::squad::commands::SquadConfirmDecision;
use crate::command::dispatch::frontend_action::FrontendAction;
use crate::data::prompt::Prompt;
use crate::frontend::tui::text_edit::TextEdit;

/// Title of the `Ctrl-T` New Tab dialog.
pub(crate) const NEW_TAB_DIALOG_TITLE: &str = "New Tab";

/// The active dialog state stored in `App`.
pub enum Dialog {
    YesNo {
        title: String,
        body: String,
    },
    TextInput {
        title: String,
        prompt: String,
        editor: TextEdit,
    },
    MultilineInput {
        title: String,
        prompt: String,
        editor: TextEdit,
    },
    /// Masked input (WI 0149). Not a `TextEdit`: the buffer is zeroized on
    /// drop and has no cursor movement, so nothing about it is worth keeping.
    SecretInput {
        title: String,
        prompt: String,
        buffer: SecretBuffer,
    },
    ListPicker {
        title: String,
        items: Vec<String>,
        selected: usize,
    },
    WorkflowControlBoard(WorkflowControlBoardState),
    WorkflowYoloCountdown(WorkflowYoloCountdownState),
    /// The engine's close grace countdown for the active tab's finished
    /// run, shown like the yolo countdown. The engine ticks it; Esc only
    /// hides it in this TUI.
    TabClosing(TabClosingState),
    WorkflowStepConfirm(WorkflowStepConfirmState),
    MountScope(MountScopeState),
    /// The `Ctrl-Q` work-queue panel and its item body view (WI 0143).
    QueuePanel(crate::frontend::tui::queue::QueuePanelState),
    /// Release or cancel the lease of a work-item tab being closed mid-run.
    LeaseCloseConfirm(crate::frontend::tui::queue::LeaseCloseState),
    QuitConfirm,
    CloseTabConfirm,
    WorkflowCancelConfirm,
    ConfigShow(ConfigShowState),
    /// Task detail for the squad tab (WI 0102). Kept live by
    /// `App::tick_all_tabs` from the active squad tab's snapshot. Run history
    /// lives in its own modal (`SquadTaskHistory`), reached with `h`.
    SquadTaskDetail(SquadDetailState),
    /// Run history for one squad task, in a modal of its own so a long task
    /// description can never push the history off the bottom of the detail
    /// modal. Opened with `h` from the card grid or from the detail modal.
    SquadTaskHistory(SquadHistoryState),
    /// Confirmation before removing the task identified by its immutable ID.
    SquadRemoveConfirm {
        name: String,
        task_id: crate::data::ids::TaskId,
    },
    /// Confirmation before triggering, cancelling or pausing a squad task
    /// from the card grid or the detail modal.
    ///
    /// Everything the modal says is `prompt`'s: Layer 2 built it
    /// (`SquadCommand::confirm_prompt`) and Layer 2 knows which command
    /// `action` dispatches to. This dialog holds the two facts the frontend
    /// does own — which task, and which answer a keypress is.
    SquadActionConfirm {
        task_id: crate::data::ids::TaskId,
        run_id: Option<crate::data::ids::RunId>,
        action: FrontendAction,
        prompt: Prompt<SquadConfirmDecision>,
    },
    /// Confirmation before enabling squad in the global config or starting
    /// the daemon. Each flag describes the change the user is accepting.
    SquadStartConfirm {
        enable_config: bool,
        start_daemon: bool,
    },
    Loading {
        title: String,
    },
    Custom {
        title: String,
        body: String,
        keys: Vec<(char, String)>,
        /// What Esc is called, as Layer 2 named it.
        dismiss_label: String,
    },
    Review(ReviewState),
    /// The unified branch/worktree name editor (WI 0172): every repository's
    /// fields in one scrollable list, one field edited inline at a time.
    NamingEditor(NamingEditorState),
    HostSettings(host_settings::HostSettingsState),
    /// A scrolling keyed prompt; retains Custom's single-key Enter convention.
    Keyed(ReviewState),
    /// Unrecoverable startup error (e.g. an invalid `runtime:` value in the
    /// global config). The only action is quitting: Enter, Esc, and Ctrl-C
    /// all exit the TUI.
    FatalError {
        title: String,
        body: String,
    },
    /// One-shot informational modal with no command thread behind it: Enter and
    /// Esc simply dismiss it (e.g. a new tab that could not open).
    Notice {
        title: String,
        body: String,
    },
}

/// The TUI's own view of a running yolo countdown, derived each tick from
/// the tab's (or focused slot's) countdown state. The engine never asks it
/// as a question: it shows the countdown and lets the user cancel it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabClosingState {
    /// How the run ended, as the user reads it ("Completed").
    pub outcome: String,
    pub remaining_secs: u64,
}

pub struct WorkflowYoloCountdownState {
    pub step_name: String,
    pub remaining_secs: u64,
    /// Why the countdown runs; selects the wording.
    pub kind: crate::data::workflow_state::CountdownKind,
}

/// The typed characters of a [`Dialog::SecretInput`]. Append-only editing, a
/// redacted `Debug`, and a best-effort overwrite of the buffer when dropped
/// (cancel, submit, or the dialog being replaced).
pub struct SecretBuffer {
    text: crate::engine::auth::credential::SecretString,
}

impl Default for SecretBuffer {
    fn default() -> Self {
        Self {
            text: crate::engine::auth::credential::SecretString::input_buffer(),
        }
    }
}

impl SecretBuffer {
    pub fn insert_char(&mut self, ch: char) {
        self.text.push_char(ch);
    }

    pub fn backspace(&mut self) {
        self.text.pop_char();
    }

    /// Number of characters typed, for drawing one `•` each.
    pub fn len(&self) -> usize {
        self.text.expose().chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.expose().is_empty()
    }

    /// Move the typed value out as a `SecretString`, leaving the buffer empty.
    pub fn take(&mut self) -> crate::engine::auth::credential::SecretString {
        std::mem::replace(
            &mut self.text,
            crate::engine::auth::credential::SecretString::input_buffer(),
        )
    }
}

impl std::fmt::Debug for SecretBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretBuffer(<redacted>)")
    }
}

/// State for the squad task-detail modal (WI 0102). `name` is the identity
/// used by `tick_all_tabs` to refresh `task` from the tab snapshot each tick.
/// Run history is not part of this modal — see `SquadHistoryState`.
#[derive(Debug, Clone)]
pub struct SquadDetailState {
    pub name: String,
    pub task: crate::data::fs::task_store::Task,
}

/// State for the squad run-history modal. `name` is the task whose runs are
/// shown, and the identity `tick_all_tabs` refreshes `runs` against;
/// `selected` is the highlighted row, moved with the arrow keys (the table
/// scrolls to keep it in view). `from_detail` records where the modal was
/// opened from: Esc reopens the detail modal only when the user came from it,
/// and simply closes when the modal was opened straight from the card grid.
/// `run_detail` is the per-run modal Enter opens over the table; while it is
/// up, the arrow keys scroll it and Esc returns to the table.
#[derive(Debug, Clone)]
pub struct SquadHistoryState {
    pub name: String,
    pub task_id: crate::data::ids::TaskId,
    pub loaded: bool,
    pub runs: Vec<crate::data::fs::task_store::Run>,
    pub selected: usize,
    pub from_detail: bool,
    pub run_detail: Option<SquadRunDetailState>,
}

/// State for the per-run detail modal stacked over the run history: the run
/// itself (refreshed by id while the history stays live) and how far its
/// reason/error text is scrolled. `max_scroll` is written by the renderer —
/// the only place the wrapped line count is known — so the scroll keys stop
/// at the last line instead of running on into blank space.
#[derive(Debug, Clone)]
pub struct SquadRunDetailState {
    pub run: crate::data::fs::task_store::Run,
    pub scroll: usize,
    pub max_scroll: std::cell::Cell<usize>,
    pub workflow: RunWorkflowLoad,
    pub hscroll: usize,
    pub max_hscroll: std::cell::Cell<usize>,
}

#[derive(Debug, Clone)]
pub enum RunWorkflowLoad {
    Loading,
    Loaded(crate::data::fs::RunWorkflow),
    Failed(String),
}

/// Render-measured inspector viewport.
#[derive(Default)]
pub struct ConfigInspector {
    pub offset: std::cell::Cell<usize>,
    pub max_offset: std::cell::Cell<usize>,
    pub page_rows: std::cell::Cell<usize>,
}

impl ConfigInspector {
    pub fn page(&self, down: bool) {
        let step = self.page_rows.get().saturating_sub(1).max(1);
        self.offset.set(if down {
            self.offset
                .get()
                .saturating_add(step)
                .min(self.max_offset.get())
        } else {
            self.offset.get().saturating_sub(step)
        });
    }
}

pub struct ConfigShowState {
    pub rows: Vec<ConfigShowRow>,
    pub selected: usize,
    pub editing: bool,
    pub edit_column: usize,
    pub editor: TextEdit,
    /// In-progress Ctrl+N add-entry flow, if any. While `Some`,
    /// `editing` is also true so text input routes to `editor`.
    pub new_entry: Option<NewMapEntryPhase>,
    /// Why the last save attempt was rejected. Rendered in the dialog until
    /// the user cancels the edit or starts a new one.
    pub error: Option<String>,
    /// The project draft changed its setup source or primary since the rows
    /// were computed: rows whose `meta.context_dependent` is set show their
    /// help as pending validation (WI 0166).
    pub context_pending: bool,
    /// The key line, when the owner names the keys itself (the project
    /// editor names only what the selected row allows).
    pub key_hints: Option<String>,
    pub inspector: ConfigInspector,
}

impl ConfigShowState {
    /// Members follow their header in the command's row projection. Use the
    /// nearest header so separate maps or lists keep their own editors.
    pub(crate) fn selected_header(&self) -> Option<(usize, &ConfigShowRow)> {
        self.rows
            .get(..=self.selected)?
            .iter()
            .enumerate()
            .rev()
            .find(|(_, row)| row.shape.is_header())
    }

    /// The selected scope is the global column.
    pub(crate) fn global_column(&self) -> bool {
        self.edit_column == 0
    }

    /// A row's typed value in the selected scope (`None` when the scope does
    /// not set it, or for a sensitive key, which carries no typed values).
    pub(crate) fn typed_in_scope<'a>(
        &self,
        row: &'a ConfigShowRow,
    ) -> Option<&'a serde_json::Value> {
        if self.global_column() {
            row.typed.global.as_ref()
        } else {
            row.typed.repo.as_ref()
        }
    }

    /// The display cell of a row in the selected scope.
    pub(crate) fn display_in_scope<'a>(&self, row: &'a ConfigShowRow) -> &'a str {
        if self.global_column() {
            &row.global
        } else {
            &row.repo
        }
    }

    /// Whether the selected scope's file may hold the selected collection,
    /// by the config schema's file admission (the command rechecks on save).
    fn scope_admits_collection(&self) -> bool {
        use crate::data::config::fields::{self, FileKind};
        let Some(path) = self.selected_header().and_then(|(_, header)| {
            header
                .meta
                .collection
                .clone()
                .or(Some(header.field.clone()))
        }) else {
            return false;
        };
        let kind = if self.global_column() {
            FileKind::Global
        } else {
            FileKind::Repo
        };
        fields::resolve_header(&path).is_some_and(|header| kind.admits(header.key.scope))
    }

    /// Whether Ctrl+N adds a member or entry from the selected row. Map rows
    /// from a producer that sends no capabilities keep their old add flow;
    /// list edits need Layer 2's typed values and capabilities.
    pub(crate) fn add_allowed(&self) -> bool {
        use crate::data::config::show::ConfigRowKind;
        let (Some(row), Some((_, header))) = (self.rows.get(self.selected), self.selected_header())
        else {
            return false;
        };
        match row.shape {
            ConfigRowKind::MapHeader { .. } | ConfigRowKind::MapEntry => {
                header.meta == Default::default() || header.meta.capabilities.add_member
            }
            ConfigRowKind::ListHeader { .. } | ConfigRowKind::ListEntry => {
                header.meta.capabilities.add_member && self.scope_admits_collection()
            }
            ConfigRowKind::Scalar | ConfigRowKind::ObjectHeader => false,
        }
    }

    /// Whether `d` removes the selected list entry from the selected scope.
    pub(crate) fn entry_remove_allowed(&self) -> bool {
        use crate::data::config::show::ConfigRowKind;
        self.rows.get(self.selected).is_some_and(|row| {
            row.shape == ConfigRowKind::ListEntry
                && (row.meta.capabilities.remove_override || row.meta.capabilities.set)
                && self.typed_in_scope(row).is_some()
                && self.scope_admits_collection()
        })
    }

    /// Whether `u` removes the selected scope's override of a list or map
    /// member (the whole list key or member key), so it inherits again.
    pub(crate) fn unset_allowed(&self) -> bool {
        use crate::data::config::show::ConfigRowKind;
        self.rows.get(self.selected).is_some_and(|row| {
            matches!(
                row.shape,
                ConfigRowKind::ListHeader { .. } | ConfigRowKind::MapEntry
            ) && row.meta.capabilities.remove_override
                && self.typed_in_scope(row).is_some()
                && (row.shape != ConfigRowKind::MapEntry
                    || if self.global_column() {
                        row.global_writable
                    } else {
                        row.repo_writable
                    })
                && (row.shape == ConfigRowKind::MapEntry || self.scope_admits_collection())
        })
    }
}

/// Phase of a Ctrl+N add-entry flow in the config dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewMapEntryPhase {
    /// Typing the new map key.
    Key,
    /// Typing the comma-separated model list for the confirmed key.
    Value { key: String },
    /// Typing a new list entry. Single-phase:
    /// only the entry text is needed; its index is assigned
    /// automatically by appending.
    ListEntry,
}

/// Compute a centered rect for a dialog.
pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let popup_layout = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(popup_layout[1])[1]
}

/// The key hint for a Layer 2 choice key, as `[Enter]` or `[y]`. Layer 2
/// labels never name keys (cli.md), so every frontend draws the key itself;
/// `'\n'` is the Enter choice, as in the CLI and web prompts.
pub(crate) fn key_hint(key: char) -> String {
    match key {
        '\n' => "[Enter]".to_string(),
        key => format!("[{key}]"),
    }
}

/// Compute a fixed-size centered rect.
pub fn centered_fixed(cols: u16, rows: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(cols) / 2;
    let y = area.y + area.height.saturating_sub(rows) / 2;
    Rect::new(x, y, cols.min(area.width), rows.min(area.height))
}

/// Render a dialog frame with the given title and border color.
/// Returns the padded inner area (1-cell horizontal padding, 1-row vertical
/// padding inside the border) so dialog content doesn't touch the frame.
pub fn render_dialog_frame(title: &str, color: Color, area: Rect, frame: &mut Frame) -> Rect {
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color))
        .border_type(ratatui::widgets::BorderType::Rounded);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // Add padding: 1 col each side, 1 row top/bottom
    Rect {
        x: inner.x.saturating_add(1),
        y: inner.y.saturating_add(1),
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(2),
    }
}

/// Render the YesNo dialog.
///
/// Sizes dynamically: width grows to fit the longest body line (clamped to a
/// usable range) and height grows to fit the body, a blank-line separator,
/// and the hint row. Body wraps so content is never silently clipped.
pub fn render_yes_no(title: &str, body: &str, area: Rect, frame: &mut Frame) {
    let max_w = area.width.saturating_sub(6).max(40);
    let max_body_w = body
        .lines()
        .map(unicode_width::UnicodeWidthStr::width)
        .max()
        .unwrap_or(0) as u16;
    // +6 = 2 borders + 2 padding + 2 leading-space margin used in the hint.
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    let width = max_body_w.saturating_add(6).max(50).max(title_w).min(max_w);
    // Body lines (after wrapping at content width), blank separator, hint.
    let inner_w = width.saturating_sub(4) as usize; // subtract borders+padding
    let wrapped_lines: usize = body
        .lines()
        .map(|line| {
            let w = unicode_width::UnicodeWidthStr::width(line);
            if inner_w == 0 || w == 0 {
                1
            } else {
                w.div_ceil(inner_w)
            }
        })
        .sum();
    let body_h = wrapped_lines as u16;
    // The dialog frame costs 4 rows (two borders + a row of padding each
    // side), and the content is `body_h` rows plus a blank separator plus the
    // key-hint row. Anything less than `body_h + 6` clips the hint off the
    // bottom — which is exactly the row a user needs to know that `y`/`n`/Esc
    // are the answers. `.max(8)` keeps a one-line body's dialog from looking
    // cramped.
    let height = (body_h + 6).min(area.height.saturating_sub(2)).max(8);
    let dialog_area = centered_fixed(width, height, area);
    let inner = render_dialog_frame(title, Color::Yellow, dialog_area, frame);
    let text = format!("{body}\n\n  [y] Yes   [n] No   [Esc] Cancel");
    frame.render_widget(
        Paragraph::new(text).wrap(ratatui::widgets::Wrap { trim: false }),
        inner,
    );
}

/// Render the quit confirmation dialog (single tab).
pub fn render_quit_confirm(area: Rect, frame: &mut Frame) {
    let keys = "Press Ctrl-C again to quit awman\n\n[Esc] cancel";
    render_frontend_prompt("quit_confirm", keys, (56, 9), area, frame);
}

/// Render the close-tab confirmation dialog (multiple tabs).
pub fn render_close_tab_confirm(area: Rect, frame: &mut Frame) {
    let keys = "Press Ctrl-C again to quit awman\nPress Ctrl-T to close this tab\n\n[Esc] cancel";
    render_frontend_prompt("close_tab_confirm", keys, (60, 10), area, frame);
}

/// Render the workflow-cancel confirmation dialog (Ctrl+C while a workflow
/// is running).
pub fn render_workflow_cancel_confirm(area: Rect, frame: &mut Frame) {
    let keys = "[y] cancel execution   [Ctrl-T] close tab   [n / Esc] keep running";
    render_frontend_prompt("workflow_cancel_confirm", keys, (64, 11), area, frame);
}

/// Render a core [`crate::command::prompts::frontend_prompt`] followed by the
/// TUI's own key hints, which name the keys this frontend binds.
fn render_frontend_prompt(kind: &str, keys: &str, size: (u16, u16), area: Rect, frame: &mut Frame) {
    let prompt = crate::command::prompts::frontend_prompt(kind).unwrap();
    let width = size.0.min(area.width.saturating_sub(4).max(40));
    let dialog_area = centered_fixed(width, size.1, area);
    let inner = render_dialog_frame(&prompt.title, Color::Yellow, dialog_area, frame);
    let text = format!("{}\n\n{keys}", prompt.body);
    frame.render_widget(
        Paragraph::new(text).wrap(ratatui::widgets::Wrap { trim: false }),
        inner,
    );
}

/// State for [`Dialog::Review`]. `scroll` is the first visible wrapped body
/// row; the renderer publishes `max_scroll` (it alone knows the wrapped
/// height). Until the first render `max_scroll` is `usize::MAX`, so a gated
/// key cannot be accepted before the user has seen anything.
#[derive(Debug)]
pub struct ReviewState {
    pub request: ReviewRequest,
    pub scroll: usize,
    pub max_scroll: std::cell::Cell<usize>,
    pub satisfied_expanded: bool,
}

impl ReviewState {
    /// Whether the end of the body has been on screen.
    pub fn fully_seen(&self) -> bool {
        self.scroll >= self.max_scroll.get()
    }

    /// Whether pressing `c` answers the dialog now.
    pub fn accepts(&self, c: char) -> bool {
        self.keys.iter().any(|(ch, _)| *ch == c)
            && (!self.gated_keys.contains(&c) || self.fully_seen())
    }
}

impl From<ReviewRequest> for ReviewState {
    fn from(request: ReviewRequest) -> Self {
        Self {
            request,
            scroll: 0,
            max_scroll: std::cell::Cell::new(usize::MAX),
            satisfied_expanded: false,
        }
    }
}
impl std::ops::Deref for ReviewState {
    type Target = ReviewRequest;
    fn deref(&self) -> &Self::Target {
        &self.request
    }
}
impl std::ops::DerefMut for ReviewState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.request
    }
}

/// State for [`Dialog::NamingEditor`]. The draft, its validity and every
/// suggestion are Layer 2's (`request`); this holds only where the user is:
/// the selected field, the first visible list row and the in-progress text
/// of the one field being edited.
///
/// `scroll` is a `Cell` because only the renderer knows how many rows each
/// repository takes: it moves the window to keep the selection on screen,
/// and the position is echoed back to Layer 2 with every answer so that
/// reopening the editor restores it.
pub struct NamingEditorState {
    pub request: NamingEditorRequest,
    pub row: usize,
    pub field: NamingFieldKind,
    pub scroll: std::cell::Cell<usize>,
    pub page_rows: std::cell::Cell<usize>,
    pub inspecting: bool,
    /// The field being edited, prefilled from the draft. `None` while
    /// browsing.
    pub editor: Option<TextEdit>,
    /// A field was committed and Layer 2 has not re-issued the editor yet:
    /// the modal stays on screen (no close/reopen flicker) but takes no
    /// input, and Esc only closes it locally.
    pub awaiting: bool,
}

use crate::data::naming_review::{
    NamingEdit, NamingEditorAction, NamingEditorCursor, NamingEditorRequest, NamingField,
    NamingFieldKind,
};

impl NamingEditorState {
    pub fn new(request: NamingEditorRequest) -> Self {
        let row = request
            .cursor
            .row
            .min(request.review.rows.len().saturating_sub(1));
        Self {
            row,
            field: request.cursor.field,
            scroll: std::cell::Cell::new(request.cursor.scroll),
            page_rows: std::cell::Cell::new(1),
            inspecting: request.cursor.inspecting,
            editor: None,
            awaiting: false,
            request,
        }
    }

    /// The cursor to echo back: the selection and the visible window.
    pub fn cursor(&self) -> NamingEditorCursor {
        NamingEditorCursor {
            row: self.row,
            field: self.field,
            scroll: self.scroll.get(),
            inspecting: self.inspecting,
        }
    }

    pub fn selected(&self) -> Option<&NamingField> {
        self.request.field_at(&self.cursor())
    }

    /// Move the selection `steps` fields through every repository's branch
    /// then worktree, stopping at either end.
    pub fn move_selection(&mut self, steps: i32) {
        let count = self.request.review.rows.len() * 2;
        if count == 0 {
            return;
        }
        let index = self.row * 2 + usize::from(self.field == NamingFieldKind::Worktree);
        let target = if steps < 0 {
            index.saturating_sub(steps.unsigned_abs() as usize)
        } else {
            (index + steps as usize).min(count - 1)
        };
        self.inspecting = false;
        self.row = target / 2;
        self.field = if target % 2 == 0 {
            NamingFieldKind::Branch
        } else {
            NamingFieldKind::Worktree
        };
    }

    /// Start editing the selected field when it is editable: prefilled with
    /// Layer 2's available alternative when the value has an error and one
    /// was offered, otherwise with the value; the text cursor at the end.
    pub fn begin_edit(&mut self) -> bool {
        let Some(field) = self.selected().filter(|field| field.editable) else {
            return false;
        };
        let text = match (&field.error, &field.suggestion) {
            (Some(_), Some(suggestion)) => suggestion.clone(),
            _ => field.value.clone(),
        };
        let mut editor = TextEdit::new(false);
        editor.set_text(&text);
        self.inspecting = false;
        self.editor = Some(editor);
        true
    }

    /// The answer for Enter while editing: the typed text, verbatim.
    pub fn commit(&self) -> Option<NamingEditorAction> {
        let editor = self.editor.as_ref()?;
        let row = self.request.review.rows.get(self.row)?;
        Some(NamingEditorAction::Commit {
            edit: NamingEdit {
                row: row.id.clone(),
                field: self.field,
                value: editor.text.clone(),
            },
            cursor: self.cursor(),
        })
    }
}

/// Reopen the config dialog on an edit the command rejected, with the typed
/// input preserved and the reason displayed, so the user corrects it instead
/// of retyping. A structured list edit reopens the same entry input in the
/// same scope (WI 0166); nothing is rebuilt from display text.
pub(crate) fn reopen_rejected_config_edit(
    state: &mut ConfigShowState,
    rej: ConfigShowRejectedEdit,
) {
    use crate::data::config::show::{ConfigEditValue, ConfigListOp, ConfigRowKind};
    let edit = rej.edit_value();
    let in_list = |row: &ConfigShowRow| {
        row.meta.collection.as_deref() == Some(rej.field.as_str())
            || (row.shape.is_header() && row.field == rej.field)
    };
    let header = state
        .rows
        .iter()
        .position(|row| matches!(row.shape, ConfigRowKind::ListHeader { .. }) && in_list(row));
    state.edit_column = if rej.global { 0 } else { 1 };
    match edit {
        ConfigEditValue::List(list) if list.pending.is_some() && header.is_some() => {
            let pending = list.pending.unwrap_or_else(|| unreachable!());
            let entry = state.rows.iter().position(|row| {
                row.shape == ConfigRowKind::ListEntry
                    && in_list(row)
                    && row.meta.list_index == Some(pending.index)
            });
            let text = config_edit::escape_entry(&pending.input);
            match pending.op {
                ConfigListOp::Append => {
                    state.selected = header.unwrap_or_default();
                    state.new_entry = Some(NewMapEntryPhase::ListEntry);
                    state.editing = true;
                    state.editor.set_text(&text);
                }
                ConfigListOp::Replace if entry.is_some() => {
                    state.selected = entry.unwrap_or_default();
                    state.editing = true;
                    state.editor.set_text(&text);
                }
                _ => state.selected = entry.or(header).unwrap_or_default(),
            }
            state.error = Some(rej.reason);
        }
        ConfigEditValue::Unset => {
            if let Some(index) = state
                .rows
                .iter()
                .position(|row| row.field == rej.field)
                .or(header)
            {
                state.selected = index;
            }
            state.error = Some(rej.reason);
        }
        edit => {
            // A raw value, or a whole typed list (a map member's models or
            // flags): reopen the value input with round-trippable text.
            let text = match &edit {
                ConfigEditValue::List(list) => crate::data::config::fields::resolve(&rej.field)
                    .map_or_else(
                        |_| list.to_value().to_string(),
                        |r| crate::data::config::fields::editor_text(r.key, &list.to_value()),
                    ),
                other => other.pending_input().to_string(),
            };
            let existing = state.rows.iter().position(|r| r.field == rej.field);
            let new_member = state.rows.iter().enumerate().find_map(|(index, row)| {
                let ConfigRowKind::MapHeader { child_prefix } = &row.shape else {
                    return None;
                };
                let member = rej.field.strip_prefix(child_prefix.as_str())?;
                (!member.is_empty()).then(|| {
                    (
                        index,
                        NewMapEntryPhase::Value {
                            key: member.to_string(),
                        },
                    )
                })
            });
            if let Some(index) = existing.or_else(|| new_member.as_ref().map(|(i, _)| *i)) {
                state.selected = index;
                state.error = Some(rej.reason);
                state.editing = true;
                state.editor.set_text(&text);
                // A rejected Ctrl+N member has no row yet.
                if existing.is_none() {
                    state.new_entry = new_member.map(|(_, phase)| phase);
                }
            }
        }
    }
}
