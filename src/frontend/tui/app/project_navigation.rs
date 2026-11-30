//! Presentation of command-owned project operations over the flat tab list.
use super::*;
use crate::command::instance::{OpenProjectTabRequest, OpenedTab};
use crate::data::frontend_protocol::*;
use crate::data::instance_snapshot::ProjectsProjection;
use crate::data::project::RepoBindingId;
use crate::frontend::tui::dialogs::project_wizard::{Page, ProjectWizard, WizardAction};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub struct ProjectNavigation {
    pub projection: ProjectsProjection,
    pub highlight: Option<usize>,
    pub wizard: Option<ProjectWizard>,
    pub tab_picker: Option<ProjectTabPicker>,
    pub error: Option<String>,
    pending: Option<std::sync::mpsc::Receiver<Reply>>,
}
pub struct ProjectTabPicker {
    pub primary: usize,
    pub subdir: TextEdit,
    pub error: Option<String>,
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
            wizard: None,
            tab_picker: None,
            error: None,
            pending: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn modal(&self) -> bool {
        self.wizard.is_some() || self.tab_picker.is_some()
    }
}

impl App {
    pub fn visible_tab_indices(&self) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(i, tab)| {
                let id = self.backend.tab_id(&tab.session_id);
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
        project_strip_width(
            width,
            self.projects.projection.sidebar_visible,
            self.projects.highlight.is_some(),
            longest,
        )
    }
    pub fn project_modal(&self) -> bool {
        self.projects.modal()
    }

    pub fn project_shortcut(&mut self) {
        self.projects.error = None;
        self.refresh_project_projection();
        if self.projects.projection.sidebar_visible {
            self.projects.highlight = Some(
                self.projects
                    .projection
                    .entries
                    .iter()
                    .position(|e| e.id == self.projects.projection.selected)
                    .unwrap_or(0),
            );
        } else {
            self.open_project_wizard();
        }
        self.needs_redraw = true;
    }
    fn open_project_wizard(&mut self) {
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
        if self.projects.busy() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.projects.pending = Some(rx);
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
    pub fn offer_project_tab(&mut self) {
        self.projects.tab_picker = Some(ProjectTabPicker {
            primary: self
                .projects
                .projection
                .entry(self.projects.projection.selected)
                .and_then(|e| e.repos.iter().position(|r| r.is_primary))
                .unwrap_or(0),
            subdir: TextEdit::new(false),
            error: None,
        });
    }

    /// Runs before PTY forwarding. Existing command/local modals retain their keys.
    pub fn intercept_project_key(&mut self, key: KeyEvent) -> bool {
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
        if let Some(picker) = self.projects.tab_picker.as_mut() {
            let count = self
                .projects
                .projection
                .entry(self.projects.projection.selected)
                .map_or(0, |e| e.repos.len());
            match key.code {
                KeyCode::Esc => self.projects.tab_picker = None,
                KeyCode::Up => picker.primary = picker.primary.saturating_sub(1),
                KeyCode::Down => picker.primary = (picker.primary + 1).min(count.saturating_sub(1)),
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                {
                    picker.subdir.insert_char(c)
                }
                KeyCode::Backspace => picker.subdir.backspace(),
                KeyCode::Delete => picker.subdir.delete(),
                KeyCode::Left => picker.subdir.move_left(),
                KeyCode::Right => picker.subdir.move_right(),
                KeyCode::Home => picker.subdir.move_home(),
                KeyCode::End => picker.subdir.move_end(),
                KeyCode::Enter => {
                    let primary = self
                        .projects
                        .projection
                        .entry(self.projects.projection.selected)
                        .and_then(|e| e.repos.get(picker.primary))
                        .map(|r| r.id);
                    let subdir =
                        (!picker.subdir.text.is_empty()).then(|| picker.subdir.text.clone());
                    self.open_project_tab_view(primary, subdir);
                }
                _ => {}
            }
            return true;
        }
        if let Some(highlight) = self.projects.highlight {
            if self.projects.busy() {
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
            let count = self.projects.projection.entries.len();
            match super::super::keymap::map_project_selection_key(key) {
                super::super::keymap::ProjectSelectionKey::Previous => {
                    self.projects.highlight = Some(highlight.saturating_sub(1))
                }
                super::super::keymap::ProjectSelectionKey::Next => {
                    self.projects.highlight = Some((highlight + 1).min(count))
                }
                super::super::keymap::ProjectSelectionKey::Cancel => self.projects.highlight = None,
                super::super::keymap::ProjectSelectionKey::Confirm => {
                    if highlight == count && key.code == KeyCode::Enter {
                        self.open_project_wizard();
                    } else if let Some(entry) = self.projects.projection.entries.get(highlight) {
                        self.project_operation(ProjectRequest::Select {
                            project_id: entry.id,
                        });
                    }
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
        let mut projection = self.backend.projects();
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
            self.projects.highlight = Some(if highlighted_plus {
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
        if selection_changed || !visible.contains(&self.active_tab) {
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
                    "project_unavailable",
                    "The project operation stopped before returning a result",
                ))
            }
            _ => return,
        };
        self.projects.pending = None;
        self.needs_redraw = true;
        match reply {
            Reply::Operation(ProjectResult::Error {
                code,
                message,
                issues,
            }) => {
                let error = format!(
                    "{message} ({code}){}",
                    issues
                        .iter()
                        .map(|i| format!("\n{:?}: {}", i.field, i.message))
                        .collect::<String>()
                );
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
                    self.open_empty_selected_project_tab();
                }
                ProjectResponse::Done => self.refresh_project_projection(),
                _ => {}
            },
            Reply::Tab { result: Err(error) } => {
                if self.projects.wizard.is_none() && self.projects.tab_picker.is_none() {
                    self.status_bar.text = error.to_string();
                    self.projects.error = Some(error.to_string());
                }
                if let Some(wizard) = self.projects.wizard.as_mut() {
                    wizard.error = Some(error.to_string());
                }
                if let Some(picker) = self.projects.tab_picker.as_mut() {
                    picker.error = Some(error.to_string());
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
                self.projects.tab_picker = None;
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
