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
use super::config_edit;
use crate::data::config::fields::{self, MapMemberName, ParsedEdit};
use crate::data::config::show::{
    list_items, ConfigDisposition, ConfigListEdit, ConfigRowCapabilities, ConfigRowKind,
    ConfigRowMeta,
};
use crate::data::frontend_protocol::{RepoDraftSourceWire, RepoDraftWire};
use crate::data::project::ProjectErrorCode;
use crate::data::project::{
    stage_config_change, BindingMountScope, CandidateConfigChange, CandidatePrimary, CandidateRepo,
    ProjectActionProjection, ProjectConfigEntry, ProjectEditorBaseline, ProjectEditorCandidate,
    ProjectEditorField, ProjectEditorIssue, ProjectEditorPreview, ProjectId,
    ProjectManagementAction, ProjectSettingsContext, ProjectSettingsError, ProjectSettingsView,
    SetupSource,
};
use crate::frontend::tui::text_edit::TextEdit;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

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
    /// The whole value of a leaf or map member, at its canonical key.
    Config(String),
    /// Ctrl+N, first step: the name of a new member of map `header`.
    NewMember {
        header: String,
    },
    /// Ctrl+N, second step: the value of new member `key` of map `header`.
    MemberValue {
        header: String,
        key: String,
    },
    /// One entry of list `list`: `None` appends, `Some(n)` replaces the
    /// draft's own (project-scope) entry `n`.
    ListEntry {
        list: String,
        index: Option<usize>,
    },
}

/// One visible row of the settings screen, derived from the command's rows
/// plus the draft's staged changes (WI 0166). Navigation, selection and
/// paging use these rows, never the number of baseline entries.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsRow {
    /// Identity for selection: a config key, a collection header path, or
    /// `<list>.<n>` for a list entry (a label, never a write path).
    pub key: String,
    pub shape: ConfigRowKind,
    /// The project file's typed value when the editor opened.
    pub saved: Option<Value>,
    /// The draft's typed project value (the staged value when changed).
    pub draft: Option<Value>,
    /// The draft changes this row (it carries the change marker).
    pub changed: bool,
    /// The project file sets nothing here yet: a member added in this draft.
    pub added: bool,
    /// Saved effective value and its provenance — never a live merge.
    pub effective: Option<Value>,
    pub provenance: String,
    pub settable: bool,
    pub meta: ConfigRowMeta,
}

impl SettingsRow {
    /// The map header path or list key this row belongs to.
    pub fn collection(&self) -> Option<&str> {
        self.meta.collection.as_deref().or(match self.shape {
            ConfigRowKind::MapHeader { .. } | ConfigRowKind::ListHeader { .. } => Some(&self.key),
            _ => None,
        })
    }
}

/// Capabilities of a member or entry the command has not listed yet (one the
/// draft added): whatever adding allowed on its header.
fn member_meta(header: &ConfigRowMeta, list_index: Option<usize>) -> ConfigRowMeta {
    let add = header.capabilities.add_member;
    ConfigRowMeta {
        collection: header.collection.clone(),
        list_index,
        member_noun: header.member_noun.clone(),
        capabilities: ConfigRowCapabilities {
            set: add,
            add_member: add,
            remove_override: add,
        },
        disposition: ConfigDisposition::Collection,
        format_help: header.format_help.clone(),
        ..Default::default()
    }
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
    pub settings_inspector: super::ConfigInspector,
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
    /// Settings rows a preview recomputed for the candidate's setup source
    /// and primary (WI 0166). Kept across draft edits (it is keyed by config
    /// key, like the draft) and dropped when the baseline is replaced.
    pub settings_view: Option<ProjectSettingsView>,
}

impl ProjectEditor {
    pub fn new(baseline: ProjectEditorBaseline) -> Self {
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
            settings_inspector: Default::default(),
            repository: None,
            repository_action: 0,
            text: None,
            preview: None,
            issues: vec![],
            stale: false,
            notice: None,
            confirm_discard: false,
            scroll: 0,
            settings_view: None,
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
        if !self.settings_entries().is_empty() || self.settings_error().is_some() {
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
        let selected = self.selected_setting().map(|row| row.key);
        if let Some(baseline) = baseline {
            self.stale = baseline.revision != self.draft.opening_revision;
            self.baseline = Self::new(baseline).baseline;
            self.settings_view = None;
        }
        self.preview = None;
        self.issues = issues;
        self.screen = Screen::Review;
        self.scroll = 0;
        self.restore_setting_focus(selected.as_deref());
    }

    /// Show a preview. Returns `true` when it found that another save landed
    /// after this draft was opened: the caller then fetches the newer
    /// baseline (see [`Self::baseline_refreshed`]) and the draft is kept.
    pub fn previewed(&mut self, preview: ProjectEditorPreview) -> bool {
        let selected = self.selected_setting().map(|row| row.key);
        let conflict = preview.baseline_revision != self.draft.opening_revision
            || preview
                .issues
                .iter()
                .any(|i| i.code == ProjectErrorCode::ProjectRevisionConflict);
        self.issues = preview.issues.clone();
        if let Some(view) = preview.settings.clone() {
            self.settings_view = Some(view);
        }
        self.preview = Some(preview);
        self.restore_setting_focus(selected.as_deref());
        conflict
    }

    /// A newer baseline arrived for a stale preview: keep the whole draft,
    /// display the new baseline and offer an explicit review (`r`).
    pub fn baseline_refreshed(&mut self, baseline: ProjectEditorBaseline) {
        let selected = self.selected_setting().map(|row| row.key);
        self.stale = baseline.revision != self.draft.opening_revision;
        self.baseline = Self::new(baseline).baseline;
        self.settings_view = None;
        self.restore_setting_focus(selected.as_deref());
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

    // ── Settings rows (WI 0166) ─────────────────────────────────────────

    /// The command's settings rows for the latest context: a preview's
    /// refresh for the candidate when there is one, else the baseline's.
    pub fn settings_entries(&self) -> &[ProjectConfigEntry] {
        match &self.settings_view {
            Some(view) => &view.entries,
            None => &self.baseline.config,
        }
    }

    /// The context the settings rows were computed for.
    pub fn settings_context(&self) -> Option<&ProjectSettingsContext> {
        match &self.settings_view {
            Some(view) => Some(&view.context),
            None => self.baseline.settings_context.as_ref(),
        }
    }

    /// Why configuration could not be resolved, when it could not. The
    /// catalogue is then empty because of the error, not because there is
    /// nothing to configure.
    pub fn settings_error(&self) -> Option<&ProjectSettingsError> {
        match &self.settings_view {
            Some(view) => view.error.as_ref(),
            None => self.baseline.settings_error.as_ref(),
        }
    }

    /// The draft changed the setup source or primary since the rows were
    /// computed: context-dependent help and capabilities await a preview.
    pub fn settings_pending(&self) -> bool {
        self.settings_context()
            .is_some_and(|context| !context.matches(&self.draft.metadata))
    }

    fn row_of(&self, entry: &ProjectConfigEntry) -> SettingsRow {
        let staged = self.staged_config(&entry.key);
        let map_removed = entry.shape == ConfigRowKind::MapEntry
            && entry
                .meta
                .collection
                .as_ref()
                .is_some_and(|parent| matches!(self.staged_config(parent), Some(None)));
        let mut meta = entry.meta.clone();
        if entry.shape.is_header() && meta.collection.is_none() {
            meta.collection = Some(entry.key.clone());
        }
        SettingsRow {
            key: entry.key.clone(),
            shape: entry.shape.clone(),
            saved: entry.project_value.clone(),
            draft: match staged {
                Some(value) => value.cloned(),
                None if map_removed => None,
                None => entry.project_value.clone(),
            },
            changed: staged.is_some() || (map_removed && entry.project_value.is_some()),
            added: false,
            effective: entry.effective_value.clone(),
            provenance: entry.provenance.clone(),
            settable: entry.settable,
            meta,
        }
    }

    /// The visible settings rows: the command's rows with the draft applied.
    /// A staged member with no row yet follows its map's last member; a
    /// staged list is shown entry by entry from the staged array.
    pub fn settings_rows(&self) -> Vec<SettingsRow> {
        let entries = self.settings_entries();
        let mut rows = Vec::with_capacity(entries.len());
        let mut i = 0;
        while i < entries.len() {
            let mut header = self.row_of(&entries[i]);
            i += 1;
            match header.shape.clone() {
                ConfigRowKind::MapHeader { child_prefix } => {
                    let header_index = rows.len();
                    rows.push(header.clone());
                    let mut members = vec![];
                    while let Some(member) = entries.get(i).filter(|e| {
                        e.shape == ConfigRowKind::MapEntry && e.key.starts_with(&child_prefix)
                    }) {
                        members.push(member.key.as_str());
                        rows.push(self.row_of(member));
                        i += 1;
                    }
                    // Non-settable headers may omit the whole map. The
                    // command's removal capability confirms stored presence;
                    // its native project members supply the saved contents.
                    // Never reconstruct a sensitive value or use display text.
                    if header.saved.is_none()
                        && header.meta.capabilities.remove_override
                        && fields::resolve_header(&header.key).is_some_and(|h| !h.key.sensitive)
                    {
                        let saved: serde_json::Map<String, Value> = rows[header_index + 1..]
                            .iter()
                            .filter_map(|member| {
                                Some((
                                    member.key.strip_prefix(&child_prefix)?.to_owned(),
                                    member.saved.clone()?,
                                ))
                            })
                            .collect();
                        header.saved = Some(Value::Object(saved));
                        if self.staged_config(&header.key).is_none() {
                            header.draft = header.saved.clone();
                        }
                        rows[header_index] = header.clone();
                    }
                    for change in &self.draft.config {
                        let CandidateConfigChange::Set { key, value } = change else {
                            continue;
                        };
                        let name = key.strip_prefix(child_prefix.as_str()).unwrap_or_default();
                        if name.is_empty() || name.contains('.') || members.contains(&key.as_str())
                        {
                            continue;
                        }
                        rows.push(SettingsRow {
                            key: key.clone(),
                            shape: ConfigRowKind::MapEntry,
                            saved: None,
                            draft: Some(value.clone()),
                            changed: true,
                            added: true,
                            effective: None,
                            provenance: "project draft".into(),
                            settable: header.meta.capabilities.add_member,
                            meta: member_meta(&header.meta, None),
                        });
                    }
                    if self.draft.config.iter().any(|change| {
                        change.key() == header.key || change.key().starts_with(&child_prefix)
                    }) {
                        let local: serde_json::Map<String, Value> = rows[header_index + 1..]
                            .iter()
                            .filter_map(|member| {
                                Some((
                                    member.key.strip_prefix(&child_prefix)?.to_owned(),
                                    member.draft.clone()?,
                                ))
                            })
                            .collect();
                        let removed = matches!(self.staged_config(&header.key), Some(None));
                        let draft = if local.is_empty() && (removed || header.saved.is_none()) {
                            None
                        } else {
                            Some(Value::Object(local))
                        };
                        rows[header_index].changed = draft != header.saved;
                        rows[header_index].draft = draft;
                    }
                }
                ConfigRowKind::ListHeader { child_prefix } => {
                    let mut stored = vec![];
                    while let Some(entry) = entries.get(i).filter(|e| {
                        e.shape == ConfigRowKind::ListEntry && e.key.starts_with(&child_prefix)
                    }) {
                        stored.push(entry);
                        i += 1;
                    }
                    rows.push(header.clone());
                    let saved = list_items(header.saved.as_ref()).unwrap_or_default();
                    let Ok(items) = list_items(header.draft.as_ref()) else {
                        // Not a list of strings: show the command's rows as
                        // they are; edits are refused with the file hint.
                        rows.extend(stored.into_iter().map(|e| self.row_of(e)));
                        continue;
                    };
                    for (n, item) in items.into_iter().enumerate() {
                        let base = stored
                            .iter()
                            .find(|e| e.meta.list_index == Some(n))
                            .or(stored.get(n));
                        let saved = saved.get(n).cloned().map(Value::String);
                        let draft = Some(Value::String(item));
                        let mut meta = base
                            .map_or_else(|| member_meta(&header.meta, Some(n)), |e| e.meta.clone());
                        meta.list_index = Some(n);
                        if meta.collection.is_none() {
                            meta.collection = header.collection().map(str::to_owned);
                        }
                        rows.push(SettingsRow {
                            key: format!("{child_prefix}{n}"),
                            shape: ConfigRowKind::ListEntry,
                            changed: header.changed && saved != draft,
                            added: header.changed && saved.is_none(),
                            saved,
                            draft,
                            effective: None,
                            provenance: "project".into(),
                            settable: base.map_or(header.meta.capabilities.add_member, |e| {
                                e.settable || e.meta.capabilities.set
                            }),
                            meta,
                        });
                    }
                }
                _ => rows.push(header),
            }
        }
        rows
    }

    /// The selected row, with the cursor clamped to the visible rows.
    pub fn selected_setting(&self) -> Option<SettingsRow> {
        let rows = self.settings_rows();
        let at = self.settings_cursor.min(rows.len().saturating_sub(1));
        rows.into_iter().nth(at)
    }

    /// Whether the row's value may be set or edited here.
    pub fn can_set(&self, row: &SettingsRow) -> bool {
        self.may_edit_config() && (row.settable || row.meta.capabilities.set)
    }

    /// Whether a member or entry may be added from this row.
    pub fn can_add(&self, row: &SettingsRow) -> bool {
        self.may_edit_config() && row.meta.capabilities.add_member
    }

    /// Whether `u` does something on this row: cancel a staged change,
    /// remove a list entry, or remove the project's own override. An
    /// inherited-only value can never be erased from here.
    pub fn can_remove(&self, row: &SettingsRow) -> bool {
        if !self.may_edit_config() {
            return false;
        }
        match row.shape {
            ConfigRowKind::ListEntry => row.meta.capabilities.remove_override || self.can_set(row),
            ConfigRowKind::ListHeader { .. } => {
                row.meta.capabilities.remove_override || (row.changed && row.saved.is_none())
            }
            ConfigRowKind::MapHeader { .. } => {
                row.meta.capabilities.remove_override
                    || (row.saved.is_none() && row.changed && row.meta.capabilities.add_member)
            }
            ConfigRowKind::ObjectHeader => false,
            ConfigRowKind::Scalar | ConfigRowKind::MapEntry => {
                if row.shape == ConfigRowKind::MapEntry
                    && row
                        .collection()
                        .is_some_and(|parent| matches!(self.staged_config(parent), Some(None)))
                {
                    return matches!(self.staged_config(&row.key), Some(Some(_)));
                }
                row.changed
                    || (row.saved.is_some()
                        && (row.meta.capabilities.remove_override || row.settable))
            }
        }
    }

    fn focus_setting(&mut self, key: &str) {
        if let Some(at) = self.settings_rows().iter().position(|r| r.key == key) {
            self.settings_cursor = at;
        }
    }

    fn restore_setting_focus(&mut self, key: Option<&str>) {
        let rows = self.settings_rows();
        self.settings_cursor = key
            .and_then(|key| rows.iter().position(|row| row.key == key))
            .unwrap_or(self.settings_cursor.min(rows.len().saturating_sub(1)));
        self.settings_inspector.offset.set(0);
    }

    /// Why the row offers nothing for the key just pressed, in Layer 2's
    /// words where it gave them.
    fn explain(&mut self, row: &SettingsRow) {
        let file = row
            .meta
            .file_target
            .as_ref()
            .map(|t| format!("Edit `{}` in {}.", t.json_key, t.path));
        self.notice = Some(match (&row.meta.reason, file) {
            (Some(reason), Some(file)) => format!("{reason} {file}"),
            (Some(reason), None) => reason.clone(),
            (None, Some(file)) => file,
            (None, None) if !self.may_edit_config() => {
                "Project settings are read-only here.".to_string()
            }
            (None, None) if row.saved.is_none() && !row.changed => format!(
                "{} is inherited from {}; there is no project value to change or remove.",
                row.key, row.provenance
            ),
            (None, None) => format!("{} cannot be changed from this editor.", row.key),
        });
    }

    /// The header row of collection `collection`.
    fn header_row(rows: &[SettingsRow], collection: &str) -> Option<SettingsRow> {
        rows.iter()
            .find(|r| r.shape.is_header() && r.collection() == Some(collection))
            .cloned()
    }

    /// Stage the complete project array. Removing the last entry keeps an
    /// explicit empty list; only the header's inherit action unsets it.
    fn stage_list(&mut self, list: &str, items: Vec<String>, saved: Option<&Value>) {
        let change = CandidateConfigChange::set_list(list, &ConfigListEdit::whole(items));
        stage_config_change(&mut self.draft.config, change, saved);
        self.touched();
    }

    /// Coalesce a leaf/header edit against the current draft. A removed map
    /// starts with no local members, so recreating an original member is a
    /// real Set until the entire original map has been restored.
    fn stage_setting_change(&mut self, change: CandidateConfigChange) {
        let rows = self.settings_rows();
        let parent = rows.iter().find(|row| match &row.shape {
            ConfigRowKind::MapHeader { child_prefix } => change.key().starts_with(child_prefix),
            _ => false,
        });
        let parent_removed =
            parent.is_some_and(|row| matches!(self.staged_config(&row.key), Some(None)));
        let saved = if parent_removed {
            None
        } else {
            rows.iter()
                .find(|row| row.key == change.key())
                .and_then(|row| row.saved.as_ref())
        };
        stage_config_change(&mut self.draft.config, change, saved);
        if let Some(parent) = parent.filter(|_| parent_removed) {
            if self
                .settings_rows()
                .iter()
                .any(|row| row.key == parent.key && row.draft == row.saved)
            {
                let prefix = format!("{}.", parent.key);
                self.draft.config.retain(|change| {
                    change.key() != parent.key && !change.key().starts_with(&prefix)
                });
            }
        }
        self.touched();
    }

    /// Ctrl+N: add a member to a map, or append an entry to a list.
    fn start_add(&mut self, row: &SettingsRow) {
        let rows = self.settings_rows();
        let header = row
            .collection()
            .and_then(|c| Self::header_row(&rows, c))
            .unwrap_or_else(|| row.clone());
        if !self.can_add(&header) {
            return self.explain(&header);
        }
        let Some(collection) = header.collection().map(str::to_owned) else {
            return self.explain(&header);
        };
        self.notice = None;
        self.text = match header.shape {
            ConfigRowKind::MapHeader { .. } => Some((
                TextTarget::NewMember { header: collection },
                TextEdit::new(false),
            )),
            ConfigRowKind::ListHeader { .. } => Some((
                TextTarget::ListEntry {
                    list: collection,
                    index: None,
                },
                TextEdit::new(false),
            )),
            _ => return self.explain(&header),
        };
    }

    /// Enter/e: edit the selected row, or add where the row is a header.
    fn start_edit(&mut self, row: &SettingsRow) {
        match row.shape {
            ConfigRowKind::MapHeader { .. } | ConfigRowKind::ListHeader { .. } => {
                self.start_add(row)
            }
            ConfigRowKind::ObjectHeader => self.explain(row),
            ConfigRowKind::ListEntry => {
                let (Some(list), Some(index)) = (row.collection(), row.meta.list_index) else {
                    return self.explain(row);
                };
                if !self.can_set(row) {
                    return self.explain(row);
                }
                let mut edit = TextEdit::new(false);
                edit.set_text(&config_edit::escape_entry(
                    row.draft
                        .as_ref()
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ));
                edit.move_end();
                self.notice = None;
                self.text = Some((
                    TextTarget::ListEntry {
                        list: list.to_owned(),
                        index: Some(index),
                    },
                    edit,
                ));
            }
            ConfigRowKind::Scalar | ConfigRowKind::MapEntry => {
                if !self.can_set(row) {
                    return self.explain(row);
                }
                // An inherited-only member starts its explicit project
                // override from the value it inherits.
                let seed = match (
                    &row.draft,
                    row.shape == ConfigRowKind::MapEntry && !row.changed,
                ) {
                    (None, true) => row.effective.as_ref(),
                    _ => row.draft.as_ref(),
                };
                let mut edit = TextEdit::new(false);
                edit.set_text(&config_edit::seed_text(&row.key, seed));
                edit.move_end();
                self.notice = None;
                self.text = Some((TextTarget::Config(row.key.clone()), edit));
            }
        }
    }

    /// u/Delete: cancel a staged change, remove a list entry, or remove the
    /// project's override of the row.
    fn remove_setting(&mut self, row: &SettingsRow) {
        if !self.can_remove(row) {
            return self.explain(row);
        }
        match row.shape {
            ConfigRowKind::ListEntry => {
                let rows = self.settings_rows();
                let (Some(list), Some(index)) = (row.collection(), row.meta.list_index) else {
                    return self.explain(row);
                };
                let Some(header) = Self::header_row(&rows, list) else {
                    return self.explain(row);
                };
                match ConfigListEdit::remove(header.draft.as_ref(), index) {
                    Ok(edit) => self.stage_list(list, edit.items, header.saved.as_ref()),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            _ => {
                let key = row
                    .collection()
                    .filter(|_| row.shape.is_header())
                    .unwrap_or(&row.key);
                if let ConfigRowKind::MapHeader { child_prefix } = &row.shape {
                    // Removing the map override also cancels its pending
                    // member edits; other settings remain in the draft.
                    self.draft
                        .config
                        .retain(|change| !change.key().starts_with(child_prefix));
                }
                self.stage_setting_change(CandidateConfigChange::Unset {
                    key: key.to_owned(),
                });
            }
        }
        let last = self.settings_rows().len().saturating_sub(1);
        self.settings_cursor = self.settings_cursor.min(last);
    }

    /// Commit a settings input. `Ok(next)` closes the input or moves to the
    /// next step; `Err` keeps the input with a corrective message.
    fn commit_setting(
        &mut self,
        target: &TextTarget,
        text: &str,
    ) -> Result<Option<(TextTarget, TextEdit)>, String> {
        let rows = self.settings_rows();
        match target {
            TextTarget::Config(key) => {
                let change = match config_edit::parse_value(key, text) {
                    Ok(ParsedEdit::Set(value)) => CandidateConfigChange::Set {
                        key: key.clone(),
                        value,
                    },
                    Ok(ParsedEdit::Unset) => CandidateConfigChange::Unset { key: key.clone() },
                    Err(error) => {
                        return Err(format!(
                            "{error}. Correct the value using the format help, then press Enter; Esc cancels this edit."
                        ))
                    }
                };
                self.stage_setting_change(change);
                Ok(None)
            }
            TextTarget::NewMember { header } => {
                let noun = Self::header_row(&rows, header)
                    .map(|h| config_edit::noun(&h.meta).to_owned())
                    .unwrap_or_else(|| "value".into());
                let name = text.trim();
                if name.is_empty() {
                    return Err(format!(
                        "Type a name for the new entry under {header}, or press Esc to cancel."
                    ));
                }
                let prefix = format!("{header}.");
                let existing: Vec<&str> = rows
                    .iter()
                    .filter(|r| r.shape == ConfigRowKind::MapEntry)
                    .filter_map(|r| r.key.strip_prefix(prefix.as_str()))
                    .collect();
                match fields::check_map_member(header, name, &existing) {
                    Err(error) => Err(format!(
                        "{error}. Choose another name ({}), or press Esc to cancel.",
                        config_edit::member_name_format()
                    )),
                    Ok(MapMemberName::Existing { key }) => {
                        let row = rows.iter().find(|r| r.key == key).cloned();
                        self.focus_setting(&key);
                        let Some(row) = row.filter(|r| self.can_set(r)) else {
                            return Err(format!(
                                "`{name}` already exists and cannot be changed here; press Esc to cancel."
                            ));
                        };
                        self.start_edit(&row);
                        self.notice = Some(format!(
                            "`{name}` already exists{} — editing its {noun} instead of replacing it.",
                            if row.saved.is_some() || row.added {
                                String::new()
                            } else {
                                format!(" (inherited from {})", row.provenance)
                            }
                        ));
                        Ok(self.text.take())
                    }
                    Ok(MapMemberName::New { key }) => Ok(Some((
                        TextTarget::MemberValue {
                            header: header.clone(),
                            key,
                        },
                        TextEdit::new(false),
                    ))),
                }
            }
            TextTarget::MemberValue { key, .. } => {
                if text.trim().is_empty() {
                    return Err(format!("Type the value for {key}, or press Esc to cancel."));
                }
                let value = match config_edit::parse_value(key, text) {
                    Ok(ParsedEdit::Set(value)) => value,
                    Ok(ParsedEdit::Unset) => {
                        return Err(
                            "`null` would leave nothing to add; to store the text null, type [\"null\"]."
                                .into(),
                        )
                    }
                    Err(error) => {
                        return Err(format!(
                            "{error}. Correct the value, then press Enter; Esc cancels this addition."
                        ))
                    }
                };
                self.stage_setting_change(CandidateConfigChange::Set {
                    key: key.clone(),
                    value,
                });
                self.focus_setting(key);
                Ok(None)
            }
            TextTarget::ListEntry { list, index } => {
                let Some(header) = Self::header_row(&rows, list) else {
                    return Err(format!("{list} is no longer listed; press Esc to cancel."));
                };
                let entry = config_edit::unescape_entry(text);
                let edit = match index {
                    None => ConfigListEdit::append(header.draft.as_ref(), &entry),
                    Some(n) => ConfigListEdit::replace(header.draft.as_ref(), *n, &entry),
                }
                .map_err(|error| format!("{error}; press Esc to cancel."))?;
                config_edit::check_list(list, &edit.items).map_err(|error| {
                    format!("{error}. Correct the entry, then press Enter; Esc cancels this edit.")
                })?;
                let at = edit.pending.as_ref().map_or(0, |p| p.index);
                self.stage_list(list, edit.items, header.saved.as_ref());
                self.focus_setting(&format!("{list}.{at}"));
                Ok(None)
            }
            TextTarget::Name | TextTarget::AddRepository => Ok(None),
        }
    }

    /// The key line of the settings table for the current state, naming
    /// only what the selected row allows.
    pub fn settings_keys(&self) -> String {
        match self.text.as_ref().map(|(target, _)| target) {
            Some(TextTarget::NewMember { .. }) => {
                return "Enter: next (value)   Esc: cancel adding".into()
            }
            Some(TextTarget::MemberValue { .. }) => {
                return "Enter: add to draft   Esc: cancel adding".into()
            }
            Some(_) => return "Enter: keep in draft   Esc: cancel edit".into(),
            None => {}
        }
        let mut keys = vec!["↑↓: select".to_string(), "Alt+PgUp/PgDn: inspect".into()];
        if let Some(row) = self.selected_setting() {
            let noun = config_edit::noun(&row.meta);
            match row.shape {
                ConfigRowKind::MapHeader { .. } | ConfigRowKind::ListHeader { .. } => {}
                _ if self.can_set(&row) => keys.push("Enter/e: edit".into()),
                _ => {}
            }
            if self.can_add(&row) {
                keys.push(match row.shape {
                    ConfigRowKind::ListHeader { .. } | ConfigRowKind::ListEntry => {
                        format!("Ctrl+N: add {noun}")
                    }
                    _ => format!("Ctrl+N: add entry ({noun})"),
                });
            }
            if self.can_remove(&row) {
                keys.push(match row.shape {
                    ConfigRowKind::ListEntry => "u: remove entry".to_string(),
                    _ if row.changed && row.saved.is_none() => "u: cancel change".to_string(),
                    ConfigRowKind::MapHeader { .. } | ConfigRowKind::ListHeader { .. } => {
                        "u: remove override (inherit)".to_string()
                    }
                    _ => "u: inherit".to_string(),
                });
            }
        }
        if !self.read_only() {
            keys.push("v: check".into());
        }
        keys.push("Esc: back".into());
        keys.join("   ")
    }

    /// Adapt the draft to the config-show table. Effective values describe
    /// the saved configuration until the whole candidate is committed.
    pub fn config_table(&self) -> super::ConfigShowState {
        use crate::data::config::show::ConfigShowRow;
        let pending = self.settings_pending();
        let rows = self
            .settings_rows()
            .into_iter()
            .map(|row| {
                let hint = fields::resolve(&row.key).ok().map(|r| {
                    let format = crate::command::commands::config::value_hint(r.key)
                        .unwrap_or_else(|| r.key.kind.describe());
                    match &row.meta.format_help {
                        Some(help) => format!("{help} · {}", r.key.doc),
                        None => format!("{format} · {}", r.key.doc),
                    }
                });
                let mark = if row.changed { " *" } else { "" };
                let draft = match (&row.shape, row.changed, &row.draft) {
                    (_, true, None) => "(inherit) *".to_string(),
                    (ConfigRowKind::ListHeader { .. }, _, None) => "not set (inherits)".into(),
                    (ConfigRowKind::ListHeader { .. }, _, Some(value)) => {
                        match value.as_array().map(Vec::len) {
                            Some(0) => format!("empty list{mark}"),
                            Some(1) => format!("1 entry{mark}"),
                            Some(n) => format!("{n} entries{mark}"),
                            None => format!("{}{mark}", display_value(value)),
                        }
                    }
                    (ConfigRowKind::MapHeader { .. }, _, Some(Value::Object(members))) => {
                        format!("{} local members{mark}", members.len())
                    }
                    (ConfigRowKind::MapHeader { .. }, _, None) => "not set (inherits)".into(),
                    (_, _, Some(value)) => format!("{}{mark}", display_value(value)),
                    (_, _, None) => String::new(),
                };
                let source = if row.added {
                    "new".to_string()
                } else if pending && row.meta.context_dependent {
                    format!("{} · pending", row.provenance)
                } else {
                    row.provenance.clone()
                };
                let actionable = self.can_set(&row) || self.can_add(&row) || self.can_remove(&row);
                ConfigShowRow {
                    field: row.key.clone(),
                    global: source,
                    repo: draft,
                    project: String::new(),
                    effective: row
                        .effective
                        .as_ref()
                        .map(display_value)
                        .unwrap_or_default(),
                    read_only: !actionable,
                    global_writable: false,
                    repo_writable: self.can_set(&row),
                    project_writable: self.can_set(&row),
                    value_hint: hint,
                    shape: row.shape,
                    typed: Default::default(),
                    meta: row.meta,
                }
            })
            .collect::<Vec<_>>();
        let mut editor = TextEdit::new(false);
        let mut new_entry = None;
        let mut editing = false;
        if let Some((target, edit)) = &self.text {
            editor.set_text(&edit.text);
            editor.cursor = edit.cursor;
            editing = true;
            new_entry = match target {
                TextTarget::NewMember { .. } => Some(super::NewMapEntryPhase::Key),
                TextTarget::MemberValue { header, key } => Some(super::NewMapEntryPhase::Value {
                    key: key
                        .strip_prefix(&format!("{header}."))
                        .unwrap_or(key)
                        .to_owned(),
                }),
                TextTarget::ListEntry { index: None, .. } => {
                    Some(super::NewMapEntryPhase::ListEntry)
                }
                _ => None,
            };
        }
        let selected = self.settings_cursor.min(rows.len().saturating_sub(1));
        super::ConfigShowState {
            rows,
            selected,
            editing,
            edit_column: 1,
            editor,
            new_entry,
            // After a refused save against a newer revision the saved values
            // shown are the refreshed baseline's, not the draft's opening one.
            error: self.notice.clone().or_else(|| {
                self.stale.then(|| {
                    "This project changed since you opened it: saved values are the latest version's. \
                     Your draft is kept; review it (r in Review and save) before saving."
                        .to_string()
                })
            }),
            context_pending: pending,
            key_hints: Some(self.settings_keys()),
            inspector: Default::default(),
        }
    }

    // ── Keys ────────────────────────────────────────────────────────────

    pub fn key(&mut self, key: KeyEvent) -> EditorAction {
        if self.screen == Screen::Settings
            && self.text.is_none()
            && !self.confirm_discard
            && key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            self.settings_inspector.page(key.code == KeyCode::PageDown);
            return EditorAction::None;
        }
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
                self.settings_inspector.offset.set(0);
                self.settings_cursor = self.settings_cursor.saturating_sub(10);
                return EditorAction::None;
            }
            KeyCode::PageDown if self.screen == Screen::Settings => {
                self.settings_inspector.offset.set(0);
                self.settings_cursor =
                    (self.settings_cursor + 10).min(self.settings_rows().len().saturating_sub(1));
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
                // Opening settings after the draft changed the setup source or
                // primary asks Layer 2 to recompute their applicability.
                if section == Section::Review
                    || (section == Section::Settings
                        && self.settings_pending()
                        && !self.read_only())
                {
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
        self.settings_inspector.offset.set(0);
        let count = self.settings_rows().len();
        let last = count.saturating_sub(1);
        self.settings_cursor = self.settings_cursor.min(last);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Up => self.settings_cursor = self.settings_cursor.saturating_sub(1),
            KeyCode::Down => self.settings_cursor = (self.settings_cursor + 1).min(last),
            KeyCode::Home => self.settings_cursor = 0,
            KeyCode::End => self.settings_cursor = last,
            // Recompute context-dependent help for the draft's setup source
            // and primary (the preview writes nothing).
            KeyCode::Char('v') if !ctrl && !self.read_only() => return EditorAction::Preview,
            _ if !self.may_edit_config() => {
                if let Some(row) = self.selected_setting() {
                    if matches!(
                        key.code,
                        KeyCode::Enter | KeyCode::Char('e') | KeyCode::Char('u')
                    ) {
                        self.explain(&row);
                    }
                }
            }
            KeyCode::Char('n') if ctrl => {
                if let Some(row) = self.selected_setting() {
                    self.start_add(&row);
                }
            }
            KeyCode::Enter | KeyCode::Char('e') if !ctrl => {
                if let Some(row) = self.selected_setting() {
                    self.start_edit(&row);
                }
            }
            KeyCode::Char('u') | KeyCode::Delete if !ctrl => {
                if let Some(row) = self.selected_setting() {
                    self.remove_setting(&row);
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
            // Cancels only this input; the rest of the draft is kept.
            KeyCode::Esc => {
                self.text = None;
                self.notice = None;
            }
            KeyCode::Enter => {
                let value = edit.text.clone();
                let target = target.clone();
                match target {
                    TextTarget::Name | TextTarget::AddRepository => {
                        self.text = None;
                        self.commit_text(target, value);
                    }
                    _ => match self.commit_setting(&target, &value) {
                        Ok(next) => self.text = next,
                        // Invalid input keeps its text and says how to fix it.
                        Err(message) => self.notice = Some(message),
                    },
                }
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
            // Settings inputs are committed by `commit_setting`.
            _ => return,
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
