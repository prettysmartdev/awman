//! What each editor screen shows, at ordinary, narrow and tiny sizes.
use super::*;
use crate::frontend::tui::dialogs::squad_task_editor::tests::{
    existing_view, go, new_view, press, type_text,
};
use crossterm::event::KeyCode;
use ratatui::{backend::TestBackend, Terminal};

fn screen(editor: &SquadTaskEditor, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| render(editor, frame.area(), frame))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
            row.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The screen without borders, padding and wrapping.
fn joined(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !"│─┌┐└┘╭╮╰╯".contains(*ch))
        .collect()
}

#[test]
fn the_overview_names_every_section_and_its_changes() {
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(0));
    press(&mut editor, KeyCode::Char('d'));
    press(&mut editor, KeyCode::Esc);
    let text = screen(&editor, 120, 36);
    for section in &SECTIONS {
        assert!(text.contains(section_title(section)), "{text}");
    }
    assert!(text.contains("2 overlays  [changed]"), "{text}");
}

#[test]
fn new_task_overview_tracks_missing_inputs_before_review() {
    let mut editor = SquadTaskEditor::new(new_view());
    let text = screen(&editor, 120, 36);
    assert!(
        text.contains("Missing name, description  [required]"),
        "{text}"
    );
    assert_eq!(text.matches("[optional]").count(), 4, "{text}");
    assert!(screen(&editor, 44, 20).contains("[required]"));

    go(&mut editor, TaskEditorSection::Details, Row::Name);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "nightly");
    press(&mut editor, KeyCode::Enter);
    press(&mut editor, KeyCode::Esc);
    let text = screen(&editor, 120, 36);
    assert!(text.contains("Missing description  [required]"), "{text}");

    editor.draft.description = Change::Set("Check the build".into());
    let text = screen(&editor, 120, 36);
    assert!(
        !text.contains("[required]") && !text.contains("ready to save"),
        "{text}"
    );
    editor.draft.interval = Change::Set(String::new());
    editor.draft.description = Change::Set("  \n".into());
    let text = screen(&editor, 120, 36);
    assert!(
        text.contains("Missing description, interval  [required]"),
        "{text}"
    );
}

#[test]
fn an_override_shows_apart_from_its_inherited_value() {
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Agents, Row::Agent);
    let text = screen(&editor, 120, 36);
    for expected in [
        "Own: claude",
        "Inherited: default-model",
        "This task's own value",
        "Inherited value, used when cleared",
        "From global configuration",
        "[u] use inherited",
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }
}

#[test]
fn inherited_values_identify_the_context_of_unsaved_changes() {
    let mut view = new_view();
    view.draft.create.as_mut().unwrap().workspace = TaskWorkspace::Custom("/repo".into());
    let mut editor = SquadTaskEditor::new(view);
    go(&mut editor, TaskEditorSection::Agents, Row::PoolMode);
    let text = screen(&editor, 120, 36);
    assert!(
        text.contains("The defaults shown are daemon-wide."),
        "{text}"
    );

    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Agents, Row::Agent);
    press(&mut editor, KeyCode::Char('u'));
    press(&mut editor, KeyCode::Down);
    let text = screen(&editor, 120, 36);
    assert!(
        text.contains("The inherited model shown is the opening value."),
        "{text}"
    );
}

#[test]
fn a_read_only_path_is_whole_with_its_reason() {
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Workspace, Row::Workspace);
    for (width, height) in [(120, 36), (44, 24)] {
        let text = screen(&editor, width, height);
        assert!(
            joined(&text).contains("Capturedwhenthetaskwascreated."),
            "{text}"
        );
    }
    let text = screen(&editor, 120, 36);
    assert!(text.contains("[read-only]"), "{text}");
}

#[test]
fn a_long_description_scrolls_in_the_inspector_with_stable_rows() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    press(&mut editor, KeyCode::Enter);
    for line in 0..60 {
        type_text(&mut editor, &format!("line {line} π 日本\n"));
    }
    editor.key(crossterm::event::KeyEvent::new(
        KeyCode::Char('s'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    let first = screen(&editor, 120, 36);
    assert!(first.contains("line 1 "), "{first}");
    assert!(!first.contains("line 59"));
    let interval = |text: &str| text.lines().position(|line| line.contains("Interval"));
    let row = interval(&first);
    for _ in 0..10 {
        editor.key(crossterm::event::KeyEvent::new(
            KeyCode::PageDown,
            crossterm::event::KeyModifiers::ALT,
        ));
        screen(&editor, 120, 36);
    }
    let last = screen(&editor, 120, 36);
    assert!(last.contains("line 59"), "{last}");
    assert_eq!(interval(&last), row, "rows moved");

    // Back out, visit another section, and return to the same row and viewport.
    press(&mut editor, KeyCode::Esc);
    press(&mut editor, KeyCode::Down);
    press(&mut editor, KeyCode::Enter);
    screen(&editor, 120, 36);
    press(&mut editor, KeyCode::Esc);
    press(&mut editor, KeyCode::Up);
    press(&mut editor, KeyCode::Enter);
    assert!(screen(&editor, 120, 36).contains("line 59"));
}

#[test]
fn clearing_overlays_marks_the_section_and_the_unchecked_review() {
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(0));
    for _ in 0..3 {
        press(&mut editor, KeyCode::Char('d'));
    }
    press(&mut editor, KeyCode::Esc);
    let text = screen(&editor, 120, 36);
    assert!(text.contains("no overlays  [changed]"), "{text}");
    editor.open(TaskEditorSection::Review);
    let text = screen(&editor, 120, 36);
    assert!(
        text.contains("Overlays:") && text.contains("(none)"),
        "{text}"
    );
}

#[test]
fn a_narrow_section_restores_its_scrolled_inspector() {
    let mut view = existing_view();
    view.baseline.description = (0..60).map(|n| format!("Line {n}\n")).collect();
    let mut editor = SquadTaskEditor::new(view);
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    screen(&editor, 44, 16);
    for _ in 0..8 {
        editor.key(crossterm::event::KeyEvent::new(
            KeyCode::PageDown,
            crossterm::event::KeyModifiers::ALT,
        ));
        screen(&editor, 44, 16);
    }
    let last = screen(&editor, 44, 16);
    assert!(last.contains("Line ") && !last.contains("Line 0"), "{last}");
    press(&mut editor, KeyCode::Esc);
    press(&mut editor, KeyCode::Down);
    press(&mut editor, KeyCode::Enter);
    screen(&editor, 44, 16);
    press(&mut editor, KeyCode::Esc);
    press(&mut editor, KeyCode::Up);
    press(&mut editor, KeyCode::Enter);
    assert_eq!(screen(&editor, 44, 16), last);
}

#[test]
fn resizing_while_typing_keeps_the_text_and_every_size_draws() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "first 日本語\nsecond");
    for (width, height) in [
        (120, 36),
        (40, 12),
        (20, 6),
        (9, 4),
        (3, 2),
        (1, 1),
        (100, 30),
    ] {
        screen(&editor, width, height);
    }
    type_text(&mut editor, "!");
    assert!(screen(&editor, 40, 12).contains("second!"));
    assert!(screen(&editor, 20, 6).contains("second!"));

    let mut name = SquadTaskEditor::new(new_view());
    go(&mut name, TaskEditorSection::Details, Row::Name);
    press(&mut name, KeyCode::Enter);
    type_text(&mut name, "nightly");
    assert!(screen(&name, 20, 6).contains("nightly"));

    // The same for every screen of the editor.
    let mut editor = SquadTaskEditor::new(existing_view());
    for section in SECTIONS {
        editor.open(section);
        for (width, height) in [(120, 36), (50, 14), (20, 6), (5, 3), (1, 1)] {
            screen(&editor, width, height);
        }
    }
}

#[test]
fn a_narrow_section_keeps_the_selected_row_in_view() {
    let mut view = existing_view();
    view.baseline.overlays = (0..40).map(|i| format!("env(VAR_{i})")).collect();
    let mut editor = SquadTaskEditor::new(view);
    go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(35));
    let text = screen(&editor, 44, 16);
    assert!(text.contains("› Overlay 36"), "{text}");
    assert!(!text.contains("Overlay 1:"), "{text}");
}

#[test]
fn the_review_lists_problems_changes_and_offers_one_save() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Details, Row::Name);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "nightly");
    press(&mut editor, KeyCode::Enter);
    press(&mut editor, KeyCode::Char('r'));
    let waiting = screen(&editor, 120, 36);
    assert!(waiting.contains("Working…"), "{waiting}");
    let mut view = new_view();
    view.draft = editor.draft.clone();
    let mut preview = TaskEditorPreview {
        ok: false,
        current_revision: None,
        issues: vec![TaskEditorIssue {
            code: TaskEditorIssueCode::Required,
            field: TaskEditorField::Description,
            message: "Describe the task".into(),
        }],
        changes: vec![TaskPendingChange {
            field: TaskEditorField::Name,
            label: "Name".into(),
            from: None,
            to: Some("nightly".into()),
        }],
        required_approvals: vec![],
        workspace: None,
        refreshed_baseline: None,
    };
    view.issues = preview.issues.clone();
    view.preview = Some(preview.clone());
    editor.apply_view(view.clone());
    let refused = screen(&editor, 120, 36);
    assert!(
        refused.contains("Description: Describe the task"),
        "{refused}"
    );
    assert!(refused.contains("nightly"));
    assert!(!refused.contains("save it"), "{refused}");

    press(&mut editor, KeyCode::Char('r'));
    preview.ok = true;
    preview.issues.clear();
    view.issues.clear();
    view.preview = Some(preview);
    editor.apply_view(view);
    let ready = screen(&editor, 120, 36);
    assert!(ready.contains("[Enter/s] save"), "{ready}");
}

#[test]
fn an_unknown_or_refused_save_never_reads_as_success() {
    let mut view = existing_view();
    view.draft.interval = Change::Set("2h".into());
    for (state, expected) in [
        (
            TaskEditorState::Uncertain {
                message: "timed out\u{1b}[2J".into(),
            },
            "result of the save is unknown",
        ),
        (TaskEditorState::Stale, "changed elsewhere"),
        (TaskEditorState::Deleted, "removed elsewhere"),
    ] {
        view.state = state;
        let mut editor = SquadTaskEditor::new(view.clone());
        for section in [
            None,
            Some(TaskEditorSection::Review),
            Some(TaskEditorSection::Details),
        ] {
            if let Some(section) = section {
                editor.open(section);
            }
            let text = screen(&editor, 120, 36);
            assert!(joined(&text).contains(&joined(expected)), "{text}");
            assert!(!text.contains("] save"), "{text}");
            if editor.locked().is_some() {
                assert!(!text.contains("check the draft before saving"), "{text}");
            }
            assert!(!text.contains('\u{1b}'));
        }
    }
}
