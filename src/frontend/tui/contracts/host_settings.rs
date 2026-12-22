//! Adapter parity over the command-owned trait and the production dialog router.
use super::*;
use crate::command::launch::LaunchReports;
use crate::data::{
    dialog::{DialogRequest as Q, DialogResponse as R},
    host_settings_recovery::*,
};
use crate::frontend::{
    cli::per_command::{
        helpers::script::{ctrl, key, line, ScriptedKeys},
        prompt_contracts::interactive_cli,
    },
    host_settings::fixtures,
};

fn route(app: &mut App, request: Q, keys: &[KeyCode]) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    let (answer_tx, answer_rx) = std::sync::mpsc::channel();
    app.tabs[0].dialog_request_rx = Some(rx);
    app.tabs[0].dialog_response_tx = Some(answer_tx);
    // Use the daemon's real envelopes in both directions, including dialog identity.
    use crate::data::{
        frontend_protocol::{EngineFrame, FrontendFrame},
        ids::{DialogId, TabId},
    };
    let id = DialogId::new();
    let frame = EngineFrame::DialogRequest {
        dialog_id: id.clone(),
        tab_id: TabId::new(),
        request,
    };
    let frame: EngineFrame = serde_json::from_value(serde_json::to_value(frame).unwrap()).unwrap();
    let EngineFrame::DialogRequest { request, .. } = frame else {
        panic!("wrong frame")
    };
    tx.send(request.clone()).unwrap();
    app.poll_dialog_requests();
    for key in keys {
        press(app, *key, KeyModifiers::NONE);
    }
    let answer = answer_rx.try_recv().expect("dialog must answer");
    assert!(request.accepts(&answer));
    let frame = FrontendFrame::DialogResponse {
        dialog_id: id.clone(),
        response: answer,
    };
    let frame: FrontendFrame =
        serde_json::from_value(serde_json::to_value(frame).unwrap()).unwrap();
    let FrontendFrame::DialogResponse {
        dialog_id,
        response,
    } = frame
    else {
        panic!("wrong response")
    };
    assert_eq!(dialog_id, id);
    response
}

#[tokio::test]
async fn host_settings_stage_decisions_match_local_cli_relay_and_tui() {
    let s = TestSandbox::for_test(TestCase::component("frontend::tui::contracts::host_settings::host_settings_stage_decisions_match_local_cli_relay_and_tui"));
    let mut app = app(&s);
    let mut cli = interactive_cli();
    let stages = fixtures::stages();
    // For tables, the CLI submits the key plus row; the TUI acts on the cursor.
    // The CLI shows a rejected answer in the body and Enter keeps the
    // default; the TUI box opens on the rejected text, so Enter submits it.
    for (stage, typed, tui_key, expected, tui_expected) in [
        (
            &stages[0],
            "s",
            KeyCode::Char('s'),
            HostSettingsRecoveryAnswer::Overview(OverviewAction::ShowSizes),
            None,
        ),
        (
            &stages[1],
            "x1",
            KeyCode::Char('x'),
            HostSettingsRecoveryAnswer::Sizes(SizesAction::ToggleExclude(0)),
            None,
        ),
        (
            &stages[2],
            "",
            KeyCode::Enter,
            HostSettingsRecoveryAnswer::Limit(Some("4KiB".into())),
            Some(HostSettingsRecoveryAnswer::Limit(Some("256oops".into()))),
        ),
        (
            &stages[3],
            "d1",
            KeyCode::Char('d'),
            HostSettingsRecoveryAnswer::Exclusions(ExclusionsAction::Remove(0)),
            None,
        ),
        (
            &stages[4],
            "",
            KeyCode::Enter,
            HostSettingsRecoveryAnswer::ExcludePath(None),
            Some(HostSettingsRecoveryAnswer::ExcludePath(Some(
                "../outside".into(),
            ))),
        ),
        (
            &stages[5],
            "g",
            KeyCode::Char('g'),
            HostSettingsRecoveryAnswer::SaveScope(Some(
                crate::data::config::host_settings::HostCopySaveScope::Global,
            )),
            None,
        ),
        (
            &stages[6],
            "",
            KeyCode::Enter,
            HostSettingsRecoveryAnswer::SaveConfirm(true),
            None,
        ),
    ] {
        let _keys = ScriptedKeys::install(line(typed));
        assert_eq!(cli.ask_host_settings_recovery(stage).unwrap(), expected);
        drop(_keys);
        let relayed = instance_answer_with_kind(
            |f| f.ask_host_settings_recovery(stage),
            |q| {
                let _keys = ScriptedKeys::install(line(typed));
                crate::frontend::cli::per_command::relay::render_dialog(
                    &mut cli,
                    q,
                    &tokio_util::sync::CancellationToken::new(),
                )
            },
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_CLI,
        )
        .unwrap();
        assert_eq!(relayed, expected);
        for kind in [
            crate::command::dispatch::catalogue::FrontendKind::Tui,
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_TUI,
        ] {
            let tui = instance_answer_with_kind(
                |f| f.ask_host_settings_recovery(stage),
                |q| route(&mut app, q, &[tui_key]),
                kind,
            )
            .unwrap();
            assert_eq!(
                tui,
                tui_expected.clone().unwrap_or_else(|| expected.clone()),
                "{kind:?}"
            );
        }
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn host_settings_dismiss_interrupt_and_unavailable_never_choose_changes() {
    let s = TestSandbox::for_test(TestCase::component("frontend::tui::contracts::host_settings::host_settings_dismiss_interrupt_and_unavailable_never_choose_changes"));
    let mut app = app(&s);
    let mut cli = interactive_cli();
    let (_work, running) = tokio::sync::watch::channel(());
    let mut stages = fixtures::stages();
    stages.push(HostSettingsRecoveryPrompt::Measuring {
        review: crate::command::prompts::host_settings_measuring(".codex"),
        running,
    });
    for stage in stages {
        let _keys = ScriptedKeys::install([key(KeyCode::Esc)]);
        let local = cli.ask_host_settings_recovery(&stage).unwrap();
        drop(_keys);
        let tui = instance_answer(
            |f| f.ask_host_settings_recovery(&stage),
            |q| route(&mut app, q, &[KeyCode::Esc]),
        )
        .unwrap();
        assert_eq!(local, tui);
        let keys = ScriptedKeys::install([ctrl('c')]);
        assert!(matches!(
            cli.ask_host_settings_recovery(&stage),
            Err(crate::command::error::CommandError::Aborted)
        ));
        assert!(keys.token().is_cancelled());
        drop(keys);
        let interrupted = instance_answer(
            |f| f.ask_host_settings_recovery(&stage),
            |q| {
                let (tx, rx) = std::sync::mpsc::channel();
                let (atx, arx) = std::sync::mpsc::channel();
                app.tabs[0].dialog_request_rx = Some(rx);
                app.tabs[0].dialog_response_tx = Some(atx);
                tx.send(q).unwrap();
                app.poll_dialog_requests();
                press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
                arx.try_recv().unwrap()
            },
        );
        assert!(matches!(
            interrupted,
            Err(crate::command::error::CommandError::Aborted)
        ));
        cli.non_interactive = true;
        assert_eq!(
            cli.ask_host_settings_recovery(&stage).unwrap(),
            HostSettingsRecoveryAnswer::Unavailable
        );
        cli.non_interactive = false;
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn host_settings_tables_keep_cursor_warning_and_actions_across_resize() {
    let s = TestSandbox::for_test(TestCase::component("frontend::tui::contracts::host_settings::host_settings_tables_keep_cursor_warning_and_actions_across_resize"));
    let mut app = app(&s);
    let review = crate::command::prompts::host_settings_measuring(".codex");
    let (tx, rx) = std::sync::mpsc::channel();
    let (answer_tx, answers) = std::sync::mpsc::channel();
    app.tabs[0].dialog_request_rx = Some(rx);
    app.tabs[0].dialog_response_tx = Some(answer_tx);
    tx.send(Q::Review(review)).unwrap();
    app.poll_dialog_requests();
    assert!(draw_rows(&mut app, 100, 32).contains("Stop measuring"));
    app.tabs[0].shared.signals.request_report_dialog_dismiss();
    app.poll_dialog_requests();
    assert_eq!(answers.try_recv().unwrap(), R::Dismissed);
    assert!(app.active_dialog.is_none());
    let mut view = fixtures::sizes();
    view.inventory.rows[1].kind = crate::data::host_settings_report::SizeRowKind::Directory;
    let view = crate::command::prompts::host_settings_sizes(&view.inventory, &[], false, None);
    assert_eq!(
        route(
            &mut app,
            Q::HostSettingsSizes(view.clone()),
            &[KeyCode::Down, KeyCode::Char('x')]
        ),
        R::HostSettingsSizes(SizesAction::ToggleExclude(1))
    );
    // A fresh request after toggling keeps focus, but selecting never adds an exclusion itself.
    assert_eq!(
        route(
            &mut app,
            Q::HostSettingsSizes(view.clone()),
            &[KeyCode::Enter]
        ),
        R::HostSettingsSizes(SizesAction::Open(1))
    );
    let (tx, rx) = std::sync::mpsc::channel();
    app.tabs[0].dialog_request_rx = Some(rx);
    tx.send(Q::HostSettingsExclusions(fixtures::exclusions()))
        .unwrap();
    app.poll_dialog_requests();
    for (w, h) in [
        (100, 32),
        // Six columns go to the project strip.
        (56, 32),
        (56, 20),
        (30, 12),
        (8, 5),
        (1, 1),
        (100, 32),
    ] {
        let screen = draw_rows(&mut app, w, h);
        if h >= 20 {
            assert!(screen.contains("Excluded paths"), "{screen}");
            assert!(screen.contains("deleted from your computer."), "{screen}");
            assert!(screen.contains("[a]"), "{screen}");
            assert!(screen.contains("[Esc]"), "{screen}");
        }
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    }
    let screen = draw_rows(&mut app, 100, 32);
    assert!(screen.contains("Nothing is deleted"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn host_settings_recovery_screens_show_facts_validation_and_masking() {
    let s = TestSandbox::for_test(TestCase::component("frontend::tui::contracts::host_settings::host_settings_recovery_screens_show_facts_validation_and_masking"));
    let mut app = app(&s);
    for stage in fixtures::stages() {
        instance_answer_with_kind(
            |f| f.ask_host_settings_recovery(&stage),
            |request| {
                let (tx, rx) = std::sync::mpsc::channel();
                let (atx, arx) = std::sync::mpsc::channel();
                app.tabs[0].dialog_request_rx = Some(rx);
                app.tabs[0].dialog_response_tx = Some(atx);
                tx.send(request.clone()).unwrap();
                app.poll_dialog_requests();
                let screen = draw_rows(&mut app, 100, 32);
                match &stage {
                    HostSettingsRecoveryPrompt::Overview(_) => {
                        for fact in [
                            "codex",
                            "4KiB",
                            "this_launch",
                            "Observed:",
                            "at least",
                            "[s]",
                            "[Esc]",
                        ] {
                            assert!(screen.contains(fact), "missing {fact}: {screen}");
                        }
                    }
                    HostSettingsRecoveryPrompt::Limit(_) => {
                        assert!(screen.contains("was not accepted"), "{screen}");
                        assert!(screen.contains("256oops"), "{screen}");
                    }
                    HostSettingsRecoveryPrompt::SaveScope(_) => {
                        assert!(screen.contains("overridden by repo"), "{screen}")
                    }
                    HostSettingsRecoveryPrompt::Sizes(_) => assert!(
                        screen.contains("Partial: sizes are lower bounds"),
                        "{screen}"
                    ),
                    _ => {}
                }
                eprintln!("\nRecovery at 100x32:\n{screen}");
                let small = draw_rows(&mut app, 50, 16);
                eprintln!("\nRecovery at 50x16:\n{small}");
                assert!(small.contains("[Esc]"), "{small}");
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                arx.try_recv().unwrap()
            },
            crate::command::dispatch::catalogue::FrontendKind::RELAYED_TUI,
        )
        .unwrap();
    }
    drop(app);
    s.finish();
}
