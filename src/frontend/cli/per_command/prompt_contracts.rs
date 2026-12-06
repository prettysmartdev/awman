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
        DockerfileSetupChoice::CreateNew
    );
    let _keys = ScriptedKeys::install(line("2"));
    assert_eq!(
        cli.pick_from_prompt(&prompt).unwrap(),
        DockerfileSetupChoice::UseExisting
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
        ask(line("y").into_iter().chain(line("fix it")).collect()).unwrap(),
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
