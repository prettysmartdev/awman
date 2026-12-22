//! Keys that open or dismiss a dialog.
//!
//! Split out of `key_handler.rs` by WI 0114 F-51. `handle_key_event`'s
//! `match` routes each family here; the outer match stays exhaustive, so a
//! new `Action` variant is a compile error there rather than a silent no-op.

use super::*;

pub(super) fn handle(app: &mut App, action: Action) {
    match action {
        Action::WorkflowControl => {
            let engine_tx = app.active_tab().engine_tx.clone();
            if let Some(tx) = engine_tx {
                if matches!(app.active_dialog, Some(Dialog::WorkflowStepConfirm(_))) {
                    app.send_dialog_response(DialogResponse::Workflow(
                        crate::data::dialog::WorkflowChoice::OpenControlBoard,
                    ));
                    app.active_dialog = None;
                    app.command_dialog_active = false;
                } else if app.command_dialog_active {
                    dialog_router::dismiss_dialog(app);
                } else if matches!(app.active_dialog, Some(Dialog::WorkflowYoloCountdown(_))) {
                    // Ctrl-W on a countdown ends it as Esc does; the board
                    // then decides, and closing the board leaves it ended.
                    app.active_tab_mut().dismiss_on_screen_countdown();
                    app.active_dialog = None;
                }
                let focused = app.active_tab().focused_slot();
                let _ = tx.send(crate::engine::workflow::EngineRequest::OpenControlBoard {
                    step_name: focused
                        .map(|slot| slot.step_name.clone())
                        .unwrap_or_default(),
                    launch_id: focused.map(tabs::ContainerSlot::launch_id),
                });
            }
        }
        Action::OpenConfigShow => {
            // Run the command through dispatch so the command layer computes
            // the rows and the frontend trait presents the dialog. The
            // catalogue owns which command that is (WI 0114 F-15).
            let parsed = app.catalogue.action_input(FrontendAction::ShowConfig, None);
            app.spawn_command(parsed);
        }

        // ── Command box actions ───────────────────────────────────────
        Action::DismissDialog => {
            // A fatal startup error cannot be dismissed back into a usable
            // app — Esc quits, same as Enter.
            if matches!(app.active_dialog, Some(Dialog::FatalError { .. })) {
                app.active_dialog = None;
                app.should_quit = true;
                return;
            }
            // In ConfigShow editing / add-mapping mode, Esc cancels the edit
            // (back to browse) instead of closing the dialog.
            if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
                if state.editing || state.new_entry.is_some() {
                    state.editing = false;
                    state.new_entry = None;
                    state.error = None;
                    return;
                }
            }
            // In the name editor Esc discards the field edit in progress, or
            // (while browsing) goes back to the review as Done.
            if dialog_router::naming_editor_escape(app) {
                return;
            }
            // Esc in the run-history modal walks back exactly one step: to the
            // detail modal when that is where `h` was pressed, and to the card
            // grid when the history was opened from the grid itself.
            // A run's detail open over the table closes first, back to the
            // table with the same row still selected.
            if let Some(Dialog::SquadTaskHistory(state)) = &mut app.active_dialog {
                if state.run_detail.take().is_some() {
                    if let Some(dashboard) = app.active_dashboard() {
                        if let Ok(mut request) = dashboard.run_workflow_request.lock() {
                            *request = None;
                        }
                    }
                    return;
                }
            }
            if let Some(Dialog::SquadTaskHistory(state)) = &app.active_dialog {
                let (task_id, from_detail) = (state.task_id.clone(), state.from_detail);
                if !(from_detail && squad::reopen_squad_detail(app, &task_id)) {
                    app.active_dialog = None;
                }
                return;
            }
            if matches!(app.active_dialog, Some(Dialog::TabClosing(_))) {
                // The engine's countdown keeps running; Esc hides it here
                // for this generation only.
                let tab = app.active_tab_mut();
                tab.closing_hidden = tab.closing.as_ref().map(|closing| closing.generation);
                app.active_dialog = None;
                return;
            }
            if matches!(app.active_dialog, Some(Dialog::WorkflowYoloCountdown(_))) {
                // The modal belongs to the on-screen agent: cancel exactly
                // its countdown (a parallel step's own, or the sequential one).
                app.active_tab_mut().dismiss_on_screen_countdown();
                app.active_dialog = None;
                return;
            }
            dialog_router::dismiss_dialog(app);
        }
        Action::NewMapEntry => {
            // Maps collect a name then a value; lists collect one entry.
            // Keep the selected scope; offer only what the row allows.
            use crate::command::commands::config::ConfigRowKind;
            let mut toast = None;
            if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
                if !state.editing && state.new_entry.is_none() {
                    let shape = state.rows.get(state.selected).map(|row| row.shape.clone());
                    let phase = match shape {
                        Some(ConfigRowKind::MapHeader { .. } | ConfigRowKind::MapEntry) => {
                            Some(dialogs::NewMapEntryPhase::Key)
                        }
                        Some(ConfigRowKind::ListHeader { .. } | ConfigRowKind::ListEntry) => {
                            Some(dialogs::NewMapEntryPhase::ListEntry)
                        }
                        _ => None,
                    };
                    match phase {
                        Some(phase) if state.add_allowed() => {
                            state.new_entry = Some(phase);
                            state.editing = true;
                            state.error = None;
                            state.editor = crate::frontend::tui::text_edit::TextEdit::new(false);
                        }
                        Some(_) => {
                            toast = Some("Nothing can be added here in this scope".to_string())
                        }
                        None => {}
                    }
                }
            }
            if let Some(text) = toast {
                app.status_bar.text = text;
            }
        }

        // ── Text input actions ────────────────────────────────────────
        // Unreachable: `handle_key_event` routes only this family here.
        _ => {}
    }
}
