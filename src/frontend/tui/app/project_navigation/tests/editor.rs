//! Project editor journeys (WI 0118) through the real key handler, renderer
//! and command-owned instance: Ctrl-E/Ctrl-D on the highlighted project,
//! overview → section → overview, one save for several sections, discard,
//! revision conflict, deletion, approval repair and narrow frames.
use super::*;
use crate::data::project::ProjectErrorCode;
use crate::data::project::{CandidateConfigChange, ProjectEditorBaseline, ProjectEditorField};
use crate::frontend::tui::dialogs::project_editor::Screen;

macro_rules! case {
    ($name:literal $(,)?) => {
        crate::data::project::testing::sandbox(TestCase::component(concat!(
            "frontend::tui::app::project_navigation::tests::editor::",
            $name
        )))
    };
}

/// Two named projects; `Payments` is selected, `Billing` is not.
fn two_projects(app: &mut App, s: &TestSandbox) -> (ProjectId, ProjectId) {
    let payments = create(app, draft(s, "Payments", SetupSource::PrimaryRepo));
    let billing = create(app, draft(s, "Billing", SetupSource::PrimaryRepo));
    select(app, Some(payments));
    (payments, billing)
}

fn index_of(app: &App, id: ProjectId) -> usize {
    app.projects
        .projection
        .entries
        .iter()
        .position(|e| e.id == Some(id))
        .unwrap()
}

/// Enter selection mode and highlight `target` (`None` = Default).
fn highlight(app: &mut App, target: Option<ProjectId>) {
    if app.projects.highlight.is_none() {
        ctrl(app, 'p');
    }
    let want = match target {
        Some(id) => index_of(app, id),
        None => 0,
    };
    while app.projects.highlight.unwrap() > want {
        bare(app, KeyCode::Up);
    }
    while app.projects.highlight.unwrap() < want {
        bare(app, KeyCode::Down);
    }
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        bare(app, KeyCode::Char(c));
    }
}

fn baseline(app: &App, id: ProjectId) -> ProjectEditorBaseline {
    match app
        .backend
        .project_request(ProjectRequest::EditorOpen { project_id: id })
    {
        ProjectResult::Ok {
            response: ProjectResponse::Editor { baseline },
        } => *baseline,
        other => panic!("editor open failed: {other:?}"),
    }
}

fn config_bytes(app: &App, id: ProjectId) -> String {
    std::fs::read_to_string(
        std::path::Path::new(&baseline(app, id).project_dir).join("config.json"),
    )
    .unwrap()
}

fn open_editor(app: &mut App, id: ProjectId) {
    highlight(app, Some(id));
    ctrl(app, 'e');
    settled(app);
    assert_eq!(app.projects.editor.as_ref().unwrap().project_id, id);
}

/// Move the overview cursor to the section titled `title` and open it.
fn open_section(app: &mut App, title: &str) {
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.screen, Screen::Overview);
    let want = editor
        .sections()
        .iter()
        .position(|s| s.title() == title)
        .unwrap();
    while app.projects.editor.as_ref().unwrap().overview_cursor > want {
        bare(app, KeyCode::Up);
    }
    while app.projects.editor.as_ref().unwrap().overview_cursor < want {
        bare(app, KeyCode::Down);
    }
    bare(app, KeyCode::Enter);
}

/// Stage `agents.default = value` through the settings screen.
fn stage_agent(app: &mut App, value: &str) {
    open_section(app, "Project settings");
    let index = app
        .projects
        .editor
        .as_ref()
        .unwrap()
        .baseline
        .config
        .iter()
        .position(|c| c.key == "agents.default")
        .unwrap();
    for _ in 0..index {
        bare(app, KeyCode::Down);
    }
    bare(app, KeyCode::Enter);
    type_text(app, value);
    bare(app, KeyCode::Enter);
    bare(app, KeyCode::Esc);
}

/// Rename through the details screen (the name is its first row).
fn stage_rename(app: &mut App, suffix: &str) {
    open_section(app, "Project details");
    bare(app, KeyCode::Enter);
    type_text(app, suffix);
    bare(app, KeyCode::Enter);
    bare(app, KeyCode::Esc);
}

#[tokio::test]
async fn ctrl_e_opens_the_highlighted_project_without_switching_and_hints_follow_the_projection() {
    let s = case!(
        "ctrl_e_opens_the_highlighted_project_without_switching_and_hints_follow_the_projection",
    );
    let (mut app, backend) = fixture(&s);
    let (payments, billing) = two_projects(&mut app, &s);
    let active = app.active_tab;

    // Hints for a highlighted named project come from its projection.
    highlight(&mut app, Some(billing));
    let frame = draw(&mut app, 140, 30);
    assert!(frame.contains("Ctrl-E Edit"), "{frame}");
    assert!(frame.contains("Ctrl-D Delete"));
    // Default and `+ New Project` show neither.
    highlight(&mut app, None);
    let frame = draw(&mut app, 140, 30);
    assert!(!frame.contains("Ctrl-E") && !frame.contains("Ctrl-D"));
    let plus = app.projects.projection.entries.len();
    while app.projects.highlight.unwrap() < plus {
        bare(&mut app, KeyCode::Down);
    }
    assert!(!draw(&mut app, 140, 30).contains("Ctrl-E"));
    // A projected-unavailable action is never hinted.
    let billing_index = index_of(&app, billing);
    let mut projection = app.projects.projection.clone();
    projection.entries[billing_index]
        .actions
        .actions
        .retain(|a| a.action != crate::data::project::ProjectManagementAction::Delete);
    app.projects.projection = projection;
    highlight(&mut app, Some(billing));
    let frame = draw(&mut app, 140, 30);
    assert!(frame.contains("Ctrl-E Edit") && !frame.contains("Ctrl-D"));
    ctrl(&mut app, 'd');
    assert!(
        app.projects.delete.is_none(),
        "unprojected delete is a no-op"
    );
    app.refresh_project_projection();

    // Ctrl-E opens the highlighted (not the selected) project.
    ctrl(&mut app, 'e');
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.project_id, billing);
    assert_eq!(editor.screen, Screen::Overview);
    assert_eq!(app.projects.projection.selected, Some(payments));
    assert_eq!(app.active_tab, active);
    let frame = draw(&mut app, 120, 34);
    assert!(frame.contains("Project · Billing"));
    assert!(frame.contains("Project details"));
    assert!(frame.contains("Project settings"));
    assert!(frame.contains("Review and save"));
    // Hints are hidden outside selection mode.
    bare(&mut app, KeyCode::Esc);
    assert!(app.projects.editor.is_none());
    bare(&mut app, KeyCode::Esc);
    assert_eq!(app.projects.highlight, None);
    assert!(!draw(&mut app, 140, 30).contains("Ctrl-E"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn default_and_new_project_rows_ignore_ctrl_e_and_ctrl_d() {
    let s = case!("default_and_new_project_rows_ignore_ctrl_e_and_ctrl_d");
    let (mut app, backend) = fixture(&s);
    let (payments, _) = two_projects(&mut app, &s);
    let tabs = app.tabs.len();
    let active = app.active_tab;
    highlight(&mut app, None);
    for key in ['e', 'd'] {
        ctrl(&mut app, key);
        assert!(!app.projects.busy());
        assert!(app.projects.editor.is_none() && app.projects.delete.is_none());
        assert_eq!(app.projects.highlight, Some(0));
    }
    let plus = app.projects.projection.entries.len();
    while app.projects.highlight.unwrap() < plus {
        bare(&mut app, KeyCode::Down);
    }
    for key in ['e', 'd'] {
        ctrl(&mut app, key);
        assert!(app.projects.editor.is_none() && app.projects.delete.is_none());
        assert!(app.projects.wizard.is_none());
        assert_eq!(app.projects.highlight, Some(plus));
    }
    assert_eq!(app.projects.projection.selected, Some(payments));
    assert_eq!((app.tabs.len(), app.active_tab), (tabs, active));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn ctrl_d_outside_selection_still_moves_to_the_next_tab() {
    let s = case!("ctrl_d_outside_selection_still_moves_to_the_next_tab");
    let (mut app, backend) = fixture(&s);
    let other = s.work().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let session = Session::open_at_directory_root(
        other,
        SessionOpenOptions {
            env: Some(app.active_tab().session.env().clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let second = session.id();
    app.push_tab(Tab::new(session));
    app.refresh_project_projection();
    app.active_tab = 0;
    assert!(app.projects.highlight.is_none());
    ctrl(&mut app, 'd');
    assert_eq!(app.active_tab().session.id(), second);
    assert!(app.projects.delete.is_none());
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn sections_stage_one_draft_and_one_save_writes_everything() {
    let s = case!("sections_stage_one_draft_and_one_save_writes_everything");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let before = config_bytes(&app, billing);
    open_editor(&mut app, billing);

    // Overview → details → overview keeps the draft.
    stage_rename(&mut app, " Ops");
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.screen, Screen::Overview);
    assert!(editor.dirty());
    assert_eq!(editor.draft.metadata.name, "Billing Ops");
    // Overview → settings → overview adds to the same draft.
    stage_agent(&mut app, "codex");
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.draft.metadata.name, "Billing Ops");
    assert_eq!(
        editor.draft.config,
        vec![CandidateConfigChange::Set {
            key: "agents.default".into(),
            value: "codex".into()
        }]
    );
    let frame = draw(&mut app, 120, 40);
    assert!(frame.contains("codex (changed)") || frame.contains("1 staged change"));
    // No section wrote anything.
    assert_eq!(config_bytes(&app, billing), before);

    // Final review shows Layer 2's preview of both sections.
    open_section(&mut app, "Review and save");
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    let preview = editor.preview.as_ref().unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    assert!(!preview.metadata_changes.is_empty());
    assert_eq!(preview.config_changes.len(), 1);
    assert!(editor.save_offered());
    let frame = draw(&mut app, 120, 40);
    assert!(frame.contains("PROJECT DETAILS"));
    assert!(frame.contains("SETTINGS"));
    assert!(frame.contains("[Enter/s] save all"));
    assert_eq!(config_bytes(&app, billing), before);

    // One Save commits the whole candidate.
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    assert!(app.status_bar.text.contains("Saved project Billing Ops"));
    let saved = baseline(&app, billing);
    assert_eq!(saved.name, "Billing Ops");
    let agent = saved
        .config
        .iter()
        .find(|c| c.key == "agents.default")
        .unwrap();
    assert_eq!(agent.project_value, Some("codex".into()));
    assert_eq!(
        app.projects.projection.entry(Some(billing)).unwrap().name,
        "Billing Ops"
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn leaving_with_unsaved_changes_asks_to_discard_or_keep_editing() {
    let s = case!("leaving_with_unsaved_changes_asks_to_discard_or_keep_editing");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let before = config_bytes(&app, billing);
    open_editor(&mut app, billing);
    stage_rename(&mut app, "2");
    // Esc from the overview with changes asks first.
    bare(&mut app, KeyCode::Esc);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(editor.confirm_discard);
    assert!(draw(&mut app, 100, 30).contains("unsaved changes"));
    // Keep editing retains the draft.
    bare(&mut app, KeyCode::Char('k'));
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor.confirm_discard);
    assert_eq!(editor.draft.metadata.name, "Billing2");
    // Discard closes without writing.
    bare(&mut app, KeyCode::Esc);
    bare(&mut app, KeyCode::Char('d'));
    assert!(app.projects.editor.is_none());
    assert_eq!(app.projects.highlight, Some(index_of(&app, billing)));
    assert_eq!(config_bytes(&app, billing), before);
    // An unchanged editor closes straight away.
    ctrl(&mut app, 'e');
    settled(&mut app);
    bare(&mut app, KeyCode::Esc);
    assert!(app.projects.editor.is_none());
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn a_revision_conflict_keeps_the_whole_draft_and_writes_nothing() {
    let s = case!("a_revision_conflict_keeps_the_whole_draft_and_writes_nothing");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    stage_rename(&mut app, " Ops");
    stage_agent(&mut app, "codex");
    open_section(&mut app, "Project settings");
    let position = app
        .projects
        .editor
        .as_ref()
        .unwrap()
        .settings_rows()
        .iter()
        .position(|row| row.key == "agents.flags")
        .unwrap();
    bare(&mut app, KeyCode::Home);
    for _ in 0..position {
        bare(&mut app, KeyCode::Down);
    }
    ctrl(&mut app, 'n');
    type_text(&mut app, "draft-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, r#"["--dir", "a,b"]"#);
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(app.projects.editor.as_ref().unwrap().save_offered());

    // Someone else saves first.
    let fresh = baseline(&app, billing);
    let mut other = crate::command::project::editor::candidate_from_baseline(&fresh);
    other.metadata.name = "Invoices".into();
    let ProjectResult::Ok {
        response: ProjectResponse::EditorSave { result },
    } = app.backend.project_request(ProjectRequest::EditorSave {
        project_id: billing,
        candidate: other,
    })
    else {
        panic!("other save");
    };
    assert!(result.is_saved());
    let between = config_bytes(&app, billing);

    // Our save is refused as a whole: no partial write, draft kept.
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.screen, Screen::Review);
    assert!(editor.stale);
    assert!(editor
        .issues
        .iter()
        .any(|i| i.field == ProjectEditorField::Revision));
    assert_eq!(editor.draft.metadata.name, "Billing Ops");
    assert_eq!(editor.draft.config.len(), 2);
    assert!(editor
        .settings_rows()
        .iter()
        .any(|row| row.key == "agents.flags.draft-agent"));
    assert_eq!(editor.baseline.name, "Invoices", "baseline refreshed");
    assert!(!editor.save_offered());
    assert_eq!(config_bytes(&app, billing), between);
    let frame = draw(&mut app, 120, 40);
    assert!(frame.contains("changed since you opened it"));
    // Save is not offered until the user reviews against the latest version.
    bare(&mut app, KeyCode::Enter);
    assert!(!app.projects.busy());

    bare(&mut app, KeyCode::Char('r'));
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor.stale);
    assert!(editor.save_offered(), "{:?}", editor.issues);
    bare(&mut app, KeyCode::Char('s'));
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    let saved = baseline(&app, billing);
    assert_eq!(saved.name, "Billing Ops");
    assert_eq!(
        saved
            .config
            .iter()
            .find(|row| row.key == "agents.flags.draft-agent")
            .unwrap()
            .project_value,
        Some(serde_json::json!(["--dir", "a,b"]))
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn delete_names_the_folder_and_cancel_or_confirm_acts_on_the_highlight_only() {
    let s = case!("delete_names_the_folder_and_cancel_or_confirm_acts_on_the_highlight_only");
    let (mut app, backend) = fixture(&s);
    let (payments, billing) = two_projects(&mut app, &s);
    let repo = s.work().join("Billing");
    highlight(&mut app, Some(billing));
    ctrl(&mut app, 'd');
    let dialog = app.projects.delete.as_ref().unwrap();
    assert_eq!(dialog.project_id, billing);
    assert!(dialog.hint.contains("projects/"), "{}", dialog.hint);
    let frame = draw(&mut app, 120, 34);
    assert!(frame.contains("Delete Billing?"));
    assert!(frame.contains("remain on disk"));
    assert!(dialog_hint_mentions_repositories(&app));
    // Cancel (Esc, or Enter on the default Cancel button) keeps the project.
    bare(&mut app, KeyCode::Esc);
    assert!(app.projects.delete.is_none());
    ctrl(&mut app, 'd');
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.delete.is_none());
    assert!(!app.projects.busy());
    assert!(app.projects.projection.entry(Some(billing)).is_some());
    // Confirm deletes only the highlighted project; repositories remain.
    ctrl(&mut app, 'd');
    bare(&mut app, KeyCode::Right);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.projects.delete.is_none());
    assert!(app.projects.projection.entry(Some(billing)).is_none());
    assert_eq!(app.projects.projection.selected, Some(payments));
    assert!(repo.is_dir());
    assert!(app.status_bar.text.contains("Deleted project Billing"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn an_unapproved_project_opens_its_repair_review_read_only_until_approved() {
    let s = case!("an_unapproved_project_opens_its_repair_review_read_only_until_approved");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let path = std::path::Path::new(&baseline(&app, billing).project_dir).join("config.json");
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["project"]["name"] = "Billing Renamed".into();
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    backend.instance().refresh_projects();
    app.refresh_project_projection();

    highlight(&mut app, Some(billing));
    // The repair entry is offered under its projected label.
    assert!(draw(&mut app, 140, 30).contains("Ctrl-E Review"));
    ctrl(&mut app, 'e');
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(editor.read_only());
    assert!(!editor
        .sections()
        .iter()
        .any(|s| s.title() == "Review and save"));
    // Details are visible but cannot be changed.
    open_section(&mut app, "Project details");
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.editor.as_ref().unwrap().text.is_none());
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review changes and approve");
    let frame = draw(&mut app, 120, 40);
    assert!(
        frame.contains("WHAT CHANGED") || frame.contains("previous binding details unavailable")
    );
    assert!(frame.contains("CURRENT REPOSITORIES"));
    assert!(frame.contains("[a] approve"));
    bare(&mut app, KeyCode::Char('a'));
    settled(&mut app);
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(
        !editor.read_only(),
        "approval reopens an editable baseline: {:?} {:?}",
        editor.notice,
        editor.baseline.approval_review
    );
    assert!(editor.notice.as_deref().unwrap().contains("Approved"));
    assert!(matches!(
        app.projects.projection.entry(Some(billing)).unwrap().status,
        crate::data::instance_snapshot::ProjectEntryStatus::Ready
    ));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn narrow_terminals_keep_editor_and_delete_dialogs_usable() {
    let s = case!("narrow_terminals_keep_editor_and_delete_dialogs_usable");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    for (w, h) in [(30, 10), (44, 14), (20, 6), (8, 4), (1, 1)] {
        draw(&mut app, w, h);
    }
    assert!(draw(&mut app, 60, 16).contains("Overview"));
    open_section(&mut app, "Project settings");
    bare(&mut app, KeyCode::Enter);
    // The input box and the long settings list fit a small frame.
    for (w, h) in [(40, 12), (60, 9), (24, 7)] {
        draw(&mut app, w, h);
    }
    bare(&mut app, KeyCode::Esc);
    bare(&mut app, KeyCode::Esc);
    bare(&mut app, KeyCode::Esc);
    assert!(app.projects.editor.is_none());
    ctrl(&mut app, 'd');
    for (w, h) in [(30, 10), (20, 6), (1, 1)] {
        draw(&mut app, w, h);
    }
    assert!(draw(&mut app, 50, 14).contains("Delete Billing?"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn operation_errors_keep_the_draft_and_show_scrollable_recovery_steps() {
    let s = case!("operation_errors_keep_the_draft_and_show_scrollable_recovery_steps");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    stage_rename(&mut app, " Ops");
    let draft = app.projects.editor.as_ref().unwrap().draft.clone();
    let message = format!(
        "Cannot save project settings.\n{}\nRestore access, then check again.",
        "The configured runtime could not inspect this project's previous sandbox.\n".repeat(12)
    );
    assert!(app
        .editor_reply(
            PendingOp::EditorSave,
            ProjectResult::Error {
                code: ProjectErrorCode::ProjectInUse.as_str().into(),
                message,
                issues: vec![],
            }
        )
        .is_none());
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.draft, draft);
    assert_eq!(editor.screen, Screen::Review);
    assert!(draw(&mut app, 60, 20).contains("Cannot save project settings."));
    let mut found_recovery = false;
    for _ in 0..20 {
        bare(&mut app, KeyCode::PageDown);
        if draw(&mut app, 60, 20).contains("Restore access, then check again.") {
            found_recovery = true;
            break;
        }
    }
    assert!(
        found_recovery,
        "the final recovery step must be reachable on a narrow terminal"
    );
    bare(&mut app, KeyCode::Esc);
    assert_eq!(app.projects.editor.as_ref().unwrap().draft, draft);
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn a_refused_save_result_is_shown_without_closing_the_editor() {
    let s = case!("a_refused_save_result_is_shown_without_closing_the_editor");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    // A name collision is Layer 2's decision; the TUI just shows it.
    open_section(&mut app, "Project details");
    bare(&mut app, KeyCode::Enter);
    for _ in 0.."Billing".len() {
        bare(&mut app, KeyCode::Backspace);
    }
    type_text(&mut app, "Payments");
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor.preview.as_ref().unwrap().ok);
    assert!(!editor.save_offered());
    assert!(!editor.issues.is_empty());
    bare(&mut app, KeyCode::Enter);
    assert!(
        !app.projects.busy(),
        "no save is sent for a refused preview"
    );
    assert!(draw(&mut app, 120, 40).contains("PROBLEMS"));
    // Returning to the section keeps the typed draft.
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Project details");
    assert_eq!(
        app.projects.editor.as_ref().unwrap().draft.metadata.name,
        "Payments"
    );
    drop(app);
    drop(backend);
    s.finish();
}

fn dialog_hint_mentions_repositories(app: &App) -> bool {
    app.projects.delete.as_ref().is_some_and(|d| {
        d.hint
            .contains("repositories and their files are not touched")
    })
}

/// Review finding: another save landing before the *first* preview must not
/// strand the draft. The preview fetches the newer baseline, keeps the draft
/// and offers an explicit review (`r`) and then a save.
#[tokio::test]
async fn a_conflict_found_by_the_first_preview_keeps_the_draft_and_offers_review() {
    let s = case!("a_conflict_found_by_the_first_preview_keeps_the_draft_and_offers_review");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    stage_rename(&mut app, " Ops");
    stage_agent(&mut app, "codex");

    // Someone else saves before this draft was ever previewed.
    let fresh = baseline(&app, billing);
    let mut other = crate::command::project::editor::candidate_from_baseline(&fresh);
    other.metadata.name = "Invoices".into();
    let ProjectResult::Ok {
        response: ProjectResponse::EditorSave { result },
    } = app.backend.project_request(ProjectRequest::EditorSave {
        project_id: billing,
        candidate: other,
    })
    else {
        panic!("other save");
    };
    assert!(result.is_saved());

    open_section(&mut app, "Review and save");
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(editor.stale, "{:?}", editor.issues);
    assert_eq!(editor.baseline.name, "Invoices", "baseline refreshed");
    assert_eq!(editor.draft.metadata.name, "Billing Ops");
    assert_eq!(editor.draft.config.len(), 1);
    assert!(!editor.save_offered());

    bare(&mut app, KeyCode::Char('r'));
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor.stale);
    assert!(editor.save_offered(), "{:?}", editor.issues);
    bare(&mut app, KeyCode::Char('s'));
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    assert_eq!(baseline(&app, billing).name, "Billing Ops");
    drop(app);
    drop(backend);
    s.finish();
}

/// Review finding: removing the chosen primary never silently appoints the
/// next repository; the draft has no primary until the user picks one.
#[tokio::test]
async fn removing_the_chosen_primary_leaves_no_primary_until_one_is_chosen() {
    use crate::data::project::{CandidatePrimary, CandidateRepo};
    let s = case!("removing_the_chosen_primary_leaves_no_primary_until_one_is_chosen");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project details");
    let editor = app.projects.editor.as_mut().unwrap();
    let first_new = editor.draft.metadata.repos.len();
    for path in ["/new/first", "/new/second", "/new/third"] {
        editor.draft.metadata.repos.push(CandidateRepo::New {
            repo: RepoDraftWire {
                slug: None,
                source: RepoDraftSourceWire::Local { path: path.into() },
                mount_scope: None,
            },
        });
    }
    // Choose the middle new repository, then remove the first new one: the
    // choice follows the same entry.
    editor.draft.metadata.primary = CandidatePrimary::Index(first_new + 1);
    editor.details.cursor = 1 + first_new;
    bare(&mut app, KeyCode::Char('r'));
    let editor = app.projects.editor.as_mut().unwrap();
    assert_eq!(
        editor.draft.metadata.primary,
        CandidatePrimary::Index(first_new)
    );
    // Removing the chosen one leaves no primary.
    editor.details.cursor = 1 + first_new;
    bare(&mut app, KeyCode::Char('r'));
    let editor = app.projects.editor.as_ref().unwrap();
    assert_eq!(editor.draft.metadata.primary, CandidatePrimary::Unselected);
    assert!((0..editor.draft.metadata.repos.len()).all(|i| !editor.repo_view(i).unwrap().3));
    // Layer 2 reports the missing primary as a field issue on the kept draft.
    let ProjectResult::Ok {
        response: ProjectResponse::EditorPreview { preview },
    } = app.backend.project_request(ProjectRequest::EditorPreview {
        project_id: billing,
        candidate: editor.draft.clone(),
    })
    else {
        panic!("preview");
    };
    assert!(preview
        .issues
        .iter()
        .any(|i| i.code == ProjectErrorCode::ProjectPrimaryRequired));
    drop(app);
    drop(backend);
    s.finish();
}

/// Review finding: a terminal too short for the boxed input still shows the
/// field being edited, its value and what is typed.
#[tokio::test]
async fn short_terminals_show_the_field_being_edited() {
    let s = case!("short_terminals_show_the_field_being_edited");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project details");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "X");
    for (w, h) in [(60, 9), (40, 8), (24, 7)] {
        let frame = draw(&mut app, w, h);
        assert!(frame.contains("BillingX"), "{w}x{h}:\n{frame}");
    }
    drop(app);
    drop(backend);
    s.finish();
}

/// Review finding: an open project whose record became malformed still has
/// a repair entry. Ctrl-E shows Layer 2's diagnostic, naming the failed
/// project folder, instead of doing nothing.
#[tokio::test]
async fn a_malformed_open_project_shows_its_repair_diagnostic() {
    let s = case!("a_malformed_open_project_shows_its_repair_diagnostic");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    select(&mut app, Some(billing));
    let dir = baseline(&app, billing).project_dir;
    std::fs::write(std::path::Path::new(&dir).join("config.json"), "{ not json").unwrap();
    // The local backend rediscovers projects at most every two seconds.
    awman_test_support::wait_for(
        "the malformed record is projected",
        std::time::Duration::from_secs(6),
        || {
            app.refresh_project_projection();
            app.projects
                .projection
                .entries
                .iter()
                .find(|e| e.id == Some(billing))
                .filter(|e| {
                    matches!(
                        e.status,
                        crate::data::instance_snapshot::ProjectEntryStatus::Unavailable { .. }
                    )
                })
                .map(|_| ())
        },
    );
    highlight(&mut app, Some(billing));
    assert!(draw(&mut app, 900, 30).contains("Ctrl-E Repair details"));
    ctrl(&mut app, 'e');
    assert!(app.projects.editor.is_none());
    let shown = app.projects.error.clone().unwrap_or_default();
    assert!(
        shown.contains("Repair or restore its config.json"),
        "{shown}"
    );
    assert!(shown.contains(&dir), "{shown}");
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn settings_use_scoped_table_and_shared_value_parser() {
    let s = case!("settings_use_scoped_table_and_shared_value_parser");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project settings");
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor
        .baseline
        .config
        .iter()
        .any(|e| e.key == "runtime.kind"));
    let frame = draw(&mut app, 120, 40);
    assert!(frame.contains("Project draft"));
    assert!(frame.contains("Effective (saved)"));

    // Rows are addressed by key among the visible rows, never by baseline
    // position.
    let goto = |app: &mut App, field: &str| {
        let editor = app.projects.editor.as_mut().unwrap();
        editor.settings_cursor = editor
            .settings_rows()
            .iter()
            .position(|r| r.key == field)
            .unwrap();
    };
    // A Dockerfile path that resolves outside the selected setup root is
    // reported against runtime.dockerfile before anything is saved.
    goto(&mut app, "runtime.dockerfile");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "123");
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(!editor.save_offered());
    assert!(
        editor
            .issues_for(&ProjectEditorField::Config("runtime.dockerfile".into()))
            .iter()
            .any(|i| i.code == ProjectErrorCode::ProjectConfigValueInvalid),
        "{:?}",
        editor.issues
    );
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Project settings");
    // A valid absolute path inside the primary repository is accepted.
    let dockerfile = s.work().join("Billing").join("Dockerfile.dev");
    let dockerfile = dockerfile.to_string_lossy().into_owned();
    for (field, value) in [
        ("runtime.dockerfile", dockerfile.as_str()),
        ("agents.yolo.disallowedTools", "Write,Edit"),
    ] {
        goto(&mut app, field);
        bare(&mut app, KeyCode::Enter);
        if field == "runtime.dockerfile" {
            for _ in 0..3 {
                bare(&mut app, KeyCode::Backspace);
            }
        }
        type_text(&mut app, value);
        bare(&mut app, KeyCode::Enter);
        assert!(app.projects.editor.as_ref().unwrap().text.is_none());
    }
    // Invalid typed values stay in the input and can be corrected or cancelled.
    goto(&mut app, "agents.stuckTimeout");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "wrong");
    bare(&mut app, KeyCode::Enter);
    let editor = app.projects.editor.as_ref().unwrap();
    assert!(editor.text.is_some());
    assert!(editor.notice.is_some());
    bare(&mut app, KeyCode::Esc);
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(
        app.projects.editor.as_ref().unwrap().save_offered(),
        "{:?}",
        app.projects.editor.as_ref().unwrap().issues
    );
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    let saved: serde_json::Value = serde_json::from_str(&config_bytes(&app, billing)).unwrap();
    assert_eq!(saved["runtime"]["dockerfile"], dockerfile.as_str());
    assert_eq!(
        saved["agents"]["yolo"]["disallowedTools"],
        serde_json::json!(["Write", "Edit"])
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn details_keep_rows_stable_and_scroll_focus_with_visible_edit_controls() {
    use crate::data::project::{BindingMountScope, CandidateRepo};
    let s = case!("details_keep_rows_stable_and_scroll_focus_with_visible_edit_controls");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project details");
    // Many bindings and long paths must not make focus change row heights.
    for index in 0..12 {
        app.projects
            .editor
            .as_mut()
            .unwrap()
            .draft
            .metadata
            .repos
            .push(CandidateRepo::New {
                repo: RepoDraftWire {
                    source: RepoDraftSourceWire::Local {
                        path: s.work().join(format!(
                            "long-directory-name/another-directory/repository-{index}"
                        )),
                    },
                    slug: Some(format!("repository-{index}")),
                    mount_scope: Some(BindingMountScope::Directory),
                },
            });
    }
    let before = draw(&mut app, 120, 40);
    // Use the list-only badge: "Project name" also occurs in the inspector's title.
    let primary_position = |screen: &str| {
        screen
            .find("[PRIMARY]")
            .map(|offset| screen[..offset].chars().count() / 120)
    };
    let primary_y = primary_position(&before).unwrap();
    bare(&mut app, KeyCode::Down);
    let focused = draw(&mut app, 120, 40);
    assert_eq!(primary_position(&focused), Some(primary_y));
    assert!(focused.contains("[PRIMARY]"));
    assert!(focused.contains("[NEW]"));
    assert!(focused.contains("repository settings"));
    bare(&mut app, KeyCode::PageDown);
    draw(&mut app, 120, 40);
    bare(&mut app, KeyCode::PageDown);
    let scrolled = draw(&mut app, 120, 40);
    let offset = app.projects.editor.as_ref().unwrap().details.offset.get();
    assert!(offset > 0);
    assert!(scrolled.contains("repository-9"), "{scrolled}");
    bare(&mut app, KeyCode::Up);
    draw(&mut app, 120, 40);
    assert_eq!(
        app.projects.editor.as_ref().unwrap().details.offset.get(),
        offset
    );
    bare(&mut app, KeyCode::Enter);
    for (width, height) in [(120, 40), (60, 24)] {
        let frame = draw(&mut app, width, height);
        assert!(
            frame.contains("Remove from project"),
            "{width}x{height}:\n{frame}"
        );
        assert!(frame.contains("[Enter] apply"), "{frame}");
    }
    bare(&mut app, KeyCode::Esc);
    bare(&mut app, KeyCode::Home);
    draw(&mut app, 120, 40);
    assert_eq!(
        app.projects.editor.as_ref().unwrap().details.offset.get(),
        0
    );
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, " edited");
    for (width, height) in [(120, 40), (60, 24), (40, 8)] {
        let frame = draw(&mut app, width, height);
        assert!(
            frame.contains("Billing edited"),
            "{width}x{height}:\n{frame}"
        );
    }
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::End);
    let frame = draw(&mut app, 120, 40);
    assert!(frame.contains("change source"));
    assert!(frame.contains("Unsaved changes"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn repository_menu_stages_scope_without_writing_until_save() {
    let s = case!("repository_menu_stages_scope_without_writing_until_save");
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "Billing").init();
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let before = config_bytes(&app, billing);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project details");
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Enter);
    assert_eq!(app.projects.editor.as_ref().unwrap().repository, Some(0));
    assert!(draw(&mut app, 120, 40).contains("Remove from project"));
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.editor.as_ref().unwrap().dirty());
    assert_eq!(config_bytes(&app, billing), before);
    bare(&mut app, KeyCode::Esc);
    assert_eq!(
        app.projects.editor.as_ref().unwrap().screen,
        Screen::Details
    );
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(
        app.projects.editor.as_ref().unwrap().save_offered(),
        "{:?}",
        app.projects.editor.as_ref().unwrap().issues
    );
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    assert_ne!(config_bytes(&app, billing), before);
    drop(app);
    drop(backend);
    drop(repo);
    s.finish();
}

#[tokio::test]
async fn settings_remain_editable_while_setup_is_busy_and_save_after_it_closes() {
    let s = case!("settings_remain_editable_while_setup_is_busy_and_save_after_it_closes");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let env = app.active_tab().session.env().clone();
    let store = crate::data::project::ProjectLeaseStore::from_env(&env).unwrap();
    let writer = store.acquire_writable_setup(billing).unwrap();
    open_editor(&mut app, billing);
    stage_agent(&mut app, "codex");
    assert!(app.projects.editor.as_ref().unwrap().draft.config.iter().any(|change|
        matches!(change, CandidateConfigChange::Set { key, value } if key == "agents.default" && value == "codex")));
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(!app.projects.editor.as_ref().unwrap().save_offered());
    drop(writer);
    bare(&mut app, KeyCode::Char('v'));
    settled(&mut app);
    assert!(app.projects.editor.as_ref().unwrap().save_offered());
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(config_bytes(&app, billing).contains("codex"));
    drop(app);
    drop(backend);
    s.finish();
}

mod settings;
