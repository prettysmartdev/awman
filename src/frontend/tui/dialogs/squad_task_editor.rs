//! The sectioned Squad task editor (WI 0150): key capture, navigation and
//! draft bookkeeping only.
//!
//! The command (Layer 2) sends a `TaskEditorView`; this state keeps the one
//! draft and answers with a `TaskEditorAction`. It never validates, never
//! calls a gateway and never persists. Between an answer and the next view
//! the editor waits and takes no edits, so the draft that comes back is the
//! draft that was sent.
use crate::data::fs::task_store::{MountScope, TaskWorkspace};
use crate::data::squad_task_editor::*;
use crate::frontend::tui::dialogs::ConfigInspector;
use crate::frontend::tui::sectioned_editor::nav::{
    close_or_confirm, discard_key, single_line_key, DiscardChoice, ListCursor,
};
use crate::frontend::tui::text_edit::TextEdit;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;
use std::path::PathBuf;

/// The sections in overview order; Review is last and holds the one Save.
pub const SECTIONS: [TaskEditorSection; 6] = [
    TaskEditorSection::Details,
    TaskEditorSection::Workspace,
    TaskEditorSection::Agents,
    TaskEditorSection::Overlays,
    TaskEditorSection::Prerequisites,
    TaskEditorSection::Review,
];

pub fn section_title(section: &TaskEditorSection) -> &'static str {
    match section {
        TaskEditorSection::Details => "Task details",
        TaskEditorSection::Workspace => "Workspace",
        TaskEditorSection::Agents => "Leader and agent pool",
        TaskEditorSection::Overlays => "Overlays",
        TaskEditorSection::Prerequisites => "Prerequisite policy",
        TaskEditorSection::Review => "Review and save",
    }
}

fn section_index(section: &TaskEditorSection) -> usize {
    SECTIONS.iter().position(|s| s == section).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Screen {
    Overview,
    Section(TaskEditorSection),
}

/// One selectable row of a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Name,
    Description,
    Interval,
    Workspace,
    MountScope,
    /// An approval the last check asked for.
    Approval(usize),
    Agent,
    Model,
    PoolMode,
    PoolAgent(usize),
    PoolModel(usize, usize),
    AddModel(usize),
    AddAgent,
    Overlay(usize),
    AddOverlay,
    InheritedOverlay(usize),
    Prerequisites,
}

/// What an open text input writes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextTarget {
    Name,
    Description,
    Interval,
    WorkspacePath,
    Agent,
    Model,
    /// `None` appends.
    Overlay(Option<usize>),
    PoolAgent(Option<usize>),
    PoolModel(usize, Option<usize>),
}

pub struct TextInput {
    pub target: TextTarget,
    pub edit: TextEdit,
    original: String,
    /// An index in an open input belongs to the list it was opened from,
    /// even if a different frontend refreshes the command's baseline.
    list: Option<InputList>,
}

enum InputList {
    Overlays(Vec<String>),
    Pool(Vec<TaskPoolAgent>),
}

impl TextInput {
    fn changed(&self) -> bool {
        self.edit.text != self.original
    }
}

/// The editor's connection to the command that owns the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// The command waits for the next action.
    Live,
    /// An action was sent; its view has not arrived.
    Waiting,
    /// The command ended without saving or closing. The draft is kept.
    Lost(String),
}

/// What the presenter does with a key.
/// Lives for one key press, so the size of an answer does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum EditorEvent {
    None,
    /// Answer the command.
    Answer(TaskEditorAction),
    /// Leave; the discard question has been answered.
    Close,
    /// Stop waiting for the command.
    Interrupt,
    /// Start the command again for the same task, keeping the draft.
    Reopen,
}

/// Render-measured scrolling of a text screen.
#[derive(Default)]
pub struct TextViewport {
    pub offset: Cell<usize>,
    /// The scroll the last frame applied.
    pub applied: Cell<usize>,
    pub max: Cell<usize>,
    pub page_rows: Cell<usize>,
    /// The user scrolled: stop following the selected row.
    pub detached: Cell<bool>,
}

impl TextViewport {
    fn reset(&self) {
        self.offset.set(0);
        self.applied.set(0);
        self.detached.set(false);
    }
    fn scroll(&self, rows: isize) {
        self.detached.set(true);
        self.offset.set(
            self.applied
                .get()
                .saturating_add_signed(rows)
                .min(self.max.get()),
        );
        self.applied.set(self.offset.get());
    }
    fn page(&self) -> isize {
        self.page_rows.get().saturating_sub(1).max(1) as isize
    }
}

pub struct SquadTaskEditor {
    pub baseline: TaskEditorBaseline,
    pub draft: TaskEditorCandidate,
    pub state: TaskEditorState,
    pub preview: Option<TaskEditorPreview>,
    pub issues: Vec<TaskEditorIssue>,
    pub notice: Option<String>,
    pub link: Link,
    /// Approvals the last check asked for. Kept while other fields change;
    /// a new workspace drops them.
    pub approvals: Vec<RequiredApproval>,
    pub screen: Screen,
    pub overview: ListCursor,
    /// One retained cursor and viewport per section.
    lists: [ListCursor; 6],
    pub text: Option<TextInput>,
    pub confirm_discard: bool,
    /// Asks before dropping an edited multiline text.
    pub confirm_text: bool,
    pub confirm_approval: Option<usize>,
    inspectors: [ConfigInspector; 6],
    /// Each screen keeps its own text viewport, including the overview.
    viewports: [TextViewport; 7],
    confirmation_viewport: TextViewport,
    pub list_inspector_visible: Cell<bool>,
    /// The draft `preview` was made for.
    previewed: Option<TaskEditorCandidate>,
    /// The draft the last answer carried.
    sent: Option<TaskEditorCandidate>,
    /// The last answer asked for a save, so its result matters.
    save_sent: bool,
    /// A pending receipt belongs to another frontend's candidate, while
    /// this frontend kept its own draft.
    other_save: bool,
    /// The last answer asked for the prerequisite decisions.
    decide_sent: bool,
    /// The command ended before it could say what became of a save. For an
    /// edit, a new connection can show the stored definition; for a create,
    /// the draft stays read-only because the new baseline has no receipt.
    save_unknown: bool,
}

/// `candidate` with every field that equals what is stored put back to
/// "unchanged", so retyping a value is not an edit.
fn normalized(
    baseline: &TaskEditorBaseline,
    candidate: &TaskEditorCandidate,
) -> TaskEditorCandidate {
    fn override_edit<T: Clone + PartialEq>(
        edit: &OverrideEdit<T>,
        own: &Option<T>,
    ) -> OverrideEdit<T> {
        match edit {
            OverrideEdit::Set(value) if own.as_ref() == Some(value) => OverrideEdit::Keep,
            OverrideEdit::Inherit if own.is_none() => OverrideEdit::Keep,
            other => other.clone(),
        }
    }
    let mut next = candidate.clone();
    if baseline.identity.is_some() {
        if next.description == Change::Set(baseline.description.clone()) {
            next.description = Change::Keep;
        }
        if next.interval == Change::Set(baseline.interval_text.clone()) {
            next.interval = Change::Keep;
        }
    }
    if next.overlays == Change::Set(baseline.overlays.clone()) {
        next.overlays = Change::Keep;
    }
    if matches!((&next.prerequisites, &baseline.prerequisites),
        (Change::Set(value), Some(stored)) if value == stored)
    {
        next.prerequisites = Change::Keep;
    }
    next.agent = override_edit(&next.agent, &baseline.agent.own);
    next.model = override_edit(&next.model, &baseline.model.own);
    next.pool = match &next.pool {
        // An empty own pool and "inherit" are the same stored definition.
        OverrideEdit::Set(entries) if entries.is_empty() => OverrideEdit::Inherit,
        OverrideEdit::Set(entries) => {
            // Agents are stored by name; only the order of models matters.
            let mut sorted = entries.clone();
            sorted.sort_by(|a, b| a.agent.cmp(&b.agent));
            if baseline.pool.own.as_ref() == Some(&sorted) {
                OverrideEdit::Keep
            } else {
                OverrideEdit::Set(entries.clone())
            }
        }
        other => other.clone(),
    };
    next.pool = override_edit(&next.pool, &baseline.pool.own);
    next
}

fn differs(baseline: &TaskEditorBaseline, draft: &TaskEditorCandidate) -> bool {
    let mut draft = normalized(baseline, draft);
    draft.opening_revision = baseline.revision.clone();
    draft != candidate_from_baseline(baseline)
}

/// The section and field a problem belongs to.
pub fn field_section(field: &TaskEditorField) -> TaskEditorSection {
    use TaskEditorField as F;
    match field {
        F::Name | F::Description | F::Interval => TaskEditorSection::Details,
        F::Workspace | F::MountScope => TaskEditorSection::Workspace,
        F::Agent | F::Model | F::Pool(_) | F::PoolList => TaskEditorSection::Agents,
        F::Overlay(_) | F::Overlays => TaskEditorSection::Overlays,
        F::Prerequisites => TaskEditorSection::Prerequisites,
        F::Revision | F::Target | F::General => TaskEditorSection::Review,
    }
}

impl SquadTaskEditor {
    pub fn new(view: TaskEditorView) -> Self {
        let mut editor = Self {
            draft: view.draft.clone(),
            baseline: view.baseline.clone(),
            state: TaskEditorState::Editing,
            preview: None,
            issues: Vec::new(),
            notice: None,
            link: Link::Live,
            approvals: Vec::new(),
            screen: Screen::Overview,
            overview: ListCursor::default(),
            lists: Default::default(),
            text: None,
            confirm_discard: false,
            confirm_text: false,
            confirm_approval: None,
            inspectors: Default::default(),
            viewports: Default::default(),
            confirmation_viewport: TextViewport::default(),
            list_inspector_visible: Cell::new(false),
            previewed: None,
            sent: None,
            save_sent: false,
            other_save: false,
            decide_sent: false,
            save_unknown: false,
        };
        if let Some(focus) = &view.focus {
            editor.overview.cursor = section_index(&focus.section);
            editor.lists[section_index(&focus.section)].cursor = focus.row;
            editor.screen = Screen::Section(focus.section.clone());
        }
        editor.apply_view(view);
        editor
    }

    /// Take the command's next view, keeping screen, cursors and viewports.
    /// The draft is replaced only by the answer to the draft that was sent;
    /// any other local draft is the user's and is kept.
    pub fn apply_view(&mut self, view: TaskEditorView) {
        // A fresh create conversation cannot establish the outcome of a save
        // whose owning command ended. Keep the original draft and warning.
        if self.lost_create_save() {
            return;
        }
        let answered = self.sent.as_ref() == Some(&self.draft);
        let own_draft = !answered
            && (self.text.is_some() || (self.dirty() && differs(&view.baseline, &self.draft)));
        let retained = own_draft && self.draft != view.draft;
        let undecided = self.decide_sent && view.draft.prerequisites == self.draft.prerequisites;
        self.other_save = matches!(view.state, TaskEditorState::Uncertain { .. })
            && (self.other_save
                || retained
                || (!answered && self.text.as_ref().is_some_and(TextInput::changed)));
        self.previewed = if retained {
            None
        } else {
            view.preview.as_ref().map(|_| view.draft.clone())
        };
        if !own_draft {
            self.draft = view.draft;
        }
        self.baseline = view.baseline;
        self.state = view.state;
        // A kept draft that was opened from another definition is reviewed
        // like any other conflict, even when the command just opened.
        if self.state == TaskEditorState::Editing
            && self.draft.opening_revision != self.baseline.revision
        {
            self.state = TaskEditorState::Stale;
        }
        if retained {
            // These review results describe a different candidate. Approvals
            // already chosen by the user are still part of the local draft.
            self.approvals.clear();
            self.preview = None;
            self.issues.clear();
        } else {
            if let Some(preview) = &view.preview {
                self.approvals = preview.required_approvals.clone();
            }
            self.preview = view.preview;
            self.issues = view.issues;
        }
        let notice = if retained { None } else { view.notice };
        self.notice = notice.or_else(|| {
            if self.save_unknown && !own_draft && !self.is_new() {
                Some("The stored task matches your last save.".into())
            } else if self.save_unknown {
                Some(
                    "The result of the last save is still unknown. Press r to check the draft \
                     against what is stored before saving again."
                        .into(),
                )
            } else if retained {
                Some("Your draft was kept. Review it before saving.".into())
            } else if undecided && self.state == TaskEditorState::Editing {
                Some("No prerequisite decision was recorded; the policy is unchanged.".into())
            } else {
                None
            }
        });
        self.link = Link::Live;
        self.sent = None;
        self.save_sent = false;
        self.decide_sent = false;
        self.save_unknown = false;
        self.confirm_approval = None;
        self.clamp_cursors();
    }

    /// The command ended. Keep the draft and say why nothing was saved.
    pub fn lose(&mut self, reason: &str) {
        self.save_unknown |=
            self.save_sent || matches!(self.state, TaskEditorState::Uncertain { .. });
        self.link = Link::Lost(if self.save_unknown {
            format!("The result of the last save is unknown ({reason})")
        } else {
            format!("The editor's command ended before saving ({reason})")
        });
        // The new connection opens on the stored definition, which answers
        // what an uncertain, stale or removed state asked about.
        self.state = TaskEditorState::Editing;
        self.sent = None;
        self.save_sent = false;
        self.decide_sent = false;
        self.preview = None;
        self.previewed = None;
        self.confirm_approval = None;
    }

    /// Another frontend of the same instance answered the command, so this
    /// one waits for the next view.
    pub fn answered_elsewhere(&mut self) {
        if self.link == Link::Live {
            self.link = Link::Waiting;
        }
        // A response to an editor view may have raced this frontend's
        // answer. Nested prerequisite questions belong to the same sent
        // draft, so keep that draft when one of those is answered elsewhere.
        if !self.decide_sent {
            self.sent = None;
            self.save_sent = false;
        }
    }

    pub(crate) fn requested_save(&self) -> bool {
        self.save_sent
    }

    pub(crate) fn awaiting_view(&self) -> bool {
        self.sent.is_some()
    }

    pub(crate) fn command_saved_elsewhere(&mut self) {
        // A new task may have been created from a different frontend's
        // candidate. Reopening a new-task baseline cannot establish which.
        self.save_unknown |= self.is_new();
        self.lose("another frontend completed the command");
    }

    pub fn is_new(&self) -> bool {
        self.draft.create.is_some()
    }

    /// The task's name as the user knows it.
    pub fn task_name(&self) -> &str {
        match (&self.baseline.identity, &self.draft.create) {
            (Some(identity), _) => &identity.name,
            (None, Some(create)) => &create.name,
            (None, None) => "",
        }
    }

    pub fn dirty(&self) -> bool {
        differs(&self.baseline, &self.draft)
    }

    pub fn has_unsaved(&self) -> bool {
        self.dirty() || self.text.as_ref().is_some_and(TextInput::changed)
    }

    /// Save is offered only for a changed draft whose exact text the last
    /// check admitted.
    pub fn save_offered(&self) -> bool {
        self.link == Link::Live
            && self.state == TaskEditorState::Editing
            && self.locked().is_none()
            && self.preview.as_ref().is_some_and(|preview| preview.ok)
            && self.previewed.as_ref() == Some(&self.draft)
            && self.dirty()
    }

    /// Why the draft takes no edits, when it does not.
    pub fn locked(&self) -> Option<&'static str> {
        if self.lost_create_save() {
            return Some(
                "The create result is unknown. Check the task list before starting another task.",
            );
        }
        match self.state {
            TaskEditorState::Deleted => {
                Some("This task was removed, so the draft can only be read.")
            }
            TaskEditorState::Uncertain { .. } => {
                Some("The result of the save is unknown. Press r to check again before editing.")
            }
            TaskEditorState::Editing | TaskEditorState::Stale => None,
        }
    }

    pub fn lost_create_save(&self) -> bool {
        self.save_unknown && self.is_new()
    }

    // ── Draft projections ────────────────────────────────────────────────

    pub fn description(&self) -> &str {
        match &self.draft.description {
            Change::Set(text) => text,
            Change::Keep => &self.baseline.description,
        }
    }
    pub fn interval(&self) -> &str {
        match &self.draft.interval {
            Change::Set(text) => text,
            Change::Keep => &self.baseline.interval_text,
        }
    }
    pub fn overlays(&self) -> &[String] {
        match &self.draft.overlays {
            Change::Set(list) => list,
            Change::Keep => &self.baseline.overlays,
        }
    }
    /// The task's own agent in this draft; `None` inherits.
    pub fn own_agent(&self) -> Option<&String> {
        own(&self.draft.agent, &self.baseline.agent)
    }
    pub fn own_model(&self) -> Option<&String> {
        own(&self.draft.model, &self.baseline.model)
    }
    /// The task's own pool in this draft; `None` inherits the whole pool.
    pub fn own_pool(&self) -> Option<&Vec<TaskPoolAgent>> {
        own(&self.draft.pool, &self.baseline.pool)
    }

    /// Whether this draft changes the field `row` shows.
    pub fn row_changed(&self, row: Row) -> bool {
        let draft = normalized(&self.baseline, &self.draft);
        let pristine = candidate_from_baseline(&self.baseline);
        match row {
            Row::Name => {
                draft.create.as_ref().map(|c| &c.name) != pristine.create.as_ref().map(|c| &c.name)
            }
            Row::Workspace => {
                draft.create.as_ref().map(|c| &c.workspace)
                    != pristine.create.as_ref().map(|c| &c.workspace)
            }
            Row::MountScope => {
                draft.create.as_ref().map(|c| c.mount_scope)
                    != pristine.create.as_ref().map(|c| c.mount_scope)
            }
            Row::Description => draft.description != pristine.description,
            Row::Interval => draft.interval != pristine.interval,
            Row::Agent => draft.agent != pristine.agent,
            Row::Model => draft.model != pristine.model,
            Row::PoolMode => draft.pool != pristine.pool,
            Row::Prerequisites => draft.prerequisites != pristine.prerequisites,
            Row::Overlay(index) => self.baseline.overlays.get(index) != self.overlays().get(index),
            _ => false,
        }
    }

    pub fn section_changed(&self, section: &TaskEditorSection) -> bool {
        match section {
            TaskEditorSection::Overlays => self.overlays() != self.baseline.overlays,
            _ => self.rows(section).iter().any(|row| self.row_changed(*row)),
        }
    }

    pub fn rows(&self, section: &TaskEditorSection) -> Vec<Row> {
        match section {
            TaskEditorSection::Details => vec![Row::Name, Row::Description, Row::Interval],
            TaskEditorSection::Workspace => [Row::Workspace, Row::MountScope]
                .into_iter()
                .chain((0..self.approvals.len()).map(Row::Approval))
                .collect(),
            TaskEditorSection::Agents => {
                let mut rows = vec![Row::Agent, Row::Model, Row::PoolMode];
                for (i, entry) in self.own_pool().into_iter().flatten().enumerate() {
                    rows.push(Row::PoolAgent(i));
                    rows.extend((0..entry.models.len()).map(|j| Row::PoolModel(i, j)));
                    rows.push(Row::AddModel(i));
                }
                rows.push(Row::AddAgent);
                rows
            }
            TaskEditorSection::Overlays => (0..self.overlays().len())
                .map(Row::Overlay)
                .chain([Row::AddOverlay])
                .chain((0..self.baseline.inherited_overlays.len()).map(Row::InheritedOverlay))
                .collect(),
            TaskEditorSection::Prerequisites => vec![Row::Prerequisites],
            TaskEditorSection::Review => Vec::new(),
        }
    }

    pub fn list(&self, section: &TaskEditorSection) -> &ListCursor {
        &self.lists[section_index(section)]
    }

    pub fn issues_for(&self, row: Row) -> impl Iterator<Item = &TaskEditorIssue> {
        use TaskEditorField as F;
        self.issues
            .iter()
            .filter(move |issue| match (row, &issue.field) {
                (Row::Name, F::Name)
                | (Row::Description, F::Description)
                | (Row::Interval, F::Interval)
                | (Row::Workspace, F::Workspace)
                | (Row::MountScope, F::MountScope)
                | (Row::Agent, F::Agent)
                | (Row::Model, F::Model)
                | (Row::PoolMode, F::PoolList)
                | (Row::AddOverlay, F::Overlays)
                | (Row::Prerequisites, F::Prerequisites) => true,
                (Row::PoolAgent(i), F::Pool(at)) | (Row::Overlay(i), F::Overlay(at)) => i == *at,
                _ => false,
            })
    }

    // ── Navigation ───────────────────────────────────────────────────────

    fn clamp_cursors(&mut self) {
        for section in &SECTIONS {
            let len = self.rows(section).len();
            self.lists[section_index(section)].clamp(len);
        }
    }

    fn moved(&self) {
        if let Screen::Section(section) = &self.screen {
            self.inspector(section).offset.set(0);
        }
        self.viewport().reset();
    }

    pub fn inspector(&self, section: &TaskEditorSection) -> &ConfigInspector {
        &self.inspectors[section_index(section)]
    }

    pub fn viewport(&self) -> &TextViewport {
        if self.confirm_discard || self.confirm_approval.is_some() {
            return &self.confirmation_viewport;
        }
        match &self.screen {
            Screen::Overview => &self.viewports[0],
            Screen::Section(section) => &self.viewports[section_index(section) + 1],
        }
    }

    pub fn open(&mut self, section: TaskEditorSection) {
        let at = section_index(&section);
        if self.overview.cursor != at {
            self.overview.cursor = at;
            self.viewports[0].reset();
        }
        self.screen = Screen::Section(section);
    }

    fn select(&mut self, section: &TaskEditorSection, row: Row) {
        if let Some(at) = self.rows(section).iter().position(|r| *r == row) {
            self.lists[section_index(section)].cursor = at;
        }
        self.moved();
    }

    fn focus(&self) -> TaskEditorFocus {
        let section = match &self.screen {
            Screen::Section(section) => section.clone(),
            Screen::Overview => TaskEditorSection::Review,
        };
        TaskEditorFocus {
            row: self.list(&section).cursor,
            section,
        }
    }

    /// The first problem that belongs to a field the user can go to.
    pub fn first_problem(&self) -> Option<TaskEditorField> {
        self.issues
            .iter()
            .map(|issue| &issue.field)
            .find(|field| field_section(field) != TaskEditorSection::Review)
            .cloned()
    }

    fn go_to(&mut self, field: &TaskEditorField) {
        let section = field_section(field);
        let row = self
            .rows(&section)
            .into_iter()
            .find(|row| self.issues_for(*row).any(|issue| &issue.field == field));
        self.open(section.clone());
        if let Some(row) = row {
            self.select(&section, row);
        }
    }

    // ── Keys ─────────────────────────────────────────────────────────────

    pub fn key(&mut self, key: KeyEvent) -> EditorEvent {
        let was_confirming = self.confirm_discard || self.confirm_approval.is_some();
        let event = self.handle(key);
        if !was_confirming && (self.confirm_discard || self.confirm_approval.is_some()) {
            self.confirmation_viewport.reset();
        }
        match &event {
            EditorEvent::Answer(action) => {
                self.sent = match action {
                    TaskEditorAction::Preview { candidate, .. }
                    | TaskEditorAction::DecidePrerequisites { candidate, .. }
                    | TaskEditorAction::Save { candidate }
                    | TaskEditorAction::Reconcile { candidate } => Some(candidate.clone()),
                    TaskEditorAction::Close => None,
                };
                self.save_sent = matches!(action, TaskEditorAction::Save { .. })
                    || (!self.other_save && matches!(action, TaskEditorAction::Reconcile { .. }));
                self.decide_sent = matches!(action, TaskEditorAction::DecidePrerequisites { .. });
                self.link = Link::Waiting;
                self.notice = None;
            }
            EditorEvent::Reopen => {
                self.sent = None;
                self.link = Link::Waiting;
            }
            _ => {}
        }
        event
    }

    fn handle(&mut self, key: KeyEvent) -> EditorEvent {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let interrupt = ctrl && key.code == KeyCode::Char('c');
        if self.link == Link::Waiting {
            return if interrupt {
                EditorEvent::Interrupt
            } else {
                EditorEvent::None
            };
        }
        if self.confirm_discard {
            // A second Ctrl-C confirms, as it does for the quit question.
            return match discard_key(key) {
                _ if interrupt => EditorEvent::Close,
                Some(DiscardChoice::Discard) if !ctrl => EditorEvent::Close,
                Some(DiscardChoice::Keep) => {
                    self.confirm_discard = false;
                    EditorEvent::None
                }
                _ => EditorEvent::None,
            };
        }
        if interrupt {
            return if close_or_confirm(self.has_unsaved(), &mut self.confirm_discard) {
                EditorEvent::Close
            } else {
                EditorEvent::None
            };
        }
        if let Some(index) = self.confirm_approval {
            return self.approval_key(index, key);
        }
        if self.text.is_some() {
            return self.text_key(key);
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let down = key.code == KeyCode::PageDown;
            if let Screen::Section(section) = &self.screen {
                if self.list_inspector_visible.get() {
                    self.inspector(section).page(down);
                    return EditorEvent::None;
                }
            }
            let viewport = self.viewport();
            let page = viewport.page();
            viewport.scroll(if down { page } else { -page });
            return EditorEvent::None;
        }
        // Every other key here is unmodified; a stray chord is not a command.
        if ctrl {
            return EditorEvent::None;
        }
        if key.code == KeyCode::Char('r') {
            return self.recheck();
        }
        self.notice = None;
        match self.screen.clone() {
            Screen::Overview => self.overview_key(key),
            Screen::Section(TaskEditorSection::Review) => self.review_key(key),
            Screen::Section(section) => self.section_key(section, key),
        }
    }

    fn overview_key(&mut self, key: KeyEvent) -> EditorEvent {
        let previous = self.overview.cursor;
        match key.code {
            KeyCode::Esc => {
                return if close_or_confirm(self.dirty(), &mut self.confirm_discard) {
                    EditorEvent::Close
                } else {
                    EditorEvent::None
                };
            }
            KeyCode::Up => self.overview.up(),
            KeyCode::Down => self.overview.down(SECTIONS.len()),
            KeyCode::Home | KeyCode::PageUp => self.overview.home(),
            KeyCode::End | KeyCode::PageDown => self.overview.end(SECTIONS.len()),
            KeyCode::Enter => {
                let section = SECTIONS[self.overview.selected(SECTIONS.len())].clone();
                self.open(section.clone());
                if section == TaskEditorSection::Review
                    && self.preview.is_none()
                    && (self.is_new() || self.dirty())
                {
                    return self.check();
                }
                return EditorEvent::None;
            }
            _ => return EditorEvent::None,
        }
        if self.overview.cursor != previous {
            self.moved();
        }
        EditorEvent::None
    }

    fn back(&mut self) {
        self.screen = Screen::Overview;
    }

    fn section_key(&mut self, section: TaskEditorSection, key: KeyEvent) -> EditorEvent {
        let rows = self.rows(&section);
        let len = rows.len();
        let at = section_index(&section);
        let previous = self.lists[at].cursor;
        let row = rows[self.lists[at].selected(len)];
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => {
                self.back();
                return EditorEvent::None;
            }
            KeyCode::Up if shift => return self.move_entry(&section, row, false),
            KeyCode::Down if shift => return self.move_entry(&section, row, true),
            KeyCode::Char('K') => return self.move_entry(&section, row, false),
            KeyCode::Char('J') => return self.move_entry(&section, row, true),
            KeyCode::Up => self.lists[at].up(),
            KeyCode::Down => self.lists[at].down(len),
            KeyCode::Home => self.lists[at].home(),
            KeyCode::End => self.lists[at].end(len),
            KeyCode::PageUp => self.lists[at].page_up(5),
            KeyCode::PageDown => self.lists[at].page_down(5, len),
            KeyCode::Enter => return self.edit_row(row),
            KeyCode::Char(' ') if row == Row::MountScope => return self.edit_row(row),
            KeyCode::Char('d') | KeyCode::Delete => {
                self.remove(&section, row);
                return EditorEvent::None;
            }
            KeyCode::Char('u') => {
                self.use_default(row);
                return EditorEvent::None;
            }
            KeyCode::Char('z') => {
                self.undo(row);
                return EditorEvent::None;
            }
            _ => return EditorEvent::None,
        }
        if self.lists[at].cursor != previous {
            self.moved();
        }
        EditorEvent::None
    }

    fn review_key(&mut self, key: KeyEvent) -> EditorEvent {
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Up => self.viewport().scroll(-1),
            KeyCode::Down => self.viewport().scroll(1),
            KeyCode::PageUp => self.viewport().scroll(-self.viewport().page()),
            KeyCode::PageDown => self.viewport().scroll(self.viewport().page()),
            KeyCode::Home => self.viewport().scroll(isize::MIN),
            KeyCode::End => self.viewport().scroll(isize::MAX),
            KeyCode::Char('a') if !self.approvals.is_empty() && self.locked().is_none() => {
                self.confirm_approval = Some(0);
            }
            KeyCode::Enter | KeyCode::Char('s') if self.save_offered() => {
                return EditorEvent::Answer(TaskEditorAction::Save {
                    candidate: self.draft.clone(),
                });
            }
            KeyCode::Enter => {
                if let Some(field) = self.first_problem() {
                    self.go_to(&field);
                }
            }
            _ => {}
        }
        EditorEvent::None
    }

    /// `r`: the one "check again" key. What it asks follows from the state.
    fn recheck(&mut self) -> EditorEvent {
        if self.lost_create_save() {
            self.notice = self.locked().map(str::to_owned);
            return EditorEvent::None;
        }
        if matches!(self.link, Link::Lost(_)) {
            return EditorEvent::Reopen;
        }
        match self.state {
            TaskEditorState::Deleted => EditorEvent::None,
            TaskEditorState::Uncertain { .. } => {
                self.open(TaskEditorSection::Review);
                self.viewport().reset();
                EditorEvent::Answer(TaskEditorAction::Reconcile {
                    candidate: self.draft.clone(),
                })
            }
            TaskEditorState::Stale => {
                // The user asked to review the draft against the latest
                // definition; only now does it adopt that revision.
                rebase(&mut self.draft, &self.baseline);
                self.draft = normalized(&self.baseline, &self.draft);
                self.state = TaskEditorState::Editing;
                self.open(TaskEditorSection::Review);
                self.viewport().reset();
                self.check()
            }
            TaskEditorState::Editing => {
                self.open(TaskEditorSection::Review);
                self.viewport().reset();
                self.check()
            }
        }
    }

    /// Ask Layer 2 to validate the whole draft. A stale draft waits for `r`.
    fn check(&mut self) -> EditorEvent {
        if self.link != Link::Live || self.state != TaskEditorState::Editing {
            return EditorEvent::None;
        }
        EditorEvent::Answer(TaskEditorAction::Preview {
            candidate: self.draft.clone(),
            focus: self.focus(),
        })
    }

    fn approval_key(&mut self, index: usize, key: KeyEvent) -> EditorEvent {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                self.confirm_approval = None;
                if index >= self.approvals.len() {
                    return EditorEvent::None;
                }
                let approval = self.approvals.remove(index);
                if let Some(create) = &mut self.draft.create {
                    create.approvals.push(WorkspaceApproval {
                        kind: approval.kind,
                        path: approval.path,
                    });
                }
                self.changed(|field| *field == TaskEditorField::Workspace);
                self.check()
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.confirm_approval = None;
                EditorEvent::None
            }
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End => {
                let viewport = self.viewport();
                let page = viewport.page();
                viewport.scroll(match key.code {
                    KeyCode::Up => -1,
                    KeyCode::Down => 1,
                    KeyCode::PageUp => -page,
                    KeyCode::Home => isize::MIN,
                    KeyCode::End => isize::MAX,
                    _ => page,
                });
                EditorEvent::None
            }
            _ => EditorEvent::None,
        }
    }

    // ── Edits ────────────────────────────────────────────────────────────

    /// The draft changed: the last check no longer describes it. Problems of
    /// the edited field go; the others still tell the user what to fix.
    fn changed(&mut self, edited: impl Fn(&TaskEditorField) -> bool) {
        self.draft = normalized(&self.baseline, &self.draft);
        self.preview = None;
        self.previewed = None;
        self.issues.retain(|issue| {
            !edited(&issue.field)
                && issue.code != TaskEditorIssueCode::NoChanges
                && field_section(&issue.field) != TaskEditorSection::Review
        });
        self.clamp_cursors();
    }

    /// Refuse an edit with its reason. `true` when the row takes edits.
    fn may_edit(&mut self, row: Row) -> bool {
        let refusal = if let Some(reason) = self.locked() {
            Some(reason.to_string())
        } else {
            match row {
                Row::Name | Row::Workspace | Row::MountScope if !self.is_new() => self
                    .baseline
                    .identity
                    .as_ref()
                    .map(|identity| identity.read_only_reason.clone()),
                Row::MountScope if !self.custom_workspace() => {
                    Some("The mount scope is only chosen for a custom repository.".into())
                }
                Row::MountScope if self.plain_folder() => Some(
                    "This folder is not the root of a repository, so it is mounted as it is."
                        .into(),
                ),
                Row::PoolMode
                | Row::PoolAgent(_)
                | Row::PoolModel(..)
                | Row::AddModel(_)
                | Row::AddAgent
                    if self.baseline.config_error.is_some() =>
                {
                    Some("Repair the task's config.json before changing its agent pool.".into())
                }
                Row::InheritedOverlay(_) => Some(
                    "The daemon adds this overlay to every run; it is not part of the task.".into(),
                ),
                _ => None,
            }
        };
        let allowed = refusal.is_none();
        if !allowed {
            self.notice = refusal;
        }
        allowed
    }

    pub fn custom_workspace(&self) -> bool {
        self.draft
            .create
            .as_ref()
            .is_some_and(|create| matches!(create.workspace, TaskWorkspace::Custom(_)))
    }

    /// Layer 2 found that the custom workspace is not a repository root, so
    /// there is no mount scope to choose.
    pub fn plain_folder(&self) -> bool {
        let given = self.draft.create.iter().flat_map(|c| &c.approvals);
        self.approvals
            .iter()
            .map(|approval| &approval.kind)
            .chain(given.map(|approval| &approval.kind))
            .any(|kind| *kind == WorkspaceApprovalKind::NonGitRoot)
    }

    fn begin(&mut self, target: TextTarget, text: &str) {
        let mut edit = TextEdit::new(target == TextTarget::Description);
        edit.set_text(text);
        let list = match target {
            TextTarget::Overlay(_) => Some(InputList::Overlays(self.overlays().to_vec())),
            TextTarget::PoolAgent(_) | TextTarget::PoolModel(..) => Some(InputList::Pool(
                self.own_pool().cloned().unwrap_or_default(),
            )),
            _ => None,
        };
        self.text = Some(TextInput {
            target,
            edit,
            original: text.to_owned(),
            list,
        });
    }

    fn edit_row(&mut self, row: Row) -> EditorEvent {
        if !self.may_edit(row) {
            return EditorEvent::None;
        }
        match row {
            Row::Name => {
                let text = self.task_name().to_owned();
                self.begin(TextTarget::Name, &text)
            }
            Row::Description => {
                let text = self.description().to_owned();
                self.begin(TextTarget::Description, &text)
            }
            Row::Interval => {
                let text = self.interval().to_owned();
                self.begin(TextTarget::Interval, &text)
            }
            Row::Workspace => {
                let text = match self.draft.create.as_ref().map(|create| &create.workspace) {
                    Some(TaskWorkspace::Custom(path)) => path.to_string_lossy().into_owned(),
                    _ => String::new(),
                };
                self.begin(TextTarget::WorkspacePath, &text)
            }
            Row::MountScope => {
                if let Some(create) = &mut self.draft.create {
                    create.mount_scope = match create.mount_scope {
                        MountScope::GitRoot => MountScope::Cwd,
                        MountScope::Cwd | MountScope::Directory => MountScope::GitRoot,
                    };
                }
                self.changed(|field| *field == TaskEditorField::MountScope);
            }
            Row::Approval(index) => {
                self.confirm_approval = Some(index);
            }
            Row::Agent => {
                let text = self.own_agent().cloned().unwrap_or_default();
                self.begin(TextTarget::Agent, &text)
            }
            Row::Model => {
                let text = self.own_model().cloned().unwrap_or_default();
                self.begin(TextTarget::Model, &text)
            }
            Row::PoolMode => match (self.own_pool(), &self.baseline.pool.inherited) {
                (None, Some(inherited)) if !inherited.is_empty() => {
                    self.draft.pool = OverrideEdit::Set(inherited.clone());
                    self.pool_changed();
                    self.notice =
                        Some("The task now has its own copy of the inherited pool.".into());
                }
                _ => self.begin(TextTarget::PoolAgent(None), ""),
            },
            Row::PoolAgent(i) => {
                let text = self
                    .own_pool()
                    .and_then(|pool| pool.get(i))
                    .map(|entry| entry.agent.clone())
                    .unwrap_or_default();
                self.begin(TextTarget::PoolAgent(Some(i)), &text)
            }
            Row::PoolModel(i, j) => {
                let text = self
                    .own_pool()
                    .and_then(|pool| pool.get(i))
                    .and_then(|entry| entry.models.get(j))
                    .cloned()
                    .unwrap_or_default();
                self.begin(TextTarget::PoolModel(i, Some(j)), &text)
            }
            Row::AddModel(i) => self.begin(TextTarget::PoolModel(i, None), ""),
            Row::AddAgent => self.begin(TextTarget::PoolAgent(None), ""),
            Row::Overlay(i) => {
                let text = self.overlays().get(i).cloned().unwrap_or_default();
                self.begin(TextTarget::Overlay(Some(i)), &text)
            }
            Row::AddOverlay => self.begin(TextTarget::Overlay(None), ""),
            Row::InheritedOverlay(_) => {}
            Row::Prerequisites => {
                if self.link != Link::Live || self.state != TaskEditorState::Editing {
                    self.notice = Some(
                        "Press r to review the draft against the latest version first.".into(),
                    );
                    return EditorEvent::None;
                }
                return EditorEvent::Answer(TaskEditorAction::DecidePrerequisites {
                    candidate: self.draft.clone(),
                    focus: self.focus(),
                });
            }
        }
        EditorEvent::None
    }

    fn pool_changed(&mut self) {
        self.changed(|field| matches!(field, TaskEditorField::Pool(_) | TaskEditorField::PoolList));
    }

    fn overlays_changed(&mut self) {
        self.changed(|field| {
            matches!(
                field,
                TaskEditorField::Overlay(_) | TaskEditorField::Overlays
            )
        });
    }

    fn set_pool(&mut self, edit: impl FnOnce(&mut Vec<TaskPoolAgent>)) {
        let mut pool = self.own_pool().cloned().unwrap_or_default();
        edit(&mut pool);
        self.draft.pool = OverrideEdit::Set(pool);
        self.pool_changed();
    }

    fn set_overlays(&mut self, edit: impl FnOnce(&mut Vec<String>)) {
        let mut overlays = self.overlays().to_vec();
        edit(&mut overlays);
        self.draft.overlays = Change::Set(overlays);
        self.overlays_changed();
    }

    fn remove(&mut self, section: &TaskEditorSection, row: Row) {
        if !matches!(
            row,
            Row::Overlay(_) | Row::InheritedOverlay(_) | Row::PoolAgent(_) | Row::PoolModel(..)
        ) || !self.may_edit(row)
        {
            return;
        }
        match row {
            Row::Overlay(i) => self.set_overlays(|overlays| {
                overlays.remove(i);
            }),
            Row::PoolAgent(i) => {
                self.set_pool(|pool| {
                    pool.remove(i);
                });
                if self.own_pool().is_none() {
                    self.notice =
                        Some("The task's own pool is empty, so it uses the inherited pool.".into());
                    self.select(section, Row::PoolMode);
                }
            }
            Row::PoolModel(i, j) => self.set_pool(|pool| {
                pool[i].models.remove(j);
            }),
            _ => {}
        }
        self.moved();
    }

    fn move_entry(&mut self, section: &TaskEditorSection, row: Row, down: bool) -> EditorEvent {
        let target = |i: usize, len: usize| {
            if down {
                (i + 1 < len).then_some(i + 1)
            } else {
                i.checked_sub(1)
            }
        };
        match row {
            Row::Overlay(i) => {
                if let Some(to) = target(i, self.overlays().len()) {
                    if self.may_edit(row) {
                        self.set_overlays(|overlays| overlays.swap(i, to));
                        self.select(section, Row::Overlay(to));
                    }
                }
            }
            Row::PoolModel(i, j) => {
                let len = self.own_pool().map_or(0, |pool| pool[i].models.len());
                if let Some(to) = target(j, len) {
                    if self.may_edit(row) {
                        self.set_pool(|pool| pool[i].models.swap(j, to));
                        self.select(section, Row::PoolModel(i, to));
                    }
                }
            }
            Row::PoolAgent(_) => {
                self.notice = Some(
                    "Agents are stored by name; only the order of their models matters.".into(),
                )
            }
            _ => {}
        }
        EditorEvent::None
    }

    /// `u`: clear an override back to its inherited value, or a custom
    /// workspace back to the default one.
    fn use_default(&mut self, row: Row) {
        let row = match row {
            Row::PoolAgent(_) | Row::PoolModel(..) | Row::AddModel(_) => Row::PoolMode,
            row => row,
        };
        if !matches!(
            row,
            Row::Agent | Row::Model | Row::PoolMode | Row::Workspace
        ) || !self.may_edit(row)
        {
            return;
        }
        match row {
            Row::Agent => {
                self.draft.agent = OverrideEdit::Inherit;
                self.changed(|field| *field == TaskEditorField::Agent);
            }
            Row::Model => {
                self.draft.model = OverrideEdit::Inherit;
                self.changed(|field| *field == TaskEditorField::Model);
            }
            Row::PoolMode => {
                self.draft.pool = OverrideEdit::Inherit;
                self.pool_changed();
                self.select(&TaskEditorSection::Agents, Row::PoolMode);
            }
            _ => self.set_workspace(TaskWorkspace::Default),
        }
    }

    /// `z`: put a field back to what is stored (or, for a new task, to its
    /// starting value). Other fields keep their edits.
    fn undo(&mut self, row: Row) {
        if self.locked().is_some() || matches!(row, Row::Approval(_) | Row::InheritedOverlay(_)) {
            return;
        }
        let pristine = candidate_from_baseline(&self.baseline);
        match row {
            Row::Name => {
                if let (Some(create), Some(first)) = (&mut self.draft.create, pristine.create) {
                    create.name = first.name;
                    self.changed(|field| *field == TaskEditorField::Name);
                }
            }
            Row::Workspace if self.is_new() => self.set_workspace(TaskWorkspace::Default),
            Row::MountScope => {
                if let (Some(create), Some(first)) = (&mut self.draft.create, pristine.create) {
                    create.mount_scope = first.mount_scope;
                    self.changed(|field| *field == TaskEditorField::MountScope);
                }
            }
            Row::Description => {
                self.draft.description = pristine.description;
                self.changed(|field| *field == TaskEditorField::Description);
            }
            Row::Interval => {
                self.draft.interval = pristine.interval;
                self.changed(|field| *field == TaskEditorField::Interval);
            }
            Row::Agent => {
                self.draft.agent = pristine.agent;
                self.changed(|field| *field == TaskEditorField::Agent);
            }
            Row::Model => {
                self.draft.model = pristine.model;
                self.changed(|field| *field == TaskEditorField::Model);
            }
            Row::PoolMode
            | Row::PoolAgent(_)
            | Row::PoolModel(..)
            | Row::AddModel(_)
            | Row::AddAgent => {
                self.draft.pool = pristine.pool;
                self.pool_changed();
            }
            Row::Overlay(_) | Row::AddOverlay => {
                self.draft.overlays = pristine.overlays;
                self.overlays_changed();
            }
            Row::Prerequisites => {
                self.draft.prerequisites = pristine.prerequisites;
                self.changed(|field| *field == TaskEditorField::Prerequisites);
            }
            Row::Workspace | Row::Approval(_) | Row::InheritedOverlay(_) => {}
        }
        self.moved();
    }

    /// An approval is for one path, so a different workspace drops them all.
    fn set_workspace(&mut self, workspace: TaskWorkspace) {
        if let Some(create) = &mut self.draft.create {
            if create.workspace != workspace {
                create.workspace = workspace;
                create.approvals.clear();
                self.approvals.clear();
            }
        }
        self.changed(|field| {
            matches!(
                field,
                TaskEditorField::Workspace | TaskEditorField::MountScope
            )
        });
    }

    // ── Text input ───────────────────────────────────────────────────────

    /// Insert text as data, never as editor commands.
    pub fn paste(&mut self, text: &str) {
        if self.link == Link::Waiting
            || self.locked().is_some()
            || self.confirm_discard
            || self.confirm_text
        {
            return;
        }
        let Some(input) = &mut self.text else { return };
        let text: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|ch| !ch.is_control() || (input.edit.multiline && matches!(*ch, '\n' | '\t')))
            .collect();
        input.edit.insert_text(&text);
    }

    fn text_key(&mut self, key: KeyEvent) -> EditorEvent {
        let locked = self.locked().is_some();
        let Some(input) = self.text.as_mut() else {
            return EditorEvent::None;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.confirm_text {
            match discard_key(key) {
                Some(DiscardChoice::Discard) if !ctrl => {
                    self.text = None;
                    self.confirm_text = false;
                }
                Some(DiscardChoice::Keep) => self.confirm_text = false,
                _ => {}
            }
            return EditorEvent::None;
        }
        let multiline = input.edit.multiline;
        if locked {
            // A concurrent deletion or uncertain save can arrive with an
            // input still open. Keep previously typed text available for
            // reference, but allow no new changes while the draft is locked.
            let finishing = (key.code == KeyCode::Enter && (!multiline || ctrl || shift))
                || (multiline && ctrl && key.code == KeyCode::Char('s'));
            let browsing = matches!(
                key.code,
                KeyCode::Esc
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            );
            if !finishing && !browsing {
                return EditorEvent::None;
            }
        }
        match key.code {
            KeyCode::Esc => {
                self.notice = None;
                // A long text is not dropped by one key press.
                if multiline && input.changed() {
                    self.confirm_text = true;
                } else {
                    self.text = None;
                }
            }
            KeyCode::Enter if multiline && !ctrl && !shift => input.edit.insert_newline(),
            // A pasted line feed arrives as Ctrl-J.
            KeyCode::Char('j') if multiline && ctrl => input.edit.insert_newline(),
            KeyCode::Char('s') if multiline && ctrl => return self.commit(),
            KeyCode::Enter => return self.commit(),
            KeyCode::Up if multiline => input.edit.move_vertical(-1),
            KeyCode::Down if multiline => input.edit.move_vertical(1),
            KeyCode::PageUp | KeyCode::PageDown if multiline => {
                input.edit.move_page(key.code == KeyCode::PageDown)
            }
            KeyCode::Left if ctrl => input.edit.move_word_left(),
            KeyCode::Right if ctrl => input.edit.move_word_right(),
            KeyCode::Backspace if ctrl => input.edit.backspace_word(),
            _ => {
                single_line_key(&mut input.edit, key);
            }
        }
        EditorEvent::None
    }

    /// Put the typed text into the draft. Only an empty value that has a
    /// clearer action of its own is turned back; everything else is judged
    /// by the next check.
    fn commit(&mut self) -> EditorEvent {
        let Some(input) = self.text.as_ref() else {
            return EditorEvent::None;
        };
        let target = input.target;
        if !input.changed() {
            self.text = None;
            self.notice = None;
            return if target == TextTarget::WorkspacePath && self.custom_workspace() {
                self.check()
            } else {
                EditorEvent::None
            };
        }
        let raw = input.edit.text.clone();
        let value = if target == TextTarget::WorkspacePath {
            raw.clone()
        } else {
            raw.trim().to_owned()
        };
        let refusal = match target {
            _ if !value.is_empty() => None,
            TextTarget::WorkspacePath => {
                Some("Type a path, or press Esc and then u for the default task workspace.")
            }
            TextTarget::Agent | TextTarget::Model => {
                Some("Type a value, or press Esc and then u to use the inherited one.")
            }
            TextTarget::Overlay(Some(_))
            | TextTarget::PoolAgent(Some(_))
            | TextTarget::PoolModel(_, Some(_)) => {
                Some("Type a value, or press Esc and then d to remove this entry.")
            }
            TextTarget::Overlay(None)
            | TextTarget::PoolAgent(None)
            | TextTarget::PoolModel(_, None) => {
                self.text = None;
                self.notice = None;
                return EditorEvent::None;
            }
            TextTarget::Name | TextTarget::Description | TextTarget::Interval => None,
        };
        if let Some(message) = refusal {
            self.notice = Some(message.into());
            return EditorEvent::None;
        }
        let input = self.text.take().expect("open text input");
        match input.list {
            Some(InputList::Overlays(overlays)) => self.draft.overlays = Change::Set(overlays),
            Some(InputList::Pool(pool)) => self.draft.pool = OverrideEdit::Set(pool),
            None => {}
        }
        self.notice = None;
        let agents = TaskEditorSection::Agents;
        match target {
            TextTarget::Name => {
                if let Some(create) = &mut self.draft.create {
                    create.name = value;
                }
                self.changed(|field| *field == TaskEditorField::Name);
            }
            TextTarget::Description => {
                self.draft.description = Change::Set(raw);
                self.changed(|field| *field == TaskEditorField::Description);
            }
            TextTarget::Interval => {
                self.draft.interval = Change::Set(value);
                self.changed(|field| *field == TaskEditorField::Interval);
            }
            TextTarget::WorkspacePath => {
                self.set_workspace(TaskWorkspace::Custom(PathBuf::from(value)));
                // Which approvals this path needs is Layer 2's to say; ask
                // now so the section can show them.
                return self.check();
            }
            TextTarget::Agent => {
                self.draft.agent = OverrideEdit::Set(value);
                self.changed(|field| *field == TaskEditorField::Agent);
            }
            TextTarget::Model => {
                self.draft.model = OverrideEdit::Set(value);
                self.changed(|field| *field == TaskEditorField::Model);
            }
            TextTarget::Overlay(Some(i)) => {
                self.set_overlays(|overlays| overlays[i] = value);
                self.select(&TaskEditorSection::Overlays, Row::Overlay(i));
            }
            TextTarget::Overlay(None) => {
                self.set_overlays(|overlays| overlays.push(value));
                self.select(&TaskEditorSection::Overlays, Row::AddOverlay);
            }
            TextTarget::PoolAgent(Some(i)) => {
                self.set_pool(|pool| pool[i].agent = value);
                self.select(&agents, Row::PoolAgent(i));
            }
            TextTarget::PoolAgent(None) => {
                self.set_pool(|pool| {
                    pool.push(TaskPoolAgent {
                        agent: value,
                        models: Vec::new(),
                    })
                });
                if let Some(last) = self.own_pool().and_then(|pool| pool.len().checked_sub(1)) {
                    self.select(&agents, Row::AddModel(last));
                }
            }
            TextTarget::PoolModel(i, Some(j)) => {
                self.set_pool(|pool| pool[i].models[j] = value);
                self.select(&agents, Row::PoolModel(i, j));
            }
            TextTarget::PoolModel(i, None) => {
                self.set_pool(|pool| pool[i].models.push(value));
                self.select(&agents, Row::AddModel(i));
            }
        }
        EditorEvent::None
    }
}

fn own<'a, T>(edit: &'a OverrideEdit<T>, view: &'a OverrideView<T>) -> Option<&'a T> {
    match edit {
        OverrideEdit::Keep => view.own.as_ref(),
        OverrideEdit::Inherit => None,
        OverrideEdit::Set(value) => Some(value),
    }
}

#[cfg(test)]
#[path = "squad_task_editor/tests.rs"]
pub(crate) mod tests;
