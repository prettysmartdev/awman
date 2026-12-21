//! Modal dialog rendering: dispatch over the `Dialog` enum plus the
//! ConfigShow table widget and its cursor-windowing helper.

use super::*;

/// Render the currently active dialog.
pub(super) fn render_dialog(dialog: &dialogs::Dialog, area: Rect, frame: &mut Frame) {
    render_dialog_in_view(
        dialog,
        area,
        frame,
        crate::frontend::tui::viewer::ViewerMode::Owner,
    );
}

pub(super) fn render_dialog_in_view(
    dialog: &dialogs::Dialog,
    area: Rect,
    frame: &mut Frame,
    mode: crate::frontend::tui::viewer::ViewerMode,
) {
    match dialog {
        dialogs::Dialog::QuitConfirm => {
            dialogs::render_quit_confirm(area, frame);
        }
        dialogs::Dialog::CloseTabConfirm => {
            dialogs::render_close_tab_confirm(area, frame);
        }
        dialogs::Dialog::QueuePanel(state) => queue::render_queue_panel(state, area, frame),
        dialogs::Dialog::LeaseCloseConfirm(state) => {
            queue::render_lease_close_confirm(state, area, frame)
        }
        dialogs::Dialog::WorkflowCancelConfirm => {
            dialogs::render_workflow_cancel_confirm(area, frame);
        }
        dialogs::Dialog::YesNo { title, body } => {
            dialogs::render_yes_no(title, body, area, frame);
        }
        dialogs::Dialog::TextInput {
            title,
            prompt,
            editor,
        } => input::render_text_input(title, prompt, editor, area, frame),
        dialogs::Dialog::SecretInput {
            title,
            prompt,
            buffer,
        } => input::render_secret_input(title, prompt, buffer, area, frame),
        dialogs::Dialog::MultilineInput {
            title,
            prompt,
            editor,
        } => input::render_multiline_input(title, prompt, editor, area, frame),
        dialogs::Dialog::ListPicker {
            title,
            items,
            selected,
        } => input::render_list_picker(title, items, *selected, area, frame),
        dialogs::Dialog::WorkflowControlBoard(state) => {
            workflow::render_control_board(state, area, frame, mode)
        }
        dialogs::Dialog::WorkflowYoloCountdown(state) => {
            workflow::render_yolo_countdown(state, area, frame, mode)
        }
        dialogs::Dialog::TabClosing(state) => workflow::render_tab_closing(state, area, frame),
        dialogs::Dialog::MountScope(state) => misc::render_mount_scope(state, area, frame),
        dialogs::Dialog::ConfigShow(state) => {
            render_config_show(state, area, frame);
        }
        dialogs::Dialog::SquadTaskDetail(state) => {
            render_squad_detail(state, area, frame);
        }
        dialogs::Dialog::SquadTaskHistory(state) => {
            render_squad_history(state, area, frame);
        }
        dialogs::Dialog::SquadStartConfirm {
            enable_config,
            start_daemon,
        } => squad::render_start_confirm(*enable_config, *start_daemon, area, frame),
        dialogs::Dialog::SquadRemoveConfirm { name, .. } => {
            squad::render_remove_confirm(name, area, frame)
        }
        dialogs::Dialog::SquadActionConfirm { prompt, .. } => {
            squad::render_action_confirm(prompt, area, frame)
        }
        dialogs::Dialog::Loading { title } => misc::render_loading(title, area, frame),
        dialogs::Dialog::WorkflowStepConfirm(state) => {
            workflow::render_step_confirm(state, area, frame, mode)
        }
        dialogs::Dialog::Custom {
            title,
            body,
            keys,
            dismiss_label,
        } => misc::render_custom(title, body, keys, dismiss_label, area, frame),
        dialogs::Dialog::NamingEditor(state) => naming::render_naming_editor(state, area, frame),
        dialogs::Dialog::Review(state) | dialogs::Dialog::Keyed(state) => {
            review::render_review(state, area, frame)
        }
        dialogs::Dialog::HostSettings(state) => host_settings::render(state, area, frame),
        dialogs::Dialog::FatalError { title, body } => {
            misc::render_fatal_error(title, body, area, frame)
        }
        dialogs::Dialog::Notice { title, body } => misc::render_notice(title, body, area, frame),
    }
}

/// The `FatalError` modal's presentation, for a frame with no app behind it.
pub(super) fn render_fatal(title: &str, body: &str, area: Rect, frame: &mut Frame) {
    misc::render_fatal_error(title, body, area, frame)
}

mod host_settings;
pub(super) mod input;
mod misc;
mod naming;
mod queue;
mod review;
mod squad;
mod workflow;

// `render/tests.rs` drives these two directly; the ConfigShow table is worth
// asserting on without going through the whole dialog dispatch.

// The squad detail and history modals are called from arms that stayed in the
// match above (they were already extracted before this split).
use input::render_config_show;
use squad::{render_squad_detail, render_squad_history};
