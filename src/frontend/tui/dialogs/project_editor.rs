//! Project editor and deletion dialogs (WI 0118): key capture and draft
//! bookkeeping only.
//!
//! Everything this module shows comes from Layer 2: the baseline
//! (`ProjectEditorBaseline`), the whole-candidate preview, the batch-save
//! result, the approval review and the action projection. The draft is the
//! one `ProjectEditorCandidate` the user is building; section screens only
//! change that draft. Nothing here validates, authorizes, diffs or decides
//! availability — the review screen shows what `EditorPreview` returns and
//! Save is offered only when that preview admits the candidate.
use crate::data::frontend_protocol::{RepoDraftSourceWire, RepoDraftWire};
use crate::data::project::{
    BindingMountScope, CandidateConfigChange, CandidatePrimary, CandidateRepo,
    ProjectActionProjection, ProjectEditorBaseline, ProjectEditorCandidate, ProjectEditorField,
    ProjectEditorIssue, ProjectEditorPreview, ProjectId, ProjectManagementAction, SetupSource,
};
use crate::frontend::tui::text_edit::TextEdit;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// One screen of the editor. Esc always backs out exactly one screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// The centered overview listing the sections.
    Overview,
    /// Project details: name, repositories and mount scopes, primary, setup source.
    Details,
    /// Ordinary project configuration with effective value and provenance.
    Settings,
    /// Final review of the whole draft (Layer 2 preview) and the one Save.
    Review,
    /// Repair entry: the approval binding diff of a changed project.
    Approval,
}

/// A section the overview lists. The set depends only on what the baseline
/// carries (`read_only`, `approval_review`), not on any local policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Approval,
    Details,
    Settings,
    Review,
}
impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Self::Approval => "Review changes and approve",
            Self::Details => "Project details",
            Self::Settings => "Project settings",
            Self::Review => "Review and save",
        }
    }
    fn screen(self) -> Screen {
        match self {
            Self::Approval => Screen::Approval,
            Self::Details => Screen::Details,
            Self::Settings => Screen::Settings,
            Self::Review => Screen::Review,
        }
    }
}

/// Which text field is being typed into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextTarget {
    Name,
    AddRepository,
    Config(String),
}

/// What the app must do after a key. The app sends the matching Layer 2
/// request; the editor never talks to Layer 2 itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorAction {
    None,
    /// Close the editor (nothing pending, or the user chose to discard).
    Close,
    /// Validate the whole draft (`EditorPreview`).
    Preview,
    /// Commit the whole draft (`EditorSave`).
    Save,
    /// Approve the reviewed revision (`Approve`).
    Approve {
        revision: String,
    },
}

/// A row of the details screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailRow {
    Name,
    Repo(usize),
    AddRepo,
    SetupSource,
}

pub struct ProjectEditor {
    pub project_id: ProjectId,
    /// The latest baseline Layer 2 returned (refreshed after a refusal).
    pub baseline: ProjectEditorBaseline,
    /// The unchanged candidate of the baseline the draft was started from;
    /// "unsaved changes" means the draft differs from it.
    pristine: ProjectEditorCandidate,
    /// The whole draft. Preview and Save send exactly this value.
    pub draft: ProjectEditorCandidate,
    pub screen: Screen,
    pub overview_cursor: usize,
    pub details_cursor: usize,
    /// Render-owned viewport; focus changes do not reset the list to its top.
    pub details_offset: std::cell::Cell<usize>,
    pub settings_cursor: usize,
    /// Focused repository action menu.
    pub repository: Option<usize>,
    pub repository_action: usize,
    pub text: Option<(TextTarget, TextEdit)>,
    /// The latest preview of the draft, if it is still current.
    pub preview: Option<ProjectEditorPreview>,
    /// Issues from the latest preview or refused save.
    pub issues: Vec<ProjectEditorIssue>,
    /// The last save was refused against a revision that has since changed:
    /// the draft is kept and the user may review it against the refreshed
    /// baseline explicitly (never merged automatically).
    pub stale: bool,
    pub notice: Option<String>,
    pub confirm_discard: bool,
    pub scroll: u16,
}

impl ProjectEditor {
    pub fn new(mut baseline: ProjectEditorBaseline) -> Self {
        // Scope comes from the shared catalogue, not a second key allowlist.
        baseline.config.retain(|entry| {
            crate::data::config::fields::resolve(&entry.key).is_ok_and(|resolved| {
                use crate::data::config::fields::{FileKind, KeyScope};
                resolved.key.scope != KeyScope::ProjectMeta
                    && FileKind::Project.admits(resolved.key.scope)
            })
        });
        let pristine = crate::command::project::editor::candidate_from_baseline(&baseline);
        // A repair entry opens on the overview too; the review is its first
        // section.
        Self {
            project_id: baseline.project_id,
            draft: pristine.clone(),
            pristine,
            baseline,
            screen: Screen::Overview,
            overview_cursor: 0,
            details_cursor: 0,
            details_offset: std::cell::Cell::new(0),
            settings_cursor: 0,
            repository: None,
            repository_action: 0,
            text: None,
            preview: None,
            issues: vec![],
            stale: false,
            notice: None,
            confirm_discard: false,
            scroll: 0,
        }
    }

    pub fn actions(&self) -> &ProjectActionProjection {
        &self.baseline.actions
    }
    pub fn read_only(&self) -> bool {
        self.baseline.read_only
    }
    fn may(&self, action: ProjectManagementAction) -> bool {
        !self.read_only() && self.actions().is_available(action)
    }
    pub fn may_edit_metadata(&self) -> bool {
        self.may(ProjectManagementAction::EditMetadata)
    }
    pub fn may_edit_config(&self) -> bool {
        self.may(ProjectManagementAction::EditConfig)
    }

    pub fn sections(&self) -> Vec<Section> {
        let mut sections = vec![];
        if self.baseline.approval_review.is_some() {
            sections.push(Section::Approval);
        }
        sections.push(Section::Details);
        if !self.baseline.config.is_empty() {
            sections.push(Section::Settings);
        }
        if !self.read_only() {
            sections.push(Section::Review);
        }
        sections
    }

    /// Whether the draft differs from the baseline it was opened from.
    pub fn dirty(&self) -> bool {
        self.draft.metadata != self.pristine.metadata || !self.draft.config.is_empty()
    }

    /// A save was admitted: nothing is pending any more.
    pub fn saved(&mut self, baseline: ProjectEditorBaseline) {
        *self = Self::new(baseline);
    }

    /// A save was refused: keep the whole draft, show the issues and adopt
    /// the fresh baseline for display. The draft keeps its opening revision
    /// until the user explicitly reviews against the new one.
    pub fn refused(
        &mut self,
        issues: Vec<ProjectEditorIssue>,
        baseline: Option<ProjectEditorBaseline>,
    ) {
        if let Some(baseline) = baseline {
            self.stale = baseline.revision != self.draft.opening_revision;
            self.baseline = Self::new(baseline).baseline;
        }
        self.preview = None;
        self.issues = issues;
        self.screen = Screen::Review;
        self.scroll = 0;
    }

    /// Show a preview. Returns `true` when it found that another save landed
    /// after this draft was opened: the caller then fetches the newer
    /// baseline (see [`Self::baseline_refreshed`]) and the draft is kept.
    pub fn previewed(&mut self, preview: ProjectEditorPreview) -> bool {
        let conflict = preview.baseline_revision != self.draft.opening_revision
            || preview
                .issues
                .iter()
                .any(|i| i.code == "project_revision_conflict");
        self.issues = preview.issues.clone();
        self.preview = Some(preview);
        conflict
    }

    /// A newer baseline arrived for a stale preview: keep the whole draft,
    /// display the new baseline and offer an explicit review (`r`).
    pub fn baseline_refreshed(&mut self, baseline: ProjectEditorBaseline) {
        self.stale = baseline.revision != self.draft.opening_revision;
        self.baseline = Self::new(baseline).baseline;
    }

    /// The draft changed: any preview no longer describes it.
    fn touched(&mut self) {
        self.preview = None;
        self.notice = None;
    }

    pub fn issues_for(&self, field: &ProjectEditorField) -> Vec<&ProjectEditorIssue> {
        self.issues.iter().filter(|i| &i.field == field).collect()
    }

    // ── Draft views ─────────────────────────────────────────────────────

    pub fn detail_rows(&self) -> Vec<DetailRow> {
        let mut rows = vec![DetailRow::Name];
        rows.extend((0..self.draft.metadata.repos.len()).map(DetailRow::Repo));
        if self.may_edit_metadata() {
            rows.push(DetailRow::AddRepo);
        }
        rows.push(DetailRow::SetupSource);
        rows
    }

    /// Display fields of draft repository `index`: slug, source, mount scope,
    /// whether it is primary, and whether it is new.
    pub fn repo_view(
        &self,
        index: usize,
    ) -> Option<(String, String, BindingMountScope, bool, bool)> {
        let repo = self.draft.metadata.repos.get(index)?;
        let primary = match &self.draft.metadata.primary {
            CandidatePrimary::Index(i) => *i == index,
            CandidatePrimary::Existing(id) => {
                matches!(repo, CandidateRepo::Existing { id: rid, .. } if rid == id)
            }
            CandidatePrimary::Unselected => false,
        };
        Some(match repo {
            CandidateRepo::Existing { id, mount_scope } => {
                let base = self.baseline.repos.iter().find(|r| r.id == *id);
                (
                    base.map_or_else(|| id.to_string(), |r| r.slug.clone()),
                    base.map_or_else(String::new, |r| r.source.clone()),
                    mount_scope
                        .or(base.map(|r| r.mount_scope))
                        .unwrap_or_default(),
                    primary,
                    false,
                )
            }
            CandidateRepo::New { repo } => (
                repo.slug
                    .clone()
                    .unwrap_or_else(|| "(from directory name)".into()),
                match &repo.source {
                    RepoDraftSourceWire::Local { path } => path.display().to_string(),
                    RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
                },
                repo.mount_scope.unwrap_or_default(),
                primary,
                true,
            ),
        })
    }

    /// The value the draft gives config key `key`: `Some(Some(v))` staged
    /// set, `Some(None)` staged unset, `None` unchanged.
    pub fn staged_config(&self, key: &str) -> Option<Option<&serde_json::Value>> {
        self.draft
            .config
            .iter()
            .find(|c| c.key() == key)
            .map(|c| match c {
                CandidateConfigChange::Set { value, .. } => Some(value),
                CandidateConfigChange::Unset { .. } => None,
            })
    }

    /// Adapt the draft to the config-show table. Effective values describe
    /// the saved configuration until the whole candidate is committed.
    pub fn config_table(&self) -> super::ConfigShowState {
        use crate::data::config::{
            fields,
            show::{ConfigRowKind, ConfigShowRow},
        };
        let rows = self
            .baseline
            .config
            .iter()
            .map(|entry| {
                let hint = fields::resolve(&entry.key).ok().map(|r| {
                    format!(
                        "{} · {}",
                        crate::command::commands::config::value_hint(r.key)
                            .unwrap_or_else(|| r.key.kind.describe()),
                        r.key.doc
                    )
                });
                let draft = match self.staged_config(&entry.key) {
                    Some(Some(value)) => format!("{} *", display_value(value)),
                    Some(None) => "(inherit) *".into(),
                    None => entry
                        .project_value
                        .as_ref()
                        .map(display_value)
                        .unwrap_or_default(),
                };
                ConfigShowRow {
                    field: entry.key.clone(),
                    global: entry.provenance.clone(),
                    repo: draft,
                    project: String::new(),
                    effective: entry
                        .effective_value
                        .as_ref()
                        .map(display_value)
                        .unwrap_or_default(),
                    read_only: !entry.settable || !self.may_edit_config(),
                    global_writable: false,
                    repo_writable: entry.settable && self.may_edit_config(),
                    project_writable: entry.settable && self.may_edit_config(),
                    value_hint: hint,
                    shape: ConfigRowKind::Scalar,
                }
            })
            .collect();
        let mut editor = TextEdit::new(false);
        if let Some((TextTarget::Config(_), edit)) = &self.text {
            editor.set_text(&edit.text);
            editor.cursor = edit.cursor;
        }
        super::ConfigShowState {
            rows,
            selected: self.settings_cursor,
            editing: self.text.is_some(),
            edit_column: 1,
            editor,
            new_entry: None,
            error: self.notice.clone(),
        }
    }

    // ── Keys ────────────────────────────────────────────────────────────

    pub fn key(&mut self, key: KeyEvent) -> EditorAction {
        if self.confirm_discard {
            return match key.code {
                KeyCode::Char('d') | KeyCode::Char('D') => EditorAction::Close,
                KeyCode::Esc | KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Enter => {
                    self.confirm_discard = false;
                    EditorAction::None
                }
                _ => EditorAction::None,
            };
        }
        if let Some(index) = self.repository {
            match key.code {
                KeyCode::Esc => self.repository = None,
                KeyCode::Up => self.repository_action = self.repository_action.saturating_sub(1),
                KeyCode::Down => self.repository_action = (self.repository_action + 1).min(2),
                KeyCode::Enter if self.may_edit_metadata() => match self.repository_action {
                    0 => self.make_primary(index),
                    1 => self.toggle_mount_scope(index),
                    _ => {
                        self.remove_repo(index);
                        self.repository = None;
                        self.details_cursor = self.details_cursor.min(self.detail_rows().len() - 1);
                    }
                },
                _ => {}
            }
            return EditorAction::None;
        }
        if self.text.is_some() {
            return self.text_key(key);
        }
        match key.code {
            KeyCode::PageUp if self.screen == Screen::Details => {
                self.details_cursor = self.details_cursor.saturating_sub(5);
                return EditorAction::None;
            }
            KeyCode::PageDown if self.screen == Screen::Details => {
                self.details_cursor = (self.details_cursor + 5).min(self.detail_rows().len() - 1);
                return EditorAction::None;
            }
            KeyCode::PageUp if self.screen == Screen::Settings => {
                self.settings_cursor = self.settings_cursor.saturating_sub(10);
                return EditorAction::None;
            }
            KeyCode::PageDown if self.screen == Screen::Settings => {
                self.settings_cursor =
                    (self.settings_cursor + 10).min(self.baseline.config.len().saturating_sub(1));
                return EditorAction::None;
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(5);
                return EditorAction::None;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(5);
                return EditorAction::None;
            }
            _ => {}
        }
        match self.screen {
            Screen::Overview => self.overview_key(key),
            Screen::Details => self.details_key(key),
            Screen::Settings => self.settings_key(key),
            Screen::Review => self.review_key(key),
            Screen::Approval => self.approval_key(key),
        }
    }

    fn back(&mut self) {
        self.screen = Screen::Overview;
        self.scroll = 0;
    }

    fn overview_key(&mut self, key: KeyEvent) -> EditorAction {
        let sections = self.sections();
        match key.code {
            KeyCode::Esc => {
                if self.dirty() {
                    self.confirm_discard = true;
                    EditorAction::None
                } else {
                    EditorAction::Close
                }
            }
            KeyCode::Up => {
                self.overview_cursor = self.overview_cursor.saturating_sub(1);
                EditorAction::None
            }
            KeyCode::Down => {
                self.overview_cursor = (self.overview_cursor + 1).min(sections.len() - 1);
                EditorAction::None
            }
            KeyCode::Enter => {
                let section = sections[self.overview_cursor.min(sections.len() - 1)];
                self.screen = section.screen();
                self.scroll = 0;
                if section == Section::Review {
                    EditorAction::Preview
                } else {
                    EditorAction::None
                }
            }
            _ => EditorAction::None,
        }
    }

    fn details_key(&mut self, key: KeyEvent) -> EditorAction {
        let rows = self.detail_rows();
        let row = rows[self.details_cursor.min(rows.len() - 1)];
        let editable = self.may_edit_metadata();
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Up => self.details_cursor = self.details_cursor.saturating_sub(1),
            KeyCode::Down => self.details_cursor = (self.details_cursor + 1).min(rows.len() - 1),
            KeyCode::Home => self.details_cursor = 0,
            KeyCode::End => self.details_cursor = rows.len() - 1,
            _ if !editable => {}
            KeyCode::Enter => match row {
                DetailRow::Name => {
                    let mut edit = TextEdit::new(false);
                    edit.set_text(&self.draft.metadata.name);
                    edit.move_end();
                    self.text = Some((TextTarget::Name, edit));
                }
                DetailRow::AddRepo => {
                    self.text = Some((TextTarget::AddRepository, TextEdit::new(false)))
                }
                DetailRow::SetupSource => self.toggle_setup_source(),
                DetailRow::Repo(i) => {
                    self.repository = Some(i);
                    self.repository_action = 0;
                }
            },
            KeyCode::Char(' ') if row == DetailRow::SetupSource => self.toggle_setup_source(),
            KeyCode::Char('p') => {
                if let DetailRow::Repo(i) = row {
                    self.make_primary(i)
                }
            }
            KeyCode::Char('m') => {
                if let DetailRow::Repo(i) = row {
                    self.toggle_mount_scope(i)
                }
            }
            KeyCode::Char('r') | KeyCode::Delete => {
                if let DetailRow::Repo(i) = row {
                    self.remove_repo(i);
                    let rows = self.detail_rows().len();
                    self.details_cursor = self.details_cursor.min(rows - 1);
                }
            }
            _ => {}
        }
        EditorAction::None
    }

    fn toggle_setup_source(&mut self) {
        self.draft.metadata.setup_source = match self.draft.metadata.setup_source {
            SetupSource::PrimaryRepo => SetupSource::Project,
            SetupSource::Project => SetupSource::PrimaryRepo,
        };
        self.touched();
    }

    fn make_primary(&mut self, index: usize) {
        self.draft.metadata.primary = match &self.draft.metadata.repos[index] {
            CandidateRepo::Existing { id, .. } => CandidatePrimary::Existing(*id),
            CandidateRepo::New { .. } => CandidatePrimary::Index(index),
        };
        self.touched();
    }

    fn toggle_mount_scope(&mut self, index: usize) {
        let flip = |s: BindingMountScope| match s {
            BindingMountScope::GitRoot => BindingMountScope::Directory,
            BindingMountScope::Directory => BindingMountScope::GitRoot,
        };
        let baseline = &self.baseline.repos;
        match &mut self.draft.metadata.repos[index] {
            CandidateRepo::Existing { id, mount_scope } => {
                let base = baseline.iter().find(|r| r.id == *id).map(|r| r.mount_scope);
                let next = flip(mount_scope.or(base).unwrap_or_default());
                // An unchanged scope is not a change.
                *mount_scope = (Some(next) != base).then_some(next);
            }
            CandidateRepo::New { repo } => {
                repo.mount_scope = Some(flip(repo.mount_scope.unwrap_or_default()));
            }
        }
        self.touched();
    }

    fn remove_repo(&mut self, index: usize) {
        let removed = self.draft.metadata.repos.remove(index);
        // Keep an index primary pointing at the same entry. Removing the
        // chosen primary leaves no primary: the user must choose another,
        // and Layer 2 reports `project_primary_required` until they do.
        let primary = &mut self.draft.metadata.primary;
        match (primary.clone(), removed) {
            (CandidatePrimary::Index(i), _) if i == index => {
                *primary = CandidatePrimary::Unselected;
            }
            (CandidatePrimary::Index(i), _) if i > index => {
                *primary = CandidatePrimary::Index(i - 1);
            }
            (CandidatePrimary::Existing(id), CandidateRepo::Existing { id: gone, .. })
                if id == gone =>
            {
                *primary = CandidatePrimary::Unselected;
            }
            _ => {}
        }
        self.touched();
    }

    fn settings_key(&mut self, key: KeyEvent) -> EditorAction {
        let count = self.baseline.config.len();
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Up => self.settings_cursor = self.settings_cursor.saturating_sub(1),
            KeyCode::Down => {
                self.settings_cursor = (self.settings_cursor + 1).min(count.saturating_sub(1))
            }
            _ if !self.may_edit_config() => {}
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(entry) = self.baseline.config.get(self.settings_cursor) {
                    if entry.settable {
                        let current = match self.staged_config(&entry.key) {
                            Some(v) => v.cloned(),
                            None => entry.project_value.clone(),
                        };
                        self.notice = None;
                        let mut edit = TextEdit::new(false);
                        edit.set_text(&current.map(|v| display_value(&v)).unwrap_or_default());
                        edit.move_end();
                        self.text = Some((TextTarget::Config(entry.key.clone()), edit));
                    }
                }
            }
            KeyCode::Char('u') | KeyCode::Delete => {
                if let Some(entry) = self.baseline.config.get(self.settings_cursor).cloned() {
                    if entry.settable {
                        self.draft.config.retain(|c| c.key() != entry.key);
                        if entry.project_value.is_some() {
                            self.draft
                                .config
                                .push(CandidateConfigChange::Unset { key: entry.key });
                        }
                        self.touched();
                    }
                }
            }
            _ => {}
        }
        EditorAction::None
    }

    fn review_key(&mut self, key: KeyEvent) -> EditorAction {
        match key.code {
            KeyCode::Esc => {
                self.back();
                EditorAction::None
            }
            KeyCode::Enter | KeyCode::Char('s') => {
                if self.save_offered() {
                    EditorAction::Save
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('v') => EditorAction::Preview,
            // Explicitly review the kept draft against the refreshed baseline.
            KeyCode::Char('r') if self.stale => {
                self.draft.opening_revision = self.baseline.revision.clone();
                self.pristine.opening_revision = self.baseline.revision.clone();
                self.stale = false;
                self.touched();
                EditorAction::Preview
            }
            _ => EditorAction::None,
        }
    }

    /// Save is offered only for a changed draft whose current preview Layer 2
    /// admitted.
    pub fn save_offered(&self) -> bool {
        self.dirty()
            && !self.stale
            && self
                .preview
                .as_ref()
                .is_some_and(|p| p.ok && p.baseline_revision == self.draft.opening_revision)
    }

    fn approval_key(&mut self, key: KeyEvent) -> EditorAction {
        match key.code {
            KeyCode::Esc => {
                self.back();
                EditorAction::None
            }
            KeyCode::Char('a') if self.approve_offered() => EditorAction::Approve {
                revision: self
                    .baseline
                    .approval_review
                    .as_ref()
                    .map(|r| r.current_revision.clone())
                    .unwrap_or_default(),
            },
            _ => EditorAction::None,
        }
    }

    pub fn approve_offered(&self) -> bool {
        self.baseline.approval_review.is_some()
            && self
                .actions()
                .is_available(ProjectManagementAction::Approve)
    }

    fn text_key(&mut self, key: KeyEvent) -> EditorAction {
        let (target, edit) = self.text.as_mut().unwrap();
        match key.code {
            KeyCode::Esc => {
                self.text = None;
                self.notice = None;
            }
            KeyCode::Enter => {
                let value = edit.text.clone();
                let target = target.clone();
                if let TextTarget::Config(ref field) = target {
                    use crate::data::config::fields;
                    let result = fields::resolve(field)
                        .and_then(|r| fields::parse_input(r.key, value.trim()));
                    if let Err(error) = result {
                        self.notice = Some(format!("{error}. Correct the value using the format help, then press Enter; Esc cancels this edit."));
                        return EditorAction::None;
                    }
                }
                self.text = None;
                self.commit_text(target, value);
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
            {
                edit.insert_char(c)
            }
            KeyCode::Backspace => edit.backspace(),
            KeyCode::Delete => edit.delete(),
            KeyCode::Left => edit.move_left(),
            KeyCode::Right => edit.move_right(),
            KeyCode::Home => edit.move_home(),
            KeyCode::End => edit.move_end(),
            _ => {}
        }
        EditorAction::None
    }

    fn commit_text(&mut self, target: TextTarget, value: String) {
        match target {
            TextTarget::Name => self.draft.metadata.name = value,
            TextTarget::AddRepository => {
                if value.trim().is_empty() {
                    return;
                }
                self.draft.metadata.repos.push(CandidateRepo::New {
                    repo: RepoDraftWire {
                        slug: None,
                        source: RepoDraftSourceWire::Local {
                            path: value.trim().into(),
                        },
                        mount_scope: None,
                    },
                });
            }
            TextTarget::Config(key) => {
                self.draft.config.retain(|c| c.key() != key);
                let base = self
                    .baseline
                    .config
                    .iter()
                    .find(|e| e.key == key)
                    .and_then(|e| e.project_value.clone());
                let value = serde_json::Value::String(value.trim().to_string());
                // Typing back the stored value stages nothing.
                if base.as_ref() != Some(&value) {
                    self.draft
                        .config
                        .push(CandidateConfigChange::Set { key, value });
                }
            }
        }
        self.touched();
    }
}

/// A value for display: strings without quotes, everything else as JSON.
pub fn display_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The deletion confirmation for one highlighted project. The folder and
/// "repositories remain" wording come from the projection's Delete hint.
pub struct ProjectDeleteConfirm {
    pub project_id: ProjectId,
    pub name: String,
    pub revision: String,
    /// Layer 2's description of what deletion removes.
    pub hint: String,
    /// Display roots of the repositories that stay on disk.
    pub repos: Vec<String>,
    /// Focus is on Delete (Cancel is the default).
    pub delete_focused: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteAction {
    None,
    Cancel,
    Confirm,
}

impl ProjectDeleteConfirm {
    pub fn key(&mut self, key: KeyEvent) -> DeleteAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => DeleteAction::Cancel,
            KeyCode::Char('y') | KeyCode::Char('Y') => DeleteAction::Confirm,
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                self.delete_focused = !self.delete_focused;
                DeleteAction::None
            }
            KeyCode::Enter if self.delete_focused => DeleteAction::Confirm,
            KeyCode::Enter => DeleteAction::Cancel,
            _ => DeleteAction::None,
        }
    }
}
