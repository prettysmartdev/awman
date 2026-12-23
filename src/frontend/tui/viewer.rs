//! Attach viewers in TUI tabs (WI 0180 §9).
//!
//! A tab hosts a viewer while it runs `attach` (or an alias). The marker is
//! set when the command is submitted and lives on the tab, so it survives
//! slot eviction, leader → agent-step handoff, minimized windows, parallel
//! slots and the tab becoming workflow-shaped — it is never derived from the
//! phase string, window state or the presence of a workflow view.
//!
//! Detach and abort/cancel are separate actions. The detach shortcuts
//! (`Ctrl-\`, `Ctrl-4`, `Ctrl-C` in every encoding) are matched first in
//! `handle_key_event`, before project modals, dialogs, the keymap and PTY
//! forwarding. Detach ends only the local viewer: it cancels the viewer's
//! token, drops its channels and slots, closes the dialogs it showed and
//! restores the idle tab. It never writes a byte to a slot, never sends a
//! cancel, workflow control or dialog answer to the producer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio_util::sync::CancellationToken;

use crate::frontend::tui::app::{App, Focus};
use crate::frontend::tui::dialogs::Dialog;

/// The viewer a tab hosts. Neutral: any workflow or terminal target.
pub struct ViewerSession {
    /// What the viewer is attached to, for messages.
    pub label: String,
    /// Ends this viewer only (the attach command's token). Never the
    /// producer's.
    pub cancel: CancellationToken,
}

/// Context for input and dialog hints. The secondary backend and producer
/// enforce authority independently; this keeps the viewer's keys honest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ViewerMode {
    #[default]
    Owner,
    Attached,
    ReadOnly,
}

pub(crate) fn viewer_mode(app: &App) -> ViewerMode {
    let Some(tab) = app.tabs.get(app.active_tab) else {
        return ViewerMode::Owner;
    };
    if app.owner_views.read_only(tab.session_id) {
        ViewerMode::ReadOnly
    } else if app.active_owner_view() || tab.viewer.is_some() {
        ViewerMode::Attached
    } else {
        ViewerMode::Owner
    }
}

/// A read-only view can inspect the producer's decision and navigate away.
/// Leave the authoritative decision visible and unanswered.
pub(crate) fn intercept_read_only_workflow_keys(app: &mut App, key: KeyEvent) -> bool {
    if viewer_mode(app) != ViewerMode::ReadOnly {
        return false;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let workflow_request = ctrl && matches!(key.code, KeyCode::Char('w' | 'W'));
    let pending = app.command_dialog_active
        || matches!(app.active_dialog, Some(Dialog::WorkflowYoloCountdown(_)));
    let decision_key = pending
        && (matches!(key.code, KeyCode::Esc | KeyCode::Enter)
            || (!ctrl && matches!(key.code, KeyCode::Char(_))));
    if workflow_request || decision_key {
        app.status_bar.notice =
            Some("This viewer is read-only: workflow controls are unavailable".into());
        app.needs_redraw = true;
        return true;
    }
    false
}

impl ViewerSession {
    pub fn new(label: impl Into<String>, cancel: CancellationToken) -> Self {
        Self {
            label: label.into(),
            cancel,
        }
    }
}

/// The detach shortcuts in every encoding a terminal reports: `Ctrl-\` as
/// `\` or `4`, `Ctrl-C` in either case and with extra modifiers.
pub fn viewer_detach_key(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(
            key.code,
            KeyCode::Char('\\') | KeyCode::Char('4') | KeyCode::Char('c') | KeyCode::Char('C')
        )
}

/// Run before every other key handler. Returns `true` when the key was a
/// detach shortcut in a tab hosting a viewer (and the viewer was detached).
pub fn intercept_viewer_detach(app: &mut App, key: KeyEvent) -> bool {
    if !viewer_detach_key(key) {
        return false;
    }
    // Ctrl-Shift-C is the distinct workflow-context copy shortcut when a
    // context path exists, for every kind of viewer.
    if crate::frontend::tui::keymap::is_workflow_context_copy_key(key)
        && app.active_tab().active_workflow_context_path().is_some()
    {
        return false;
    }
    if app.active_owner_view() {
        if app.detach_active_owner_view() {
            return true;
        }
        // Closing the standalone owner view releases only this connection.
        // It has no attach command token that should be sent to the owner.
        app.should_quit = true;
        return true;
    }
    if app.active_tab().viewer.is_none() {
        return false;
    }
    detach_viewer(app)
}

/// Detach the active tab's viewer, leaving the run and every agent running.
pub fn detach_viewer(app: &mut App) -> bool {
    let tab = app.active_tab_mut();
    let Some(viewer) = tab.viewer.take() else {
        return false;
    };
    viewer.cancel.cancel();
    // Late frames from the old viewer land in dropped channels and replaced
    // feeds, so they can never reopen this screen.
    tab.command_result_rx = None;
    tab.dialog_request_rx = None;
    tab.dialog_response_tx = None;
    let session_id = tab.session_id;
    tab.end_attach_session();
    app.pending_dialog_requests.remove(&session_id);
    if app.command_dialog_active
        || matches!(
            app.active_dialog,
            Some(
                Dialog::WorkflowControlBoard(_)
                    | Dialog::WorkflowYoloCountdown(_)
                    | Dialog::TabClosing(_)
                    | Dialog::WorkflowStepConfirm(_)
                    | Dialog::WorkflowCancelConfirm
            )
        )
    {
        // The viewer's own dialogs close without an answer: nothing is sent
        // to the producer.
        app.active_dialog = None;
    }
    app.command_dialog_active = false;
    app.command_dialog_deadline = None;
    app.focus = Focus::CommandBox;
    let message = format!(
        "Detached from {}. It is still running — attach again to return.",
        viewer.label
    );
    if let Ok(mut status) = app.active_tab().shared.attach_status.lock() {
        *status = Some(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Info,
            text: message.clone(),
        });
    }
    app.status_bar.text = message;
    app.needs_redraw = true;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn every_detach_encoding_matches() {
        for code in [
            KeyCode::Char('\\'),
            KeyCode::Char('4'),
            KeyCode::Char('c'),
            KeyCode::Char('C'),
        ] {
            assert!(viewer_detach_key(key(code, KeyModifiers::CONTROL)));
            assert!(viewer_detach_key(key(
                code,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )));
        }
    }

    #[test]
    fn plain_keys_and_other_chords_do_not_match() {
        assert!(!viewer_detach_key(key(
            KeyCode::Char('c'),
            KeyModifiers::NONE
        )));
        assert!(!viewer_detach_key(key(
            KeyCode::Char('\\'),
            KeyModifiers::NONE
        )));
        assert!(!viewer_detach_key(key(
            KeyCode::Char('w'),
            KeyModifiers::CONTROL
        )));
        assert!(!viewer_detach_key(key(KeyCode::Esc, KeyModifiers::CONTROL)));
    }
}
