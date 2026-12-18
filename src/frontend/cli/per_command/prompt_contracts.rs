//! A local CLI question is answered only by what the person typed: Ctrl-C
//! aborts it (exit 130), Esc gives its dismissal answer, and a key gives the
//! choice Layer 2 bound to it. Driven through the real frontend methods with
//! the input seam's scripted keys in place of the terminal.

use crossterm::event::KeyCode;

use crate::command::commands::worktree_lifecycle::{
    PreWorktreeDecision, WorktreeLifecycleFrontend,
};
use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::command::dispatch::CommandFrontend;
use crate::command::error::CommandError;
use crate::data::worker::queue::CheckoutChoice;
use crate::engine::init::frontend::DockerfileSetupChoice;
use crate::frontend::cli::command_frontend::CliFrontend;

use super::helpers::script::{ctrl, key, line, ScriptedKeys};

/// An interactive CLI frontend (as on a terminal).
pub(crate) fn interactive_cli() -> CliFrontend {
    let matches = CommandCatalogue::get()
        .build_clap_command()
        .try_get_matches_from(["awman", "ready"])
        .unwrap();
    let mut frontend = CliFrontend::new(matches);
    frontend.non_interactive = false;
    frontend
}

#[test]
fn ctrl_c_at_a_local_choice_aborts_and_esc_answers_the_dismissal() {
    let cli = interactive_cli();
    let prompt = crate::command::prompts::dockerfile_setup();
    let keys = ScriptedKeys::install([ctrl('c')]);
    assert!(
        matches!(cli.pick_from_prompt(&prompt), Err(CommandError::Aborted)),
        "Ctrl-C must not create Dockerfile.dev"
    );
    assert!(keys.token().is_cancelled());
    let _keys = ScriptedKeys::install([key(KeyCode::Esc)]);
    assert_eq!(
        cli.pick_from_prompt(&prompt).unwrap(),
        DockerfileSetupChoice::Skip,
        "walking away writes no Dockerfile"
    );
    let _keys = ScriptedKeys::install(line("2"));
    assert_eq!(
        cli.pick_from_prompt(&prompt).unwrap(),
        DockerfileSetupChoice::UseExisting
    );
}

/// Dismissing init's Dockerfile question, or the path after "use an existing
/// one", decides `Skip`: no file is created. A run that cannot ask still
/// answers the headless profile's `CreateNew`, so scripted inits finish.
#[test]
fn a_dismissed_dockerfile_question_skips_and_headless_still_creates() {
    use crate::engine::init::frontend::DockerfileSetupDecision as D;
    use crate::engine::init::InitFrontend;
    let mut cli = interactive_cli();
    let prompt = crate::command::prompts::dockerfile_setup();
    let root = std::path::Path::new("/repo");
    for typed in [
        vec![key(KeyCode::Esc)],
        line(""),
        line("2")
            .into_iter()
            .chain([key(KeyCode::Esc)])
            .collect::<Vec<_>>(),
        line("2").into_iter().chain(line("")).collect::<Vec<_>>(),
    ] {
        let _keys = ScriptedKeys::install(typed.clone());
        assert_eq!(
            cli.ask_dockerfile_setup(&prompt, root, "Dockerfile.dev")
                .unwrap(),
            D::Skip,
            "{typed:?}"
        );
    }
    let _keys = ScriptedKeys::install(line("2").into_iter().chain(line("build/Dockerfile")));
    assert_eq!(
        cli.ask_dockerfile_setup(&prompt, root, "Dockerfile.dev")
            .unwrap(),
        D::UseExisting("build/Dockerfile".into())
    );
    cli.non_interactive = true;
    assert_eq!(
        cli.ask_dockerfile_setup(&prompt, root, "Dockerfile.dev")
            .unwrap(),
        D::CreateNew
    );
}

#[test]
fn local_init_work_items_uses_the_shared_optional_text_prompts() {
    use crate::data::config::work_items::WorkItemsConfig;
    use crate::engine::init::frontend::InitFrontend;
    let mut cli = interactive_cli();
    let _keys = ScriptedKeys::install(
        line("aspec/items")
            .into_iter()
            .chain(line(""))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        cli.ask_work_items_setup().unwrap(),
        Some(WorkItemsConfig {
            dir: Some("aspec/items".into()),
            template: None,
            ..WorkItemsConfig::default()
        })
    );

    let _keys = ScriptedKeys::install(line(""));
    assert_eq!(cli.ask_work_items_setup().unwrap(), None);
}

/// A relayed list (`ListPicker`) has no default row: an empty line or Esc
/// dismisses, a typo asks again, and only a listed number picks.
#[test]
fn a_relayed_list_never_picks_a_row_for_the_person() {
    use crate::data::dialog::{DialogRequest, DialogResponse};
    let mut cli = interactive_cli();
    let token = tokio_util::sync::CancellationToken::new();
    let list = || DialogRequest::ListPicker {
        title: "Pick a work item".into(),
        items: vec!["first".into(), "second".into()],
    };
    for (typed, expected) in [
        (line(""), DialogResponse::Dismissed),
        (vec![key(KeyCode::Esc)], DialogResponse::Dismissed),
        (
            line("x")
                .into_iter()
                .chain(line("9"))
                .chain(line("2"))
                .collect::<Vec<_>>(),
            DialogResponse::Index(1),
        ),
        (line("1"), DialogResponse::Index(0)),
        (vec![ctrl('c')], DialogResponse::Interrupted),
    ] {
        let _keys = ScriptedKeys::install(typed.clone());
        assert_eq!(
            super::relay::render_dialog(&mut cli, list(), &token),
            expected,
            "{typed:?}"
        );
    }
}

/// The image-source questions on the CLI: a typo asks again, an empty line
/// leaves the source unconfigured, and Ctrl-C stops `ready` instead of
/// answering.
#[test]
fn ready_image_source_ctrl_c_aborts_and_dismissal_leaves_unconfigured() {
    use crate::data::config::image_source::ImageSourceKind;
    use crate::data::config::image_source_prompt::*;
    use crate::engine::ready::ReadyFrontend;
    let mut cli = interactive_cli();
    let request = ImageSourcePrompt::Choose(ImageSourceChoiceRequest {
        subject: ImageSubject {
            agent: "claude".into(),
            tag: "awman-claude:1".into(),
            is_default: true,
            installed: false,
        },
        also_missing: vec![],
        reason: MissingSourceReason::Unconfigured,
        choices: vec![ImageSourceChoice {
            kind: ImageSourceKind::Archive,
            description: "Load an archive".into(),
            fields: vec![ImageSourceField {
                id: ImageSourceFieldId::Path,
                label: "Archive path".into(),
                help: "A docker save archive.".into(),
                required: true,
            }],
            builder_offer: None,
        }],
        scopes: vec![ImageSourceScopeOption {
            scope: ImageSourceScope::Repo,
            path: "/repo/.awman/config.json".into(),
        }],
        notes: vec![],
    });
    let keys = ScriptedKeys::install([ctrl('c')]);
    let aborted = |answer: Result<_, crate::engine::error::EngineError>| {
        matches!(
            answer.map_err(CommandError::from),
            Err(CommandError::Aborted)
        )
    };
    assert!(aborted(cli.ask_image_source(&request)));
    assert!(keys.token().is_cancelled());
    let _keys = ScriptedKeys::install(line("1").into_iter().chain([ctrl('c')]));
    assert!(aborted(cli.ask_image_source(&request)), "at a field");
    for typed in [line(""), vec![key(KeyCode::Esc)], vec![]] {
        let _keys = ScriptedKeys::install(typed.clone());
        assert_eq!(
            cli.ask_image_source(&request).unwrap(),
            ImageSourceAnswer::LeaveUnconfigured,
            "{typed:?}"
        );
    }
    let _keys = ScriptedKeys::install(line("7").into_iter().chain(line("1")).chain(line("a.tar")));
    assert_eq!(
        cli.ask_image_source(&request).unwrap(),
        ImageSourceAnswer::Selected(ImageSourceSelection {
            kind: ImageSourceKind::Archive,
            fields: [(ImageSourceFieldId::Path, "a.tar".to_string())].into(),
            scope: ImageSourceScope::Repo,
            enable_builder: false,
        }),
        "a typo asks again"
    );
}

#[test]
fn ctrl_c_at_a_worktree_question_never_falls_to_its_default() {
    let mut cli = interactive_cli();
    let files = ["a.rs".to_string()];
    let _keys = ScriptedKeys::install([ctrl('c')]);
    assert!(matches!(
        cli.ask_pre_worktree_uncommitted_files(std::path::Path::new("/r"), &files, "m"),
        Err(CommandError::Aborted)
    ));
    let _keys = ScriptedKeys::install([ctrl('c')]);
    assert!(matches!(
        cli.ask_existing_worktree(std::path::Path::new("/r/w"), "b"),
        Err(CommandError::Aborted)
    ));
    // Esc and an empty line are the dismissal, which here is Abort.
    let _keys = ScriptedKeys::install(line(""));
    assert_eq!(
        cli.ask_pre_worktree_uncommitted_files(std::path::Path::new("/r"), &files, "m")
            .unwrap(),
        PreWorktreeDecision::Abort
    );
}

#[test]
fn the_commit_message_commits_only_what_was_submitted() {
    let mut cli = interactive_cli();
    let files = ["a.rs".to_string()];
    let mut ask = |events: Vec<crossterm::event::Event>| {
        let _keys = ScriptedKeys::install(events);
        cli.ask_worktree_commit_before_merge("b", &files, "Implement b")
    };
    assert!(matches!(
        ask(line("y").into_iter().chain([ctrl('c')]).collect()),
        Err(CommandError::Aborted)
    ));
    assert_eq!(
        ask(line("y").into_iter().chain([key(KeyCode::Esc)]).collect()).unwrap(),
        None,
        "Esc on the message commits nothing"
    );
    assert_eq!(
        ask(line("y").into_iter().chain(line("")).collect()).unwrap(),
        Some("Implement b".to_string()),
        "an empty message keeps the suggestion"
    );
    assert_eq!(
        ask(line("y")
            .into_iter()
            .chain([ctrl('u')])
            .chain(line("fix it"))
            .collect())
        .unwrap(),
        Some("fix it".to_string())
    );
    assert_eq!(ask(line("n")).unwrap(), None);
}

#[test]
fn queue_checkout_can_be_aborted() {
    let mut cli = interactive_cli();
    let prompt = crate::command::prompts::queue_checkout("WI 1");
    let _keys = ScriptedKeys::install([ctrl('c')]);
    assert!(matches!(
        cli.confirm_queue_checkout(&prompt),
        Err(CommandError::Aborted)
    ));
    let _keys = ScriptedKeys::install([key(KeyCode::Esc)]);
    assert_eq!(
        cli.confirm_queue_checkout(&prompt).unwrap(),
        CheckoutChoice::FreshClone
    );
    let _keys = ScriptedKeys::install(line("w"));
    assert_eq!(
        cli.confirm_queue_checkout(&prompt).unwrap(),
        CheckoutChoice::Worktree
    );
    cli.non_interactive = true;
    assert_eq!(
        cli.confirm_queue_checkout(&prompt).unwrap(),
        CheckoutChoice::FreshClone,
        "the headless profile's answer"
    );
}

mod naming;
