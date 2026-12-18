//! The same terminal events drive local trait methods and relayed dialogs.
use crossterm::event::KeyCode;
use tokio_util::sync::CancellationToken;

use super::interactive_cli;
use crate::command::commands::workflow_prerequisites::{
    NamingReviewFrontend, PrerequisiteReportNext, WorkflowPrerequisiteFrontend,
};
use crate::command::dispatch::CliRelayFrontend;
use crate::command::error::CommandError;
use crate::command::prompts;
use crate::data::config::workflows::UnresolvedMode;
use crate::data::dialog::{DialogRequest, DialogResponse, ReviewBody, ReviewRequest};
use crate::data::naming_review::*;
use crate::data::workflow_prerequisites::*;
use crate::frontend::cli::command_frontend::CliFrontend;
use crate::frontend::cli::per_command::helpers::script::{ctrl, key, line, ScriptedKeys};

fn request() -> NamingEditorRequest {
    let field = |value: &str| NamingField {
        value: value.into(),
        origin: NamingFieldOrigin::Generated,
        editable: true,
        note: None,
        warning: None,
        error: None,
        suggestion: None,
    };
    let review = NamingReview {
        rows: ["web", "api"]
            .into_iter()
            .enumerate()
            .map(|(index, repository)| NamingReviewRow {
                id: NamingRowId(format!("binding-{index}")),
                repository: repository.into(),
                is_primary: index == 0,
                branch: field("awman/172-readable"),
                worktree: field("172-readable"),
                parent: format!("/worktrees/{repository}-id"),
                destination: format!("/worktrees/{repository}-id/172-readable"),
            })
            .collect(),
        editable: true,
        has_errors: false,
    };
    prompts::naming_editor(&review, NamingEditorCursor::default())
}

fn report(naming: NamingReview) -> WorkflowPrerequisiteReport {
    WorkflowPrerequisiteReport {
        phase: PrerequisitePhase::Start,
        origin: PrerequisiteOrigin::Static,
        checks: vec![],
        advisories: vec![],
        notes: vec![],
        naming: Some(naming),
    }
}

fn next() -> PrerequisiteReportNext {
    PrerequisiteReportNext::Questions {
        unresolved: UnresolvedMode::Warn,
    }
}

fn review_wire(report: &WorkflowPrerequisiteReport, next: PrerequisiteReportNext) -> DialogRequest {
    let prompt = prompts::prerequisite_report(report, next);
    DialogRequest::Review(
        ReviewRequest::new(
            prompt.title.clone(),
            String::new(),
            prompt
                .choices
                .iter()
                .map(|c| (c.key, c.label.clone()))
                .collect(),
            vec![],
            prompts::dismiss_label(&prompt),
        )
        .with_body(ReviewBody::Prerequisites(report.clone()))
        .with_note(prompt.body),
    )
}

fn edit(
    cli: &mut CliFrontend,
    request: &NamingEditorRequest,
    relay: bool,
) -> Result<NamingEditorAction, CommandError> {
    if relay {
        match cli.relay_dialog(
            DialogRequest::NamingEditor(request.clone()),
            &CancellationToken::new(),
        ) {
            DialogResponse::NamingEditor(action) => Ok(action),
            DialogResponse::Interrupted => Err(CommandError::Aborted),
            response => panic!("unexpected response {response:?}"),
        }
    } else {
        WorkflowPrerequisiteFrontend::edit_checkout_names(cli, request)
    }
}

#[test]
fn naming_review_accepts_all_repositories_without_opening_editor() {
    let report = report(request().review);
    let rendered = report.render_lines().join("\n");
    for expected in [
        "web (primary)",
        "api",
        "awman/172-readable",
        "172-readable",
        "Branch and worktree names",
    ] {
        assert!(rendered.contains(expected), "{rendered}");
    }
    assert_eq!(rendered.matches("Branch and worktree names").count(), 1);
    let mut cli = interactive_cli();
    let _keys = ScriptedKeys::install([key(KeyCode::Enter)]);
    assert_eq!(
        cli.show_workflow_prerequisites(&report, next()).unwrap(),
        PrerequisiteReviewDecision::Continue
    );
    assert!(cli.naming_editor.is_none());
    let _keys = ScriptedKeys::install([key(KeyCode::Enter)]);
    assert_eq!(
        cli.relay_dialog(review_wire(&report, next()), &CancellationToken::new()),
        DialogResponse::Char('\n')
    );
    let _keys = ScriptedKeys::install([key(KeyCode::Char('n'))]);
    assert_eq!(
        cli.show_workflow_prerequisites(&report, next()).unwrap(),
        PrerequisiteReviewDecision::EditNames
    );
    let _keys = ScriptedKeys::install([key(KeyCode::Char('n'))]);
    assert_eq!(
        cli.relay_dialog(review_wire(&report, next()), &CancellationToken::new()),
        DialogResponse::Char('n')
    );
    // Decided/CheckOnly also wait for their actual acknowledgement key.
    for next in [
        PrerequisiteReportNext::Decided,
        PrerequisiteReportNext::CheckOnly,
    ] {
        let _keys = ScriptedKeys::install([ctrl('c')]);
        assert!(matches!(
            cli.show_workflow_prerequisites(&report, next),
            Err(CommandError::Aborted)
        ));
        let _keys = ScriptedKeys::install([key(KeyCode::Char('c'))]);
        assert_eq!(
            cli.show_workflow_prerequisites(&report, next).unwrap(),
            PrerequisiteReviewDecision::Continue
        );
    }
}

#[test]
fn naming_editor_local_and_relay_edit_only_secondary_worktree_with_real_prefill() {
    for relay in [false, true] {
        let mut cli = interactive_cli();
        let mut request = request();
        let unchanged = request.review.clone();
        let _keys = ScriptedKeys::install([
            key(KeyCode::Down),
            key(KeyCode::Down),
            key(KeyCode::Down),
            key(KeyCode::Enter),
            key(KeyCode::Home),
            key(KeyCode::Right),
            key(KeyCode::Delete),
            key(KeyCode::Char('8')),
            key(KeyCode::End),
            key(KeyCode::Char('界')),
            key(KeyCode::Left),
            key(KeyCode::Right),
            key(KeyCode::Backspace),
            key(KeyCode::Char('x')),
            key(KeyCode::Enter),
        ]);
        let action = edit(&mut cli, &request, relay).unwrap();
        let NamingEditorAction::Commit {
            edit: committed,
            cursor,
        } = action
        else {
            panic!("expected commit")
        };
        assert_eq!(
            committed,
            NamingEdit {
                row: request.review.rows[1].id.clone(),
                field: NamingFieldKind::Worktree,
                value: "182-readablex".into()
            }
        );
        assert_eq!(cursor.row, 1);
        assert_eq!(cursor.field, NamingFieldKind::Worktree);
        assert_eq!(
            request.review, unchanged,
            "frontend never mutates the draft"
        );
        let screen = std::ptr::from_ref(cli.naming_editor.as_ref().unwrap());
        request.cursor = cursor.clone();
        request.review.rows[1].worktree.value = committed.value;
        let _keys = ScriptedKeys::install([
            key(KeyCode::Enter),
            ctrl('u'),
            key(KeyCode::Char('z')),
            key(KeyCode::Esc),
            key(KeyCode::Char('d')),
        ]);
        assert_eq!(
            edit(&mut cli, &request, relay).unwrap(),
            NamingEditorAction::Done {
                cursor: cursor.clone()
            }
        );
        assert!(cli.naming_editor.is_none(), "Done restores terminal");
        assert!(!screen.is_null());
        let _keys = ScriptedKeys::install([key(KeyCode::Enter), key(KeyCode::Enter)]);
        let NamingEditorAction::Commit {
            edit: committed,
            cursor: restored,
        } = edit(&mut cli, &request, relay).unwrap()
        else {
            panic!("expected commit")
        };
        assert_eq!(restored, cursor);
        assert_eq!(
            committed.value, "182-readablex",
            "Esc discarded only the in-progress edit; reopen restores committed value"
        );
    }
}

#[test]
fn naming_editor_invalid_commit_inline_error_then_correction_has_relay_parity() {
    for relay in [false, true] {
        let mut cli = interactive_cli();
        let mut request = request();
        request.cursor.row = 1;
        request.cursor.field = NamingFieldKind::Worktree;
        let _keys = ScriptedKeys::install(
            [key(KeyCode::Enter), ctrl('u')]
                .into_iter()
                .chain(line("../bad")),
        );
        let NamingEditorAction::Commit {
            edit: committed,
            cursor,
        } = edit(&mut cli, &request, relay).unwrap()
        else {
            panic!("expected commit")
        };
        assert_eq!(
            committed.value, "../bad",
            "no frontend validation or rewriting"
        );
        let screen = std::ptr::from_ref(cli.naming_editor.as_ref().unwrap());
        request.cursor = cursor;
        // Layer 2 reissues the complete draft with its diagnostic/alternative.
        let field = &mut request.review.rows[1].worktree;
        field.value = committed.value;
        field.error = Some("api worktree must be one folder name".into());
        field.suggestion = Some("172-readable-2".into());
        request.review.has_errors = true;
        let _keys = ScriptedKeys::install([
            key(KeyCode::Enter),
            key(KeyCode::End),
            key(KeyCode::Backspace),
            key(KeyCode::Char('3')),
            key(KeyCode::Enter),
        ]);
        let NamingEditorAction::Commit {
            edit: correction, ..
        } = edit(&mut cli, &request, relay).unwrap()
        else {
            panic!("expected correction")
        };
        assert_eq!(
            correction.value, "172-readable-3",
            "alternative is prefilled only when editing"
        );
        let reopened = cli.naming_editor.as_ref().unwrap();
        assert_eq!(
            screen,
            std::ptr::from_ref(reopened),
            "reissue updates the same screen"
        );
        let shown = reopened.snapshot.join("\n");
        assert!(
            shown.contains("error: api worktree must be one folder name"),
            "{shown}"
        );
        assert!(shown.contains("available: 172-readable-2"), "{shown}");
    }
}

#[test]
fn naming_editor_cancellation_and_dropped_relay_never_accept() {
    for relay in [false, true] {
        for events in [
            vec![ctrl('c')],
            vec![key(KeyCode::Enter), ctrl('c')],
            vec![ctrl('d')],
            vec![],
        ] {
            let mut cli = interactive_cli();
            let _keys = ScriptedKeys::install(events);
            assert!(edit(&mut cli, &request(), relay).is_err());
            assert!(cli.naming_editor.is_none());
        }
        let mut cli = interactive_cli();
        let _keys = ScriptedKeys::install([key(KeyCode::Esc)]);
        assert!(matches!(
            edit(&mut cli, &request(), relay).unwrap(),
            NamingEditorAction::Done { .. }
        ));
    }
    let mut cli = interactive_cli();
    let token = CancellationToken::new();
    token.cancel();
    let _keys = ScriptedKeys::install([key(KeyCode::Enter)]);
    assert_eq!(
        cli.relay_dialog(review_wire(&report(request().review), next()), &token),
        DialogResponse::Interrupted
    );
    let _keys = ScriptedKeys::install([key(KeyCode::Enter)]);
    assert_eq!(
        cli.relay_dialog(DialogRequest::NamingEditor(request()), &token),
        DialogResponse::Interrupted
    );
    for events in [vec![ctrl('c')], vec![ctrl('d')], vec![]] {
        let _keys = ScriptedKeys::install(events);
        assert_eq!(
            cli.relay_dialog(
                review_wire(&report(request().review), next()),
                &CancellationToken::new()
            ),
            DialogResponse::Interrupted
        );
    }
}

#[test]
fn naming_read_only_fields_and_standalone_review_follow_the_same_contract() {
    let mut cli = interactive_cli();
    let mut request = request();
    request.review.rows[0].branch.editable = false;
    request.review.rows[0].branch.note = Some("given with --branch".into());
    let _keys = ScriptedKeys::install([
        key(KeyCode::Enter),
        key(KeyCode::Down),
        key(KeyCode::Enter),
        key(KeyCode::Enter),
    ]);
    let NamingEditorAction::Commit {
        edit: committed, ..
    } = NamingReviewFrontend::edit_checkout_names(&mut cli, &request).unwrap()
    else {
        panic!("expected editable worktree")
    };
    assert_eq!(committed.field, NamingFieldKind::Worktree);
    assert_eq!(committed.value, "172-readable");
    let shown = cli.naming_editor.as_ref().unwrap().snapshot.join("\n");
    assert!(shown.contains("[read-only]"));
    assert!(shown.contains("given with --branch"));
    let _keys = ScriptedKeys::install([key(KeyCode::Esc)]);
    assert_eq!(
        cli.review_checkout_names(
            &request.review,
            &prompts::naming_review(&request.review, "Start the session")
        )
        .unwrap(),
        PrerequisiteReviewDecision::Cancel
    );
    assert!(cli.naming_editor.is_none());
}

#[test]
fn text_prompts_local_and_relay_share_prefill_cursor_and_default_resolution() {
    let mut cli = interactive_cli();
    let prompt = crate::data::prompt::TextPrompt::new("Name", "Choose a name", Some("abc".into()));
    for (events, expected) in [
        (vec![key(KeyCode::Enter)], Some("abc")),
        (
            vec![
                key(KeyCode::Home),
                key(KeyCode::Right),
                key(KeyCode::Delete),
                key(KeyCode::Char('界')),
                key(KeyCode::Enter),
            ],
            Some("a界c"),
        ),
        (vec![ctrl('u'), key(KeyCode::Enter)], Some("abc")),
        (vec![key(KeyCode::Esc)], None),
    ] {
        let _keys = ScriptedKeys::install(events.clone());
        assert_eq!(cli.ask_text_prompt(&prompt).unwrap().as_deref(), expected);
        let _keys = ScriptedKeys::install(events);
        assert_eq!(
            cli.relay_dialog(
                DialogRequest::TextInput {
                    title: prompt.title.clone(),
                    prompt: prompt.body.clone(),
                    default_text: prompt.default.clone()
                },
                &CancellationToken::new()
            ),
            expected
                .map(|text| DialogResponse::Text(text.into()))
                .unwrap_or(DialogResponse::Dismissed)
        );
    }
    let _keys = ScriptedKeys::install([ctrl('c')]);
    assert!(matches!(
        cli.ask_text_prompt(&prompt),
        Err(CommandError::Aborted)
    ));
}

#[test]
fn naming_commits_preserve_empty_and_whitespace_verbatim_for_layer_two() {
    for relay in [false, true] {
        for value in ["", "  exact choice  "] {
            let mut cli = interactive_cli();
            let request = request();
            let _keys = ScriptedKeys::install(
                [key(KeyCode::Enter), ctrl('u')]
                    .into_iter()
                    .chain(line(value)),
            );
            let NamingEditorAction::Commit {
                edit: committed, ..
            } = edit(&mut cli, &request, relay).unwrap()
            else {
                panic!("expected commit")
            };
            assert_eq!(committed.value, value);
        }
    }
}

#[test]
fn naming_review_local_and_relay_cancel_without_accepting_the_draft() {
    let report = report(request().review);
    let mut cli = interactive_cli();
    for (events, expected) in [
        (
            vec![key(KeyCode::Char('q'))],
            Some(PrerequisiteReviewDecision::Cancel),
        ),
        (
            vec![key(KeyCode::Esc)],
            Some(PrerequisiteReviewDecision::Cancel),
        ),
        (vec![ctrl('c')], None),
        (vec![ctrl('d')], None),
        (vec![], None),
    ] {
        let _keys = ScriptedKeys::install(events);
        let result = cli.show_workflow_prerequisites(&report, next());
        match expected {
            Some(expected) => assert_eq!(result.unwrap(), expected),
            None => assert!(matches!(result, Err(CommandError::Aborted))),
        }
    }
    for (events, response) in [
        (vec![key(KeyCode::Char('q'))], DialogResponse::Char('q')),
        (vec![key(KeyCode::Esc)], DialogResponse::Dismissed),
    ] {
        let _keys = ScriptedKeys::install(events);
        assert_eq!(
            cli.relay_dialog(review_wire(&report, next()), &CancellationToken::new()),
            response
        );
    }
}
