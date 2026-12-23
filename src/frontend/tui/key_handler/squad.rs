//! Keys that act on the Squad dashboard's card grid.
//!
//! Split out of `key_handler.rs` by WI 0114 F-51. `handle_key_event`'s
//! `match` routes each family here; the outer match stays exhaustive, so a
//! new `Action` variant is a compile error there rather than a silent no-op.

use super::*;
use crate::command::commands::squad::commands::{SquadCommand, SquadConfirmDecision};

/// Start the new-task interview in the dashboard tab: `n` on the grid and
/// Ctrl-T anywhere in the Squad group.
pub(in crate::frontend::tui) fn new_task(app: &mut App) {
    let parsed = app
        .catalogue
        .action_input(FrontendAction::NewSquadTask, None);
    app.spawn_in_dashboard(parsed);
}

pub(super) fn handle(app: &mut App, action: Action) {
    match action {
        Action::SquadShowDetail => {
            let detail = app.active_dashboard().and_then(|state| {
                let task = state.selected_task()?;
                Some(dialogs::SquadDetailState {
                    name: task.name.clone(),
                    task,
                })
            });
            if let Some(detail) = detail {
                app.active_dialog = Some(Dialog::SquadTaskDetail(detail));
            }
        }
        // The run history is a modal of its own, so a task with a long
        // description cannot push it off the bottom of the detail modal.
        // Opened from the grid it stands alone: Esc closes it outright rather
        // than opening a detail modal the user never asked for.
        Action::SquadShowHistory => {
            let task = app
                .active_dashboard()
                .and_then(|state| state.selected_task());
            if let Some(task) = task {
                open_squad_history(app, &task, false);
            }
        }
        Action::SquadNew => new_task(app),
        // WI 0110: `e` is `n`'s counterpart for an existing task — the same
        // Layer-2 interview, reached through the same `spawn_command` path,
        // with the task name as its argument.
        Action::SquadEdit => {
            let task = app
                .active_dashboard()
                .and_then(|state| state.selected_task());
            if let Some(task) = task {
                squad_edit_task(app, &task.id);
            }
        }
        Action::SquadPause => {
            if let Some(task) = app
                .active_dashboard()
                .and_then(|state| state.selected_task())
            {
                squad_task_action(app, FrontendAction::PauseSquadTask, &task);
            }
        }
        Action::SquadResume => {
            if let Some(task) = app
                .active_dashboard()
                .and_then(|state| state.selected_task())
            {
                squad_task_action(app, FrontendAction::ResumeSquadTask, &task);
            }
        }
        Action::SquadTrigger => {
            if let Some(task) = app
                .active_dashboard()
                .and_then(|state| state.selected_task())
            {
                squad_task_action(app, FrontendAction::TriggerSquadTask, &task);
            }
        }
        Action::SquadCancel => {
            if let Some(task) = app
                .active_dashboard()
                .and_then(|state| state.selected_task())
            {
                squad_cancel_action(app, &task);
            }
        }
        Action::SquadDelete => {
            if let Some(task) = app
                .active_dashboard()
                .and_then(|state| state.selected_task())
            {
                app.active_dialog = Some(Dialog::SquadRemoveConfirm {
                    name: task.name,
                    task_id: task.id,
                });
            }
        }
        // WI 0106 Part 5: card-grid column movement. Row movement (Up/Down)
        // stays on `Action::ScrollUp`/`ScrollDown` above — only Left/Right are
        // grid-new.
        Action::SquadMoveLeft => {
            if let Some(Dialog::SquadTaskHistory(history)) = &mut app.active_dialog {
                if let Some(detail) = history.run_detail.as_mut() {
                    detail.hscroll = detail.hscroll.saturating_sub(8);
                    return;
                }
            }
            if let Some(state) = app.active_dashboard_mut() {
                state.move_selection_col(-1);
            }
        }
        Action::SquadMoveRight => {
            if let Some(Dialog::SquadTaskHistory(history)) = &mut app.active_dialog {
                if let Some(detail) = history.run_detail.as_mut() {
                    detail.hscroll = (detail.hscroll + 8).min(detail.max_hscroll.get());
                    return;
                }
            }
            if let Some(state) = app.active_dashboard_mut() {
                state.move_selection_col(1);
            }
        }

        // ── PTY passthrough ───────────────────────────────────────────
        // Unreachable: `handle_key_event` routes only this family here.
        _ => {}
    }
}
// ─── squad list helpers (WI 0102) ─────────────────────────────────────────────

/// Dispatch an `squad <subcommand> <name>` action (pause/resume) for the
/// selected task through the ordinary Layer-2 path. No-op when the list
/// is empty.
/// Dispatch `squad <subcommand> <name>` through the ordinary Layer-2 path.
/// `pub(super)` so the detail modal's action tooltip (`dialog_router.rs`) can
/// reuse it against the task the modal is showing, rather than the list's
/// current selection.
/// Raise `action` against task `name` from a key.
///
/// Whether the user is asked first, and in what words, is
/// `SquadCommand::confirm_prompt`'s answer, not this module's: a prompt means
/// the confirmation modal opens over whatever is showing (the detail modal,
/// when pressed from there), and no prompt means the action goes straight
/// out. Before WI 0114 F-55 the TUI made both calls — three actions routed
/// through a confirm helper and `resume` around it.
pub(in crate::frontend::tui) fn squad_task_action(
    app: &mut App,
    action: FrontendAction,
    task: &crate::data::fs::task_store::Task,
) {
    match SquadCommand::confirm_prompt(action, &task.name) {
        Some(prompt) => {
            app.active_dialog = Some(Dialog::SquadActionConfirm {
                task_id: task.id.clone(),
                run_id: None,
                action,
                prompt,
            })
        }
        None => app.mutate_dashboard_task(task.id.clone(), action),
    }
}

/// Pin the run shown by the dashboard before asking to cancel it.
pub(in crate::frontend::tui) fn squad_cancel_action(
    app: &mut App,
    task: &crate::data::fs::task_store::Task,
) {
    let run_id = app
        .squad
        .dashboard
        .snapshot
        .lock()
        .ok()
        .and_then(|snapshot| {
            snapshot
                .runs
                .iter()
                .find(|run| {
                    run.task_id == task.id
                        && run.status == crate::data::fs::task_store::RunStatus::Running
                })
                .map(|run| run.id.clone())
        });
    let Some(run_id) = run_id else {
        app.status_bar.notice = Some("No in-progress run is shown for this task".into());
        return;
    };
    let action = FrontendAction::CancelSquadRun;
    if let Some(prompt) = SquadCommand::confirm_prompt(action, &task.name) {
        app.active_dialog = Some(Dialog::SquadActionConfirm {
            action,
            task_id: task.id.clone(),
            run_id: Some(run_id),
            prompt,
        });
    }
}

/// Open the run-history modal for `name`. `from_detail` is what Esc later
/// consults: `true` reopens the detail modal the user came from, `false`
/// closes back to the card grid. `pub(super)` so `dialog_router.rs` can open
/// it from the detail modal's `h` key.
///
/// The runs come from the tab snapshot the poller publishes, which holds the
/// history of the *selected* task — the same source the detail modal used
/// before the history moved out of it.
pub(in crate::frontend::tui) fn open_squad_history(
    app: &mut App,
    task: &crate::data::fs::task_store::Task,
    from_detail: bool,
) {
    let runs = app.active_dashboard().and_then(|state| {
        state
            .snapshot
            .lock()
            .ok()
            .and_then(|snap| snap.runs_for(&task.id).map(|runs| runs.to_vec()))
    });
    let loaded = runs.is_some();
    app.active_dialog = Some(Dialog::SquadTaskHistory(dialogs::SquadHistoryState {
        name: task.name.clone(),
        task_id: task.id.clone(),
        loaded,
        runs: runs.unwrap_or_default(),
        selected: 0,
        from_detail,
        run_detail: None,
    }));
    if let Some(state) = app.active_dashboard() {
        state.poll_wake.notify_one();
    }
}

/// Reopen the detail modal for `name` from the active squad tab's snapshot —
/// what Esc does in a history modal that was opened from the detail modal.
/// Returns `false` when the task is no longer in the snapshot (removed while
/// the history was up), leaving the caller to just close the modal.
pub(in crate::frontend::tui) fn reopen_squad_detail(
    app: &mut App,
    task_id: &crate::data::ids::TaskId,
) -> bool {
    let task = app.active_dashboard().and_then(|state| {
        state
            .snapshot
            .lock()
            .ok()
            .and_then(|snap| snap.tasks.iter().find(|t| &t.id == task_id).cloned())
    });
    match task {
        Some(task) => {
            app.active_dialog = Some(Dialog::SquadTaskDetail(dialogs::SquadDetailState {
                name: task.name.clone(),
                task,
            }));
            true
        }
        None => false,
    }
}

/// Dispatch `squad edit <name> --interview` through the ordinary Layer-2 path
/// (WI 0110). `pub(super)` so the detail modal can edit the task it is showing.
pub(in crate::frontend::tui) fn squad_edit_task(app: &mut App, task_id: &crate::data::ids::TaskId) {
    let parsed = app
        .catalogue
        .action_input(FrontendAction::EditSquadTask, Some(task_id.as_str()));
    app.spawn_command(parsed);
}

/// Open the detail modal for the run-history row that is selected. A no-op
/// when the history is empty or a run's detail is already open.
pub(in crate::frontend::tui) fn open_squad_run_detail(app: &mut App) {
    let request = if let Some(Dialog::SquadTaskHistory(state)) = &mut app.active_dialog {
        if state.run_detail.is_some() {
            return;
        }
        state.runs.get(state.selected).map(|run| {
            state.run_detail = Some(dialogs::SquadRunDetailState {
                run: run.clone(),
                scroll: 0,
                max_scroll: std::cell::Cell::new(0),
                workflow: dialogs::RunWorkflowLoad::Loading,
                hscroll: 0,
                max_hscroll: std::cell::Cell::new(0),
            });
            (state.name.clone(), run.id.clone())
        })
    } else {
        None
    };
    if let Some((task, run)) = request {
        if let Some(squad) = app.active_dashboard_mut() {
            // Drop any cached result so a stale error (or another run's graph)
            // is never shown for the detail that is opening; the poller
            // fetches it afresh.
            if let Ok(mut snapshot) = squad.snapshot.lock() {
                snapshot.run_workflow = None;
            }
            if let Ok(mut request) = squad.run_workflow_request.lock() {
                *request = Some((task, run));
                squad.poll_wake.notify_one();
            }
        }
    }
}

/// Act on a squad confirmation's answer. `Dispatch` sends the action Layer 2
/// resolves to a command; `Dismiss` — and a prompt with no dismissal default —
/// does nothing.
pub(in crate::frontend::tui) fn apply_squad_confirm(
    app: &mut App,
    action: FrontendAction,
    task_id: crate::data::ids::TaskId,
    run_id: Option<crate::data::ids::RunId>,
    decision: Option<SquadConfirmDecision>,
) {
    if decision == Some(SquadConfirmDecision::Dispatch) {
        if let Some(run_id) = run_id {
            app.cancel_dashboard_run(run_id);
        } else {
            app.mutate_dashboard_task(task_id, action);
        }
    }
}
