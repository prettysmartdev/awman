//! Project creation presentation. Validation and persistence belong to the instance.
use super::super::text_edit::TextEdit;
use crate::data::frontend_protocol::*;
use crate::data::project::{BindingMountScope, ProjectId, RepoSlug, SetupSource};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The wizard input a project issue is about, for display.
pub fn field_label(field: ProjectFieldWire) -> String {
    match field {
        ProjectFieldWire::Name => "Name".into(),
        ProjectFieldWire::Repo(index) => format!("Repository {}", index + 1),
        ProjectFieldWire::Slug(index) => format!("Repository {} slug", index + 1),
        ProjectFieldWire::Primary => "Primary repository".into(),
        ProjectFieldWire::SetupSource => "Setup source".into(),
        ProjectFieldWire::DefaultAgent => "Default agent".into(),
        ProjectFieldWire::General => "Project".into(),
    }
}

/// The editor field a project issue is about, so the editor can mark it.
pub fn editor_field(field: ProjectFieldWire) -> crate::data::project::ProjectEditorField {
    use crate::data::project::ProjectEditorField as F;
    match field {
        ProjectFieldWire::Name => F::Name,
        ProjectFieldWire::Repo(index) | ProjectFieldWire::Slug(index) => F::Repo(index),
        ProjectFieldWire::Primary => F::Primary,
        ProjectFieldWire::SetupSource => F::SetupSource,
        ProjectFieldWire::DefaultAgent => F::Config("agents.default".into()),
        ProjectFieldWire::General => F::General,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Name,
    Path,
    Slug,
    Scope,
    Bindings,
    Setup,
    Agent,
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
    pub first_tab_opened: bool,
    pub scroll: u16,
}

pub enum WizardAction {
    None,
    Cancel,
    Validate,
    Create,
    OpenTab,
    Finish,
}

impl ProjectWizard {
    fn suggested_slug(&self) -> String {
        let source = match &self.draft.repos[self.binding].source {
            RepoDraftSourceWire::Local { path } => path.display().to_string(),
            RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
        };
        let taken: Vec<RepoSlug> = self
            .draft
            .repos
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != self.binding)
            .filter_map(|(_, repo)| repo.slug.as_deref().and_then(|s| RepoSlug::parse(s).ok()))
            .collect();
        RepoSlug::suggest(&source, &taken).to_string()
    }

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
                default_agent: None,
            },
            page: Page::Name,
            editor: TextEdit::new(false),
            binding: 0,
            validation: None,
            error: None,
            created: None,
            offer_audit: false,
            first_tab_opened: false,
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
            Page::Agent => {
                self.draft.default_agent = (!self.editor.text.trim().is_empty())
                    .then(|| self.editor.text.trim().to_string())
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
                .unwrap_or_else(|| self.suggested_slug()),
            Page::Agent => self.draft.default_agent.clone().unwrap_or_default(),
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
                Page::Agent => Page::Setup,
                Page::Preview if self.draft.setup_source == SetupSource::Project => Page::Agent,
                Page::Preview => Page::Setup,
                Page::Created => return WizardAction::None,
            };
            self.go(previous);
            return WizardAction::None;
        }
        if matches!(
            self.page,
            Page::Name | Page::Path | Page::Slug | Page::Agent
        ) {
            match key.code {
                KeyCode::Enter => {
                    if self.page == Page::Agent {
                        self.go(Page::Preview);
                        return WizardAction::Validate;
                    }
                    self.go(match self.page {
                        Page::Name => Page::Path,
                        Page::Path => Page::Slug,
                        _ => Page::Scope,
                    });
                }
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
            (Page::Scope, KeyCode::Up) => {
                self.draft.repos[self.binding].mount_scope = Some(BindingMountScope::Directory);
            }
            (Page::Scope, KeyCode::Down) => {
                self.draft.repos[self.binding].mount_scope = Some(BindingMountScope::GitRoot);
            }
            (Page::Scope, KeyCode::Char(' ')) => {
                let scope = &mut self.draft.repos[self.binding].mount_scope;
                *scope = Some(if *scope == Some(BindingMountScope::Directory) {
                    BindingMountScope::GitRoot
                } else {
                    BindingMountScope::Directory
                });
            }
            (Page::Scope, KeyCode::Enter) => self.go(Page::Bindings),
            (Page::Bindings, KeyCode::Char('a')) => {
                let parent = match &self.draft.repos[self.draft.primary].source {
                    RepoDraftSourceWire::Local { path } => path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(|parent| {
                            let mut value = parent.display().to_string();
                            if !value.ends_with(std::path::MAIN_SEPARATOR) {
                                value.push(std::path::MAIN_SEPARATOR);
                            }
                            value
                        })
                        .unwrap_or_default(),
                    RepoDraftSourceWire::Remote { .. } => String::new(),
                };
                self.draft.repos.push(RepoDraftWire {
                    slug: None,
                    source: RepoDraftSourceWire::Local {
                        path: parent.into(),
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
            (Page::Setup, KeyCode::Up) => self.draft.setup_source = SetupSource::PrimaryRepo,
            (Page::Setup, KeyCode::Down) => self.draft.setup_source = SetupSource::Project,
            (Page::Setup, KeyCode::Char(' ')) => {
                self.draft.setup_source = if self.draft.setup_source == SetupSource::Project {
                    SetupSource::PrimaryRepo
                } else {
                    SetupSource::Project
                }
            }
            (Page::Setup, KeyCode::Enter) => {
                if self.draft.setup_source == SetupSource::Project {
                    self.go(Page::Agent);
                } else {
                    self.draft.default_agent = None;
                    self.go(Page::Preview);
                    return WizardAction::Validate;
                }
            }
            (Page::Preview, KeyCode::Enter) if self.validation.as_ref().is_some_and(|v| v.ok) => {
                return WizardAction::Create
            }
            (Page::Preview, KeyCode::Char('v')) => return WizardAction::Validate,
            (Page::Created, KeyCode::Enter) => {
                return if self.first_tab_opened {
                    WizardAction::Finish
                } else {
                    WizardAction::OpenTab
                }
            }
            (_, KeyCode::Up) => self.scroll = self.scroll.saturating_sub(1),
            (_, KeyCode::Down) => self.scroll = self.scroll.saturating_add(1),
            (_, KeyCode::PageUp) => self.scroll = self.scroll.saturating_sub(5),
            (_, KeyCode::PageDown) => self.scroll = self.scroll.saturating_add(5),
            _ => {}
        }
        WizardAction::None
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.page {
            Page::Name => lines.push(format!("Project name: {}", self.editor.text)),
            Page::Path => lines.push(format!(
                "Repository / working directory: {}",
                self.editor.text
            )),
            Page::Slug => lines.extend([
                format!(
                    "Repository: {}",
                    match &self.draft.repos[self.binding].source {
                        RepoDraftSourceWire::Local { path } => path.display().to_string(),
                        RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
                    }
                ),
                format!("Slug: {}", self.editor.text),
            ]),
            Page::Agent => lines.push(format!("Default agent: {}", self.editor.text)),
            Page::Scope => lines.extend([
                format!(
                    "{} Directory",
                    if self.draft.repos[self.binding].mount_scope
                        == Some(BindingMountScope::Directory)
                    {
                        "✓"
                    } else {
                        " "
                    }
                ),
                "    Mount only the directory you entered.".into(),
                String::new(),
                format!(
                    "{} Git root",
                    if self.draft.repos[self.binding].mount_scope
                        == Some(BindingMountScope::GitRoot)
                    {
                        "✓"
                    } else {
                        " "
                    }
                ),
                "    Mount the entire containing Git repository.".into(),
                String::new(),
                "The review page shows the exact path that will be mounted.".into(),
            ]),
            Page::Bindings => {
                for (i, repo) in self.draft.repos.iter().enumerate() {
                    lines.push(format!(
                        "{} {} {} · {}",
                        if self.binding == i { "✓" } else { " " },
                        repo.slug.as_deref().unwrap_or("(suggest slug)"),
                        if self.draft.primary == i {
                            "[primary]"
                        } else {
                            ""
                        },
                        if repo.mount_scope == Some(BindingMountScope::GitRoot) {
                            "Git root"
                        } else {
                            "Directory"
                        },
                    ));
                    lines.push(format!(
                        "    {}",
                        match &repo.source {
                            RepoDraftSourceWire::Local { path } => path.display().to_string(),
                            RepoDraftSourceWire::Remote { repo_url, .. } => repo_url.clone(),
                        },
                    ));
                    lines.push(String::new());
                }
                lines.push(
                    "PRIMARY supplies the default tab and, if chosen, its setup files.".into(),
                );
            }
            Page::Setup => lines.extend([
                format!(
                    "Primary repository: {}",
                    self.draft.repos[self.draft.primary]
                        .slug
                        .as_deref()
                        .unwrap_or("(suggested slug)")
                ),
                String::new(),
                format!(
                    "{} Use setup from the primary repository",
                    if self.draft.setup_source == SetupSource::PrimaryRepo {
                        "✓"
                    } else {
                        " "
                    }
                ),
                "    Use its .awman/config.json, Dockerfile.dev and .awman/agents/".into(),
                "    for the project. Other repositories supply code only.".into(),
                String::new(),
                format!(
                    "{} Use project-owned setup",
                    if self.draft.setup_source == SetupSource::Project {
                        "✓"
                    } else {
                        " "
                    }
                ),
                "    Create config.json, Dockerfile.dev and .awman/agents/".into(),
                "    in the project folder, shared by all repositories.".into(),
                String::new(),
                "This choice also controls agent Dockerfiles and workflows.".into(),
            ]),
            Page::Preview => {
                if let Some(v) = &self.validation {
                    lines.push(if v.ok {
                        "✓ Ready to create".into()
                    } else {
                        "! Nothing has been created. Use Shift+Tab to go back and correct these fields, then press v here to check again.".into()
                    });
                    for issue in &v.issues {
                        lines.push(format!("! {}: {}", field_label(issue.field), issue.message));
                    }
                    if let Some(p) = &v.preview {
                        lines.push(String::new());
                        lines.push(format!("PROJECT  {}", self.draft.name));
                        lines.push(format!("Create in  {}", p.project_dir));
                        lines.push(format!("Setup origin  {}", p.setup_origin));
                        if let Some(agent) = &self.draft.default_agent {
                            lines.push(format!("Default agent  {agent}"));
                        }
                        if p.offer_refresh_audit {
                            lines.push("Optional after creation: Dockerfile refresh agent".into());
                        }
                        lines.push(String::new());
                        lines.push("REPOSITORIES".into());
                        for repo in &p.repos {
                            lines.push(format!(
                                "{}{}  {}",
                                if repo.is_primary { "★ " } else { "  " },
                                repo.slug,
                                repo.root,
                            ));
                            lines.push(format!(
                                "    {} · {}",
                                repo.guest_path,
                                if repo.mount_scope == BindingMountScope::GitRoot {
                                    "Git root"
                                } else {
                                    "Directory"
                                }
                            ));
                        }
                        lines.push(String::new());
                        lines.push(if p.setup_source == SetupSource::Project {
                            "SETUP CHECK · missing templates will be created".into()
                        } else {
                            "SETUP CHECK".into()
                        });
                        let r = &p.requirements;
                        if r.is_complete() {
                            lines.push("✓ Required setup files are present".into());
                        }
                        if r.missing_config {
                            lines.push("Missing setup config.json; prepare the selected setup with ready in the project tab after creation.".into());
                        }
                        if r.missing_project_dockerfile {
                            lines.push(format!("Missing {}; create it through ready in the project tab after creation, or restore your existing Dockerfile.", r.project_dockerfile));
                        }
                        for agent in &r.missing_agent_dockerfiles {
                            lines.push(format!("Missing agent Dockerfile: {agent}; use ready in the project tab to prepare that agent before launching it."));
                        }
                        if r.unwritable {
                            lines.push("Setup origin is absent or unwritable; restore the directory and write access, or go back and select another setup source.".into());
                        }
                        for path in &r.symlinked_entries {
                            lines.push(format!("Inaccessible / linked setup entry: {path}; restore an accessible real file or directory at this location before preparing setup."));
                        }
                        if p.offer_project_setup {
                            lines.push("Tip: primary setup is incomplete. Go back and choose project-owned setup to create the missing files.".into());
                        }
                    }
                } else {
                    lines.push("Checking project details…".into());
                }
            }
            Page::Created => {
                lines.push(if self.first_tab_opened {
                    "Project created and its first tab is ready.".into()
                } else if self.error.is_some() {
                    "Project saved, but its first tab could not open. Fix the error below and press Enter to retry, or Esc to close; the created project is kept."
                        .into()
                } else {
                    "Project created and selected. Opening its first tab…".into()
                });
                if self.offer_audit {
                    lines.push(String::new());
                    lines.push("In the project tab, run ready --refresh to have an agent".into());
                    lines.push("build Dockerfile.dev for the combined repositories.".into());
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
        assert_eq!(wizard.editor.text, "api");
        assert!(wizard
            .lines()
            .iter()
            .any(|line| line == "Repository: /private/api"));
        key(&mut wizard, KeyCode::Enter);
        assert!(wizard.lines().iter().any(|line| line == "✓ Directory"));
        key(&mut wizard, KeyCode::Down);
        key(&mut wizard, KeyCode::Down);
        assert!(wizard.lines().iter().any(|line| line == "✓ Git root"));
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Char('a'));
        assert_eq!(
            wizard.editor.text,
            format!("/private{}", std::path::MAIN_SEPARATOR)
        );
        wizard.editor.set_text("/private/web");
        key(&mut wizard, KeyCode::Enter);
        assert_eq!(wizard.editor.text, "web");
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Enter);
        assert!(wizard.lines().iter().any(|line| line.starts_with("✓ web")));
        key(&mut wizard, KeyCode::Char('p'));
        key(&mut wizard, KeyCode::Enter);
        assert!(wizard
            .lines()
            .iter()
            .any(|line| line == "✓ Use setup from the primary repository"));
        key(&mut wizard, KeyCode::Down);
        assert!(matches!(
            key(&mut wizard, KeyCode::Enter),
            WizardAction::None
        ));
        assert_eq!(wizard.page, Page::Agent);
        wizard.editor.set_text("codex");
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
        assert_eq!(wizard.draft.default_agent.as_deref(), Some("codex"));
        assert!(
            matches!(key(&mut wizard, KeyCode::Enter), WizardAction::None),
            "cannot save before validation"
        );
    }
    #[test]
    fn created_page_explains_refresh_command_without_launching_it() {
        let mut w = ProjectWizard::new("/private/api".into());
        w.go(Page::Created);
        assert!(!w.lines().iter().any(|l| l.contains("ready --refresh")));
        assert!(matches!(
            key(&mut w, KeyCode::Char('a')),
            WizardAction::None
        ));
        w.offer_audit = true;
        assert!(w.lines().iter().any(|l| l.contains("ready --refresh")));
        assert!(matches!(key(&mut w, KeyCode::Enter), WizardAction::OpenTab));
        assert!(matches!(
            key(&mut w, KeyCode::Char('a')),
            WizardAction::None
        ));
        assert!(matches!(key(&mut w, KeyCode::Esc), WizardAction::Cancel));
    }
    #[test]
    fn suggested_slug_avoids_an_existing_slug() {
        let mut wizard = ProjectWizard::new("/private/api".into());
        wizard.go(Page::Path);
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Enter);
        key(&mut wizard, KeyCode::Char('a'));
        wizard.editor.set_text("/other/api");
        key(&mut wizard, KeyCode::Enter);
        assert_eq!(wizard.editor.text, "api-2");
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
