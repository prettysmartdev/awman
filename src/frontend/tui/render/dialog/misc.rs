//! Dialogs that belong to no larger family: setup and consent prompts,
//! notices, the fatal-error modal.
//!
//! Split out of `render/dialog.rs` by WI 0114 F-51: one `render_*` per
//! dialog variant, so the 1,700-line `match` in `render_dialog` is one call
//! per arm.

use super::super::*;
use crate::frontend::tui::dialogs;

/// A Layer 2 prompt as a small keyed dialog: its body, any `detail` lines
/// (paths, variable names), its choices with their keys, and Esc labelled
/// with the answer a dismissal gives.
fn render_prompt<D: PartialEq>(
    prompt: &crate::data::prompt::Prompt<D>,
    detail: &[String],
    area: Rect,
    frame: &mut Frame,
) {
    let dismiss = prompt
        .default_on_dismiss
        .as_ref()
        .and_then(|d| prompt.choices.iter().find(|c| &c.value == d))
        .map(|c| c.label.as_str());
    let mut text: Vec<String> = prompt.body.lines().map(|l| format!("  {l}")).collect();
    text.extend(detail.iter().map(|l| format!("    {l}")));
    text.push(String::new());
    text.extend(
        prompt
            .choices
            .iter()
            .map(|c| format!("  [{}] {}", c.key, c.label)),
    );
    let hint = dismiss.map(|label| format!("  [Esc] {label}"));
    let width = text
        .iter()
        .chain(hint.iter())
        .map(|l| unicode_width::UnicodeWidthStr::width(l.as_str()))
        .chain(std::iter::once(
            unicode_width::UnicodeWidthStr::width(prompt.title.as_str()) + 4,
        ))
        .max()
        .unwrap_or(0) as u16;
    let width = width
        .saturating_add(4)
        .max(55)
        .min(area.width.saturating_sub(4));
    // Body lines wrap at the dialog's width; leave room for that.
    let height = (text.len() as u16 + 5)
        .saturating_add(
            prompt
                .body
                .lines()
                .map(|l| unicode_width::UnicodeWidthStr::width(l) as u16 / width.max(1))
                .sum::<u16>(),
        )
        .min(area.height.saturating_sub(4))
        .max(9);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(&prompt.title, Color::Yellow, dialog_area, frame);
    let mut lines: Vec<Line> = text.into_iter().map(Line::from).collect();
    if let Some(hint) = hint {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            hint,
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

pub(crate) fn render_mount_scope(state: &dialogs::MountScopeState, area: Rect, frame: &mut Frame) {
    render_prompt(&state.prompt, &[], area, frame);
}

pub(crate) fn render_agent_auth(state: &dialogs::AgentAuthState, area: Rect, frame: &mut Frame) {
    let vars: Vec<String> = state.env_vars.iter().map(|v| format!("- {v}")).collect();
    render_prompt(&state.prompt, &vars, area, frame);
}

pub(crate) fn render_loading(title: &str, area: Rect, frame: &mut Frame) {
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    let width = title_w.max(40).min(area.width.saturating_sub(4));
    let dialog_area = dialogs::centered_fixed(width, 6, area);
    let inner = dialogs::render_dialog_frame(title, Color::Cyan, dialog_area, frame);
    frame.render_widget(
        Paragraph::new("  Loading...").style(Style::default().fg(Color::DarkGray)),
        inner,
    );
}

pub(crate) fn render_custom(
    title: &str,
    body: &str,
    keys: &[(char, String)],
    area: Rect,
    frame: &mut Frame,
) {
    let body_lines = body.lines().count() as u16;
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    // Use display width, not byte length, so wide chars/emoji size
    // the dialog correctly. Account for padding + borders.
    let max_body_width = body
        .lines()
        .map(unicode_width::UnicodeWidthStr::width)
        .max()
        .unwrap_or(40) as u16;
    let max_key_label_width = keys
        .iter()
        .map(|(_, l)| unicode_width::UnicodeWidthStr::width(l.as_str()) + 6)
        .max()
        .unwrap_or(0) as u16;
    let width = max_body_width
        .max(max_key_label_width)
        .max(title_w)
        .saturating_add(6)
        .max(55)
        .min(area.width.saturating_sub(4));
    let height = (keys.len() as u16 + body_lines + 7)
        .min(area.height.saturating_sub(2))
        .max(9);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(title, Color::Yellow, dialog_area, frame);
    let mut lines: Vec<Line> = body.lines().map(Line::from).collect();
    lines.push(Line::from(""));
    for (ch, label) in keys {
        lines.push(Line::from(format!("  [{ch}] {label}")));
    }
    // Always offer an Esc hint at the bottom — Custom is also used
    // for prompts where the natural cancel key is Esc. A single-key
    // Custom is an acknowledgement rather than a choice, so Enter
    // accepts it too (see `dialog_router::handle_dialog_submit`).
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if keys.len() == 1 {
            "  [Enter] continue   [Esc] cancel"
        } else {
            "  [Esc] cancel"
        },
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

pub(crate) fn render_fatal_error(title: &str, body: &str, area: Rect, frame: &mut Frame) {
    let body_lines = body.lines().count() as u16;
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    let max_body_width = body
        .lines()
        .map(unicode_width::UnicodeWidthStr::width)
        .max()
        .unwrap_or(40) as u16;
    let width = max_body_width
        .max(title_w)
        .saturating_add(6)
        .max(55)
        .min(area.width.saturating_sub(4));
    let height = (body_lines + 6).min(area.height.saturating_sub(2)).max(8);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(title, Color::Red, dialog_area, frame);
    let mut lines: Vec<Line> = body.lines().map(Line::from).collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  [Enter] quit",
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

pub(crate) fn render_notice(title: &str, body: &str, area: Rect, frame: &mut Frame) {
    let body_lines = body.lines().count() as u16;
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    // Size to the widest line so none wraps.
    let max_body_width = body
        .lines()
        .map(unicode_width::UnicodeWidthStr::width)
        .max()
        .unwrap_or(40) as u16;
    let width = max_body_width
        .max(title_w)
        .saturating_add(6)
        .max(55)
        .min(area.width.saturating_sub(4));
    // One hint line: "[Enter] dismiss".
    let height = (body_lines + 6).min(area.height.saturating_sub(2)).max(8);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(title, Color::Yellow, dialog_area, frame);
    let mut lines: Vec<Line> = body.lines().map(Line::from).collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  [Enter] dismiss",
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
