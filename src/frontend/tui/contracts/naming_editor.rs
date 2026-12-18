//! WI 0172: the prerequisite review's branch/worktree names and the unified
//! name editor, driven through the production `InstanceCommandFrontend`
//! adapter (which builds every dialog request and decodes every answer), the
//! real key handler and the real renderer. The test plays Layer 2's draft:
//! it applies each committed value and re-issues the editor with the echoed
//! cursor, exactly as `checkout_naming::run_naming_editor` does.
use super::*;
use crate::command::commands::workflow_prerequisites::{
    PrerequisiteReportNext, WorkflowPrerequisiteFrontend as _,
};
use crate::command::prompts::naming_editor;
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::data::naming_review::{
    NamingEditorAction, NamingEditorCursor, NamingField, NamingFieldKind, NamingFieldOrigin,
    NamingReview, NamingReviewRow, NamingRowId, PrerequisiteReviewDecision as Decision,
};
use crate::data::workflow_prerequisites::{
    PrerequisiteOrigin, PrerequisitePhase, WorkflowPrerequisiteReport,
};

const QUESTIONS: PrerequisiteReportNext = PrerequisiteReportNext::Questions {
    unresolved: crate::data::config::workflows::UnresolvedMode::Warn,
};

fn field(value: &str) -> NamingField {
    NamingField {
        value: value.into(),
        origin: NamingFieldOrigin::Generated,
        editable: true,
        note: None,
        warning: None,
        error: None,
        suggestion: None,
    }
}

fn row(index: usize) -> NamingReviewRow {
    let slug = format!("repo-{index}");
    NamingReviewRow {
        id: NamingRowId(format!("b-{index}")),
        repository: slug.clone(),
        is_primary: index == 1,
        branch: field("awman/ENG-42-fix-login-timeout"),
        worktree: field("ENG-42-fix-login-timeout"),
        parent: format!("/home/u/.awman/worktrees/{slug}-1a2b3c4d"),
        destination: format!("/home/u/.awman/worktrees/{slug}-1a2b3c4d/ENG-42-fix-login-timeout"),
    }
}

/// Six repositories: one explicit (read-only) branch and one warning, so the
/// list scrolls in an ordinary terminal.
fn draft() -> NamingReview {
    let mut rows: Vec<_> = (1..=6).map(row).collect();
    rows[2].worktree.warning = Some(
        "worktree folder already exists in repo-3; suggesting ENG-42-fix-login-timeout-2".into(),
    );
    rows[3].branch = NamingField {
        origin: NamingFieldOrigin::Explicit,
        editable: false,
        note: Some("given with --branch".into()),
        ..field("release/2.0")
    };
    NamingReview {
        rows,
        editable: true,
        has_errors: false,
    }
}

fn report(naming: &NamingReview) -> WorkflowPrerequisiteReport {
    WorkflowPrerequisiteReport {
        phase: PrerequisitePhase::Start,
        origin: PrerequisiteOrigin::Static,
        checks: vec![],
        advisories: vec![],
        notes: vec![],
        naming: Some(naming.clone()),
    }
}

/// Hand `request` to the App as its tab's next command question.
fn open(app: &mut App, request: DialogRequest) -> std::sync::mpsc::Receiver<DialogResponse> {
    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (response_tx, response_rx) = std::sync::mpsc::channel();
    app.tabs[0].dialog_request_rx = Some(request_rx);
    app.tabs[0].dialog_response_tx = Some(response_tx);
    request_tx.send(request).unwrap();
    app.poll_dialog_requests();
    response_rx
}

fn key(app: &mut App, code: KeyCode) {
    press(app, code, KeyModifiers::NONE);
}

fn typed(app: &mut App, text: &str) {
    for ch in text.chars() {
        key(app, KeyCode::Char(ch));
    }
}

fn editor(app: &App) -> &dialogs::NamingEditorState {
    match app.active_dialog.as_ref() {
        Some(Dialog::NamingEditor(state)) => state,
        _ => panic!("the name editor is not open"),
    }
}

/// The screen as running text: frame glyphs dropped, whitespace collapsed.
fn words(screen: &str) -> String {
    screen
        .replace(['│', '╭', '╮', '╰', '╯', '─'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// One Layer 2 question through the production adapter, answered by the
/// App. A failed assertion in `answer` is re-raised after the asking side
/// has been released, so it fails the test instead of hanging it.
fn round<T: Send>(
    app: &mut App,
    ask: impl FnOnce(
            &mut crate::command::instance::frontend::InstanceCommandFrontend,
        ) -> Result<T, crate::command::error::CommandError>
        + Send,
    answer: impl FnOnce(&mut App, DialogRequest) -> DialogResponse,
) -> Result<T, crate::command::error::CommandError> {
    let mut answer = Some(answer);
    let mut failure = None;
    let result = instance_answer(ask, |request| {
        let Some(answer) = answer.take() else {
            return DialogResponse::Interrupted;
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(app, request))) {
            Ok(response) => response,
            Err(panic) => {
                failure = Some(panic);
                DialogResponse::Interrupted
            }
        }
    });
    if let Some(panic) = failure {
        std::panic::resume_unwind(panic);
    }
    result
}

/// Apply a commit as Layer 2 does for a valid value.
fn apply(draft: &mut NamingReview, action: &NamingEditorAction) {
    let NamingEditorAction::Commit { edit, .. } = action else {
        panic!("expected a commit, got {action:?}");
    };
    let row = draft.rows.iter_mut().find(|r| r.id == edit.row).unwrap();
    let field = match edit.field {
        NamingFieldKind::Branch => &mut row.branch,
        NamingFieldKind::Worktree => &mut row.worktree,
    };
    field.value = edit.value.clone();
    field.origin = NamingFieldOrigin::Edited;
}

/// Open with `n`, scroll to a late repository, edit one branch and another
/// repository's worktree, return, reopen with the values and the cursor
/// kept, return again and proceed with Enter.
#[tokio::test]
async fn names_are_reviewed_edited_across_repositories_and_kept_on_reopen() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::naming_editor::names_are_reviewed_edited_across_repositories_and_kept_on_reopen",
    ));
    let mut app = app(&s);
    let mut draft = draft();

    // The review: every repository's names, always visible, and `n` right
    // under Enter.
    let decision = round(
        &mut app,
        |f| f.show_workflow_prerequisites(&report(&draft), QUESTIONS),
        |app, request| {
            let responses = open(app, request);
            let mut screen = String::new();
            // The block scrolls with the body; every repository shows up.
            for _ in 0..8 {
                screen.push_str(&draw_rows(app, 100, 40));
                key(app, KeyCode::PageDown);
            }
            assert!(screen.contains("Branch and worktree names"), "{screen}");
            for index in 1..=6 {
                assert!(screen.contains(&format!("repo-{index}")), "{screen}");
            }
            assert!(screen.contains("repo-1 (primary)"), "{screen}");
            assert!(
                screen.contains("release/2.0  (explicit: given with --branch)"),
                "{screen}"
            );
            assert!(screen.contains("! worktree folder already exists in repo-3"));
            let rows: Vec<String> = draw_rows(app, 100, 40)
                .lines()
                .map(str::to_string)
                .collect();
            let enter = rows.iter().position(|r| r.contains("[Enter] ")).unwrap();
            assert!(
                rows[enter + 1].contains("[n] Edit branch/worktree names"),
                "{rows:#?}"
            );
            // The note says it too (wrapped wherever the width puts it).
            assert!(
                words(&rows.join("\n")).contains("Press n to edit branch/worktree names"),
                "{rows:#?}"
            );
            key(app, KeyCode::Char('n'));
            responses.try_recv().unwrap()
        },
    );
    assert_eq!(decision.unwrap(), Decision::EditNames);

    // Round 1: scroll to the last repository and edit its branch.
    let mut cursor = NamingEditorCursor::default();
    let action = round(
        &mut app,
        |f| f.edit_checkout_names(&naming_editor(&draft, cursor.clone())),
        |app, request| {
            let responses = open(app, request);
            let first = draw_rows(app, 100, 30);
            assert!(first.contains("repo-1 (primary)"), "{first}");
            assert!(first.contains("[Enter] Edit field"), "{first}");
            for _ in 0..11 {
                key(app, KeyCode::Down);
                draw_rows(app, 100, 30);
            }
            key(app, KeyCode::Char('k'));
            let late = draw_rows(app, 100, 30);
            assert!(late.contains("repo-6  6/6"), "{late}");
            assert!(!late.contains("repo-1 (primary)"), "scrolled: {late}");
            assert!(late.contains("▲"), "{late}");
            assert_eq!(
                (editor(app).row, editor(app).field),
                (5, NamingFieldKind::Branch)
            );
            key(app, KeyCode::Enter);
            assert_eq!(
                editor(app).editor.as_ref().unwrap().text,
                "awman/ENG-42-fix-login-timeout",
                "prefilled with the value"
            );
            for _ in 0.."timeout".len() {
                key(app, KeyCode::Backspace);
            }
            typed(app, "retry");
            key(app, KeyCode::Enter);
            // Waiting for the next round: still on screen, answering nothing.
            assert!(editor(app).awaiting);
            assert!(!app.command_dialog_active);
            responses.try_recv().unwrap()
        },
    )
    .unwrap();
    match &action {
        NamingEditorAction::Commit { edit, cursor } => {
            assert_eq!(edit.row, NamingRowId("b-6".into()));
            assert_eq!(edit.field, NamingFieldKind::Branch);
            assert_eq!(edit.value, "awman/ENG-42-fix-login-retry");
            assert_eq!((cursor.row, cursor.field), (5, NamingFieldKind::Branch));
            assert!(cursor.scroll > 0, "{cursor:?}");
        }
        other => panic!("{other:?}"),
    }
    apply(&mut draft, &action);
    cursor = action.cursor().clone();

    // Round 2: the re-issued editor restores the cursor; edit another
    // repository's worktree.
    let action = round(
        &mut app,
        |f| f.edit_checkout_names(&naming_editor(&draft, cursor.clone())),
        |app, request| {
            let responses = open(app, request);
            let state = editor(app);
            assert_eq!(state.cursor(), cursor);
            assert!(!state.awaiting && state.editor.is_none());
            let screen = draw_rows(app, 100, 30);
            assert!(
                screen.contains("awman/ENG-42-fix-login-retry  (edited)"),
                "{screen}"
            );
            for _ in 0..7 {
                key(app, KeyCode::Up);
                draw_rows(app, 100, 30);
            }
            assert_eq!(
                (editor(app).row, editor(app).field),
                (1, NamingFieldKind::Worktree)
            );
            key(app, KeyCode::Enter);
            key(app, KeyCode::Home);
            for _ in 0.."ENG-42-".len() {
                key(app, KeyCode::Delete);
            }
            typed(app, "login-");
            key(app, KeyCode::End);
            typed(app, "-web");
            key(app, KeyCode::Enter);
            responses.try_recv().unwrap()
        },
    )
    .unwrap();
    match &action {
        NamingEditorAction::Commit { edit, .. } => {
            assert_eq!(edit.row, NamingRowId("b-2".into()));
            assert_eq!(edit.field, NamingFieldKind::Worktree);
            assert_eq!(edit.value, "login-fix-login-timeout-web");
        }
        other => panic!("{other:?}"),
    }
    apply(&mut draft, &action);
    cursor = action.cursor().clone();

    // Round 3: Done goes back to the review with the cursor left there.
    let action = round(
        &mut app,
        |f| f.edit_checkout_names(&naming_editor(&draft, cursor.clone())),
        |app, request| {
            let responses = open(app, request);
            draw_rows(app, 100, 30);
            key(app, KeyCode::Char('d'));
            assert!(app.active_dialog.is_none());
            responses.try_recv().unwrap()
        },
    )
    .unwrap();
    let NamingEditorAction::Done { cursor: left } = action else {
        panic!("{action:?}");
    };
    assert_eq!((left.row, left.field), (1, NamingFieldKind::Worktree));

    // The refreshed review shows both edits; `n` reopens the editor where
    // the user left it, with the edited values.
    let decision = round(
        &mut app,
        |f| f.show_workflow_prerequisites(&report(&draft), QUESTIONS),
        |app, request| {
            let responses = open(app, request);
            let mut screen = String::new();
            for _ in 0..8 {
                screen.push_str(&draw_rows(app, 100, 40));
                key(app, KeyCode::PageDown);
            }
            assert!(screen.contains("login-fix-login-timeout-web  (edited)"));
            assert!(screen.contains("awman/ENG-42-fix-login-retry  (edited)"));
            key(app, KeyCode::Char('n'));
            responses.try_recv().unwrap()
        },
    );
    assert_eq!(decision.unwrap(), Decision::EditNames);
    let action = round(
        &mut app,
        |f| f.edit_checkout_names(&naming_editor(&draft, left.clone())),
        |app, request| {
            let responses = open(app, request);
            assert_eq!(editor(app).cursor(), left);
            let screen = draw_rows(app, 100, 30);
            assert!(
                screen.contains("▸ Worktree  login-fix-login-timeout-web"),
                "{screen}"
            );
            key(app, KeyCode::Esc);
            responses.try_recv().unwrap()
        },
    )
    .unwrap();
    assert!(matches!(action, NamingEditorAction::Done { .. }));

    // Enter proceeds, accepting every displayed name.
    let decision = round(
        &mut app,
        |f| f.show_workflow_prerequisites(&report(&draft), QUESTIONS),
        |app, request| {
            let responses = open(app, request);
            draw_rows(app, 100, 40);
            key(app, KeyCode::Enter);
            responses.try_recv().unwrap()
        },
    );
    assert_eq!(decision.unwrap(), Decision::Continue);
    drop(app);
    s.finish();
}

/// Esc while editing discards the typed text and stays in the editor with
/// nothing sent; a read-only field shows its note and cannot be edited; a
/// field in conflict is prefilled with Layer 2's available alternative; and
/// Ctrl-C cancels the command.
#[tokio::test]
async fn field_edits_cancel_locally_and_read_only_fields_stay_read_only() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::naming_editor::field_edits_cancel_locally_and_read_only_fields_stay_read_only",
    ));
    let mut app = app(&s);
    let mut draft = draft();
    draft.rows[0].branch.error =
        Some("branch 'awman/ENG-42-fix-login-timeout' already exists in repo-1".into());
    draft.rows[0].branch.suggestion = Some("awman/ENG-42-fix-login-timeout-2".into());
    draft.has_errors = true;

    let interrupted = round(
        &mut app,
        |f| f.edit_checkout_names(&naming_editor(&draft, NamingEditorCursor::default())),
        |app, request| {
            let responses = open(app, request);
            let screen = draw_rows(app, 100, 30);
            assert!(screen.contains("✗ 1 name needs attention"), "{screen}");
            assert!(screen.contains("available: awman/ENG-42-fix-login-timeout-2"));

            // The conflict's alternative is the prefill, never applied
            // without the user's Enter.
            key(app, KeyCode::Enter);
            assert_eq!(
                editor(app).editor.as_ref().unwrap().text,
                "awman/ENG-42-fix-login-timeout-2"
            );
            typed(app, "zzz");
            assert!(draw_rows(app, 100, 30).contains("timeout-2zzz"));
            key(app, KeyCode::Esc);
            assert!(
                responses.try_recv().is_err(),
                "a field cancel sends nothing"
            );
            assert!(editor(app).editor.is_none());
            assert!(app.command_dialog_active);
            assert!(!draw_rows(app, 100, 30).contains("zzz"));

            // repo-4's explicit branch: selectable, inspectable, not editable.
            for _ in 0..6 {
                key(app, KeyCode::Char('j'));
            }
            key(app, KeyCode::Enter);
            assert!(editor(app).editor.is_none());
            let screen = draw_rows(app, 100, 30);
            assert!(
                screen.contains("repo-4 › Branch is read-only (given with --branch)"),
                "{screen}"
            );
            assert!(screen.contains("[Enter] (read-only)"), "{screen}");
            assert!(responses.try_recv().is_err());

            press(app, KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(app.active_dialog.is_none());
            responses.try_recv().unwrap()
        },
    );
    assert!(matches!(
        interrupted,
        Err(crate::command::error::CommandError::Aborted)
    ));
    drop(app);
    s.finish();
}

/// A narrow, short terminal keeps the selection, the key line and the
/// scroll position on screen; long values wrap instead of being cut.
#[tokio::test]
async fn the_editor_fits_a_narrow_short_terminal() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::naming_editor::the_editor_fits_a_narrow_short_terminal",
    ));
    let mut app = app(&s);
    let mut draft = draft();
    draft.rows.truncate(2);
    draft.rows[1].worktree.value = "ENG-42-fix-login-timeout-on-very-slow-networks".into();
    let _responses = open(
        &mut app,
        DialogRequest::NamingEditor(naming_editor(
            &draft,
            NamingEditorCursor {
                row: 1,
                field: NamingFieldKind::Worktree,
                scroll: 0,
                inspecting: false,
            },
        )),
    );
    let Some(dialog) = app.active_dialog.as_ref() else {
        panic!("no dialog");
    };
    let mut terminal = Terminal::new(TestBackend::new(44, 18)).unwrap();
    terminal
        .draw(|frame| render::render_dialog_only(dialog, frame))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..18)
        .map(|y| {
            row_text((0..44).map(|x| &buffer[(x, y)]))
                .trim_end()
                .to_string()
        })
        .collect();
    // The selected repository's heading and the key line stay on screen;
    // Layer 2's long hint line is the first thing given up.
    let expected = [
        "",
        " ╭ Edit branch and worktree names (2 rep… ╮",
        " │                                        │",
        " │             epo-1-1a2b3c4d/ENG-42-fix- │",
        " │             login-timeout              │",
        " │                                        │",
        " │ repo-2  2/2                            │",
        " │   Branch    awman/ENG-42-fix-login-tim │",
        " │             eout                       │",
        " │ ▸ Worktree  ENG-42-fix-login-timeout-o │",
        " │             n-very-slow-networks       │",
        " │ ▲▼ lines 8–15 of 20 · PgUp/PgDn        │",
        " │ [Enter] Edit field [d] Done [Esc] Back │",
        " │   to review                            │",
        " │ repo-2 › Worktree                      │",
        " │                                        │",
        " ╰────────────────────────────────────────╯",
        "",
    ];
    assert_eq!(rows, expected, "\n{}", rows.join("\n"));

    // Even smaller: the key line survives, optional rows go first.
    let mut terminal = Terminal::new(TestBackend::new(30, 11)).unwrap();
    terminal
        .draw(|frame| render::render_dialog_only(dialog, frame))
        .unwrap();
    let screen = draw_rows_of(terminal.backend().buffer(), 30, 11);
    assert!(screen.contains("▸ Worktree"), "{screen}");
    assert!(screen.contains("[Enter] Edit"), "{screen}");
    drop(app);
    s.finish();
}

fn draw_rows_of(buffer: &ratatui::buffer::Buffer, width: u16, height: u16) -> String {
    (0..height)
        .map(|y| row_text((0..width).map(|x| &buffer[(x, y)])))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A committed field leaves the editor drawn while Layer 2 probes Git. The
/// command still owns that modal, and Ctrl-C must work before the next request.
#[tokio::test]
async fn ctrl_c_cancels_a_field_commit_awaiting_validation() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::naming_editor::ctrl_c_cancels_a_field_commit_awaiting_validation",
    ));
    let mut app = app(&s);
    let responses = open(
        &mut app,
        DialogRequest::NamingEditor(naming_editor(&draft(), NamingEditorCursor::default())),
    );
    key(&mut app, KeyCode::Enter);
    typed(&mut app, "-edited");
    key(&mut app, KeyCode::Enter);
    assert!(matches!(
        responses.try_recv().unwrap(),
        DialogResponse::NamingEditor(NamingEditorAction::Commit { .. })
    ));
    assert!(editor(&app).awaiting);
    assert!(!app.command_dialog_active);
    let cancel = app.active_tab().shared.command_cancel.clone();
    assert!(!cancel.is_cancelled());
    press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(cancel.is_cancelled());
    assert!(app.active_dialog.is_none());
    assert!(
        responses.try_recv().is_err(),
        "the commit was already answered"
    );
    drop(app);
    s.finish();
}

#[tokio::test]
async fn reopening_restores_a_paged_inspection_viewport() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::naming_editor::reopening_restores_a_paged_inspection_viewport",
    ));
    let mut app = app(&s);
    let draft = draft();
    let responses = open(
        &mut app,
        DialogRequest::NamingEditor(naming_editor(&draft, NamingEditorCursor::default())),
    );
    draw_rows(&mut app, 80, 24);
    key(&mut app, KeyCode::PageDown);
    draw_rows(&mut app, 80, 24);
    key(&mut app, KeyCode::Char('d'));
    let DialogResponse::NamingEditor(NamingEditorAction::Done { cursor }) =
        responses.try_recv().unwrap()
    else {
        panic!("Done returns the viewport to the review");
    };
    assert!(cursor.inspecting && cursor.scroll > 0);
    let _responses = open(
        &mut app,
        DialogRequest::NamingEditor(naming_editor(&draft, cursor.clone())),
    );
    draw_rows(&mut app, 80, 24);
    assert_eq!(editor(&app).cursor(), cursor);
    key(&mut app, KeyCode::Down);
    draw_rows(&mut app, 80, 24);
    assert!(!editor(&app).inspecting);
    assert!(
        editor(&app).scroll.get() < cursor.scroll,
        "navigation reveals the selected field"
    );
    drop(app);
    s.finish();
}
