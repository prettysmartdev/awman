//! Project creation presentation. Validation and persistence belong to the instance.
use super::super::text_edit::TextEdit;
use crate::data::frontend_protocol::*;
use crate::data::project::{BindingMountScope, ProjectId, SetupSource};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Name,
    Path,
    Slug,
    Scope,
    Bindings,
    Setup,
    Preview,
    Created,
}

pub struct ProjectWizard {
    pub draft: ProjectDraftWire,
    pub page: Page,
    pub editor: TextEdit,
    pub binding: usize,
    pub validation: Option<ProjectValidationWire>,
    pub error: Option<String>,
    pub created: Option<ProjectId>,
    pub offer_audit: bool,
    pub scroll: u16,
}

pub enum WizardAction {
    None,
    Cancel,
    Validate,
    Create,
    OpenTab { audit: bool },
}

impl ProjectWizard {
    pub fn new(initial_path: String) -> Self {
        Self {
            draft: ProjectDraftWire {
                name: String::new(),
                repos: vec![RepoDraftWire {
                    slug: None,
                    source: RepoDraftSourceWire::Local {
                        path: initial_path.into(),
                    },
                    mount_scope: Some(BindingMountScope::Directory),
                }],
                primary: 0,
                setup_source: SetupSource::PrimaryRepo,
            },
            page: Page::Name,
            editor: TextEdit::new(false),
            binding: 0,
            validation: None,
            error: None,
            created: None,
            offer_audit: false,
            scroll: 0,
        }
    }

    fn save_editor(&mut self) {
        match self.page {
            Page::Name => self.draft.name = self.editor.text.clone(),
            Page::Path => {
                self.draft.repos[self.binding].source = RepoDraftSourceWire::Local {
                    path: self.editor.text.clone().into(),
                }
            }
            Page::Slug => {
                self.draft.repos[self.binding].slug =
                    (!self.editor.text.is_empty()).then(|| self.editor.text.clone())
            }
            _ => {}
        }
    }

    pub fn go(&mut self, page: Page) {
        self.save_editor();
        self.page = page;
        self.scroll = 0;
        let value = match page {
            Page::Name => self.draft.name.clone(),
            Page::Path => match &self.draft.repos[self.binding].source {
                RepoDraftSourceWire::Local { path } => path.display().to_string(),
                RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
            },
            Page::Slug => self.draft.repos[self.binding]
                .slug
                .clone()
                .unwrap_or_default(),
            _ => String::new(),
        };
        self.editor.set_text(&value);
    }

    pub fn key(&mut self, key: KeyEvent) -> WizardAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            return WizardAction::Cancel;
        }
        if key.code == KeyCode::BackTab {
            let previous = match self.page {
                Page::Name => Page::Name,
                Page::Path => Page::Name,
                Page::Slug => Page::Path,
                Page::Scope => Page::Slug,
                Page::Bindings => Page::Scope,
                Page::Setup => Page::Bindings,
                Page::Preview => Page::Setup,
                Page::Created => return WizardAction::None,
            };
            self.go(previous);
            return WizardAction::None;
        }
        if matches!(self.page, Page::Name | Page::Path | Page::Slug) {
            match key.code {
                KeyCode::Enter => self.go(match self.page {
                    Page::Name => Page::Path,
                    Page::Path => Page::Slug,
                    _ => Page::Scope,
                }),
                KeyCode::Char(c) if !ctrl && !c.is_control() => self.editor.insert_char(c),
                KeyCode::Backspace if ctrl => self.editor.backspace_word(),
                KeyCode::Backspace => self.editor.backspace(),
                KeyCode::Delete => self.editor.delete(),
                KeyCode::Left => self.editor.move_left(),
                KeyCode::Right => self.editor.move_right(),
                KeyCode::Home => self.editor.move_home(),
                KeyCode::End => self.editor.move_end(),
                _ => {}
            }
            return WizardAction::None;
        }
        match (self.page, key.code) {
            (Page::Scope, KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')) => {
                let scope = &mut self.draft.repos[self.binding].mount_scope;
                *scope = Some(if *scope == Some(BindingMountScope::Directory) {
                    BindingMountScope::GitRoot
                } else {
                    BindingMountScope::Directory
                });
            }
            (Page::Scope, KeyCode::Enter) => self.go(Page::Bindings),
            (Page::Bindings, KeyCode::Char('a')) => {
                self.draft.repos.push(RepoDraftWire {
                    slug: None,
                    source: RepoDraftSourceWire::Local {
                        path: String::new().into(),
                    },
                    mount_scope: Some(BindingMountScope::Directory),
                });
                self.binding = self.draft.repos.len() - 1;
                self.go(Page::Path);
            }
            (Page::Bindings, KeyCode::Char('e')) => self.go(Page::Path),
            (Page::Bindings, KeyCode::Up) => self.binding = self.binding.saturating_sub(1),
            (Page::Bindings, KeyCode::Down) => {
                self.binding = (self.binding + 1).min(self.draft.repos.len() - 1)
            }
            (Page::Bindings, KeyCode::Char('p')) => self.draft.primary = self.binding,
            (Page::Bindings, KeyCode::Char('r')) if self.draft.repos.len() > 1 => {
                self.draft.repos.remove(self.binding);
                if self.draft.primary > self.binding {
                    self.draft.primary -= 1;
                } else if self.draft.primary == self.binding {
                    self.draft.primary = 0;
                }
                self.binding = self.binding.min(self.draft.repos.len() - 1);
            }
            (Page::Bindings, KeyCode::Enter) => self.go(Page::Setup),
            (Page::Setup, KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')) => {
                self.draft.setup_source = if self.draft.setup_source == SetupSource::Project {
                    SetupSource::PrimaryRepo
                } else {
                    SetupSource::Project
                }
            }
            (Page::Setup, KeyCode::Enter) => {
                self.go(Page::Preview);
                return WizardAction::Validate;
            }
            (Page::Preview, KeyCode::Enter) if self.validation.as_ref().is_some_and(|v| v.ok) => {
                return WizardAction::Create
            }
            (Page::Preview, KeyCode::Char('v')) => return WizardAction::Validate,
            (Page::Created, KeyCode::Char('a')) if self.offer_audit => {
                return WizardAction::OpenTab { audit: true }
            }
            (Page::Created, KeyCode::Enter) => return WizardAction::OpenTab { audit: false },
            (_, KeyCode::Up) => self.scroll = self.scroll.saturating_sub(1),
            (_, KeyCode::Down) => self.scroll = self.scroll.saturating_add(1),
            (_, KeyCode::PageUp) => self.scroll = self.scroll.saturating_sub(5),
            (_, KeyCode::PageDown) => self.scroll = self.scroll.saturating_add(5),
            _ => {}
        }
        WizardAction::None
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("Name: {}", self.draft.name)];
        match self.page {
            Page::Name => lines.push(format!("Project name: {}", self.editor.text)),
            Page::Path => lines.push(format!(
                "Repository / working directory: {}",
                self.editor.text
            )),
            Page::Slug => lines.extend([
                format!("Slug: {}", self.editor.text),
                "Leave blank to suggest a slug from the root name.".into(),
            ]),
            Page::Scope => lines.extend([
                format!(
                    "Mount scope: {:?}",
                    self.draft.repos[self.binding].mount_scope.unwrap()
                ),
                "Directory mounts exactly the chosen directory.".into(),
                "GitRoot authorizes the containing Git root (including parent directories).".into(),
                "Left/Right: choose scope; review the canonical root before saving.".into(),
            ]),
            Page::Bindings => {
                for (i, repo) in self.draft.repos.iter().enumerate() {
                    lines.push(format!(
                        "{} {} {} {:?}{}",
                        if self.binding == i { ">" } else { " " },
                        repo.slug.as_deref().unwrap_or("(suggest slug)"),
                        match &repo.source {
                            RepoDraftSourceWire::Local { path } => path.display().to_string(),
                            RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
                        },
                        repo.mount_scope,
                        if self.draft.primary == i {
                            " [primary]"
                        } else {
                            ""
                        }
                    ));
                }
                lines.push("Up/Down: binding; a: add; e: edit; r: remove; p: primary".into());
            }
            Page::Setup => lines.extend([
                format!(
                    "Setup: {}",
                    if self.draft.setup_source == SetupSource::Project {
                        "Create/use project-owned setup"
                    } else {
                        "Use primary repo"
                    }
                ),
                "One choice for config, Dockerfiles, images, agents, workflows and skills.".into(),
                "Left/Right: choose; Enter: validate and preview".into(),
            ]),
            Page::Preview => {
                if let Some(v) = &self.validation {
                    for issue in &v.issues {
                        lines.push(format!(
                            "{:?}: {} ({})",
                            issue.field, issue.message, issue.code
                        ));
                    }
                    if let Some(p) = &v.preview {
                        lines.push(format!("Create: {}/config.json", p.project_dir));
                        lines.push(format!(
                            "Setup origin: {} ({:?})",
                            p.setup_origin, p.setup_source
                        ));
                        for repo in &p.repos {
                            lines.push(format!(
                                "{}: {} -> {} ({:?}){}",
                                repo.slug,
                                repo.root,
                                repo.guest_path,
                                repo.mount_scope,
                                if repo.is_primary { " [primary]" } else { "" }
                            ));
                        }
                        let r = &p.requirements;
                        if r.is_complete() {
                            lines.push("Setup requirements: complete".into());
                        }
                        if r.missing_config {
                            lines.push("Missing setup config.json".into());
                        }
                        if r.missing_project_dockerfile {
                            lines.push(format!("Missing {}", r.project_dockerfile));
                        }
                        for agent in &r.missing_agent_dockerfiles {
                            lines.push(format!("Missing agent Dockerfile: {agent}"));
                        }
                        if r.unwritable {
                            lines.push("Setup origin is absent or unwritable".into());
                        }
                        for path in &r.symlinked_entries {
                            lines.push(format!("Inaccessible / linked setup entry: {path}"));
                        }
                        if p.offer_project_setup {
                            lines.push("Primary setup is incomplete. Shift-Tab to choose project-owned setup.".into());
                        }
                        if p.setup_source == SetupSource::Project {
                            lines.push("Missing templates will be created only in the project folder. Repository code is mounted at runtime.".into());
                        }
                        if p.offer_refresh_audit {
                            lines.push("After creation: optional Run Dockerfile refresh agent, for new or existing Dockerfiles.".into());
                        }
                    }
                    lines.push(
                        if v.ok {
                            "Enter: create project"
                        } else {
                            "Fix the fields with Shift-Tab, then validate again."
                        }
                        .into(),
                    );
                } else {
                    lines.push("Validating…".into());
                }
            }
            Page::Created => {
                lines.push(
                    "Project created and selected. Enter: open its first tab; Esc: keep it empty."
                        .into(),
                );
                if self.offer_audit {
                    lines.push("a: Run Dockerfile refresh agent (opens a project tab with the existing agent and build progress UI).".into());
                }
            }
        }
        if let Some(error) = &self.error {
            lines.push(format!("Error: {error}"));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(w: &mut ProjectWizard, code: KeyCode) -> WizardAction {
        w.key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    #[test]
    fn interview_collects_bindings_slugs_primary_scope_and_one_setup_choice() {
        let mut wizard = ProjectWizard::new("/private/api".into());
        wizard.editor.set_text("Payments");
        key(&mut wizard, KeyCode::Enter);
        assert_eq!(wizard.draft.name, "Payments");
        assert_eq!(wizard.editor.text, "/private/api");
        key(&mut wizard, KeyCode::Enter);
        wizard.editor.set_text("api");
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Right);
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Char('a'));
        wizard.editor.set_text("/private/web");
        key(&mut wizard, KeyCode::Enter);
        wizard.editor.set_text("web");
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Char('p'));
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Right);
        assert!(matches!(
            key(&mut wizard, KeyCode::Enter),
            WizardAction::Validate
        ));
        assert_eq!(wizard.draft.primary, 1);
        assert_eq!(wizard.draft.repos.len(), 2);
        assert_eq!(wizard.draft.repos[0].slug.as_deref(), Some("api"));
        assert_eq!(
            wizard.draft.repos[0].mount_scope,
            Some(BindingMountScope::GitRoot)
        );
        assert_eq!(wizard.draft.repos[1].slug.as_deref(), Some("web"));
        assert_eq!(wizard.draft.setup_source, SetupSource::Project);
        assert!(
            matches!(key(&mut wizard, KeyCode::Enter), WizardAction::None),
            "cannot save before validation"
        );
    }
    #[test]
    fn refresh_offer_only_appears_after_project_owned_creation_and_decline_launches_nothing() {
        let mut w = ProjectWizard::new("/private/api".into());
        w.go(Page::Created);
        assert!(!w
            .lines()
            .iter()
            .any(|l| l.contains("Run Dockerfile refresh agent")));
        assert!(matches!(
            key(&mut w, KeyCode::Char('a')),
            WizardAction::None
        ));
        w.offer_audit = true;
        assert!(w
            .lines()
            .iter()
            .any(|l| l.contains("Run Dockerfile refresh agent")));
        assert!(matches!(
            key(&mut w, KeyCode::Enter),
            WizardAction::OpenTab { audit: false }
        ));
        assert!(matches!(
            key(&mut w, KeyCode::Char('a')),
            WizardAction::OpenTab { audit: true }
        ));
        assert!(matches!(key(&mut w, KeyCode::Esc), WizardAction::Cancel));
    }
    #[test]
    fn unicode_editor_and_back_navigation_retain_input() {
        let mut w = ProjectWizard::new("/private/api".into());
        for c in "支払い".chars() {
            key(&mut w, KeyCode::Char(c));
        }
        key(&mut w, KeyCode::Left);
        key(&mut w, KeyCode::Backspace);
        key(&mut w, KeyCode::Enter);
        w.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(w.editor.text, "支い");
        assert_eq!(w.draft.repos.len(), 1);
        assert!(matches!(key(&mut w, KeyCode::Esc), WizardAction::Cancel));
    }
}
