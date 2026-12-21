//! Dialogs that belong to no larger family: keyed prompts, notices, the
//! fatal-error modal.
//!
//! Split out of `render/dialog.rs` by WI 0114 F-51: one `render_*` per
//! dialog variant, so the 1,700-line `match` in `render_dialog` is one call
//! per arm.

use super::super::*;
use crate::frontend::tui::dialogs;

/// A Layer 2 prompt (`MountScope`) as a keyed dialog. The prompt's own
/// dismissal answer names the Esc hint.
pub(crate) fn render_mount_scope(state: &dialogs::MountScopeState, area: Rect, frame: &mut Frame) {
    let prompt = &state.prompt;
    let keys: Vec<(char, String)> = prompt
        .choices
        .iter()
        .map(|c| (c.key, c.label.clone()))
        .collect();
    let dismiss = crate::command::prompts::dismiss_label(prompt);
    render_keyed(&prompt.title, &prompt.body, &keys, &dismiss, area, frame);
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

/// A `Custom` dialog: a Layer 2 prompt flattened to its keys.
pub(crate) fn render_custom(
    title: &str,
    body: &str,
    keys: &[(char, String)],
    dismiss_label: &str,
    area: Rect,
    frame: &mut Frame,
) {
    render_keyed(title, body, keys, dismiss_label, area, frame);
}

/// The one renderer for a keyed question: its body, one line per choice
/// under its key, and the Esc hint, labelled as Layer 2 names the dismissal
/// (`prompts::dismiss_label`). A single-key question is an
/// acknowledgement, so Enter takes its one choice too (see
/// `dialog_router::handle_dialog_submit`).
///
/// The height counts every wrapped row at the dialog's inner width, so the
/// Esc hint is always the last line on screen.
fn render_keyed(
    title: &str,
    body: &str,
    keys: &[(char, String)],
    dismiss: &str,
    area: Rect,
    frame: &mut Frame,
) {
    let hint = match keys {
        [(_, only)] => format!("  [Enter] {only}   [Esc] {dismiss}"),
        _ => format!("  [Esc] {dismiss}"),
    };
    let mut text: Vec<String> = body.lines().map(|l| format!("  {l}")).collect();
    text.push(String::new());
    text.extend(
        keys.iter()
            .map(|(key, label)| format!("  {} {label}", dialogs::key_hint(*key))),
    );
    text.push(String::new());
    let width = text
        .iter()
        .chain(std::iter::once(&hint))
        .map(|l| unicode_width::UnicodeWidthStr::width(l.as_str()))
        .chain(std::iter::once(
            unicode_width::UnicodeWidthStr::width(title) + 4,
        ))
        .max()
        .unwrap_or(0) as u16;
    let width = width
        .saturating_add(4)
        .max(55)
        .min(area.width.saturating_sub(4));
    let mut lines: Vec<Line> = text.into_iter().map(Line::from).collect();
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(Color::DarkGray),
    )));
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    // Two borders and two rows of padding (`render_dialog_frame`).
    let rows = paragraph.line_count(width.saturating_sub(4).max(1)) as u16;
    let height = rows.saturating_add(4).max(9).min(area.height);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(title, Color::Yellow, dialog_area, frame);
    frame.render_widget(paragraph, inner);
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
    // Keep the acknowledgement visible even when a long path or error chain
    // fills the body. A clipped body must never hide how to leave the modal.
    let [body_area, hint_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), body_area);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "  [Enter] quit",
            Style::default().fg(Color::DarkGray),
        )),
        hint_area,
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(width: u16, height: u16, draw: impl Fn(&mut Frame)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The Esc hint is a keyed dialog's last line and is always on screen,
    /// however long the body or narrow the terminal (a body that wrapped
    /// used to push it below the frame).
    #[test]
    fn every_keyed_dialog_keeps_its_esc_hint_on_screen() {
        let root = std::path::Path::new("/Users/someone/src/a/rather/deeply/nested/checkout");
        let mount = dialogs::MountScopeState {
            git_root: root.display().to_string(),
            cwd: root.join("web").display().to_string(),
            prompt: crate::command::prompts::mount_scope(root, &root.join("web")),
        };
        let long = format!("{}\n\n{}", mount.prompt.body, mount.prompt.body);
        let keys = vec![
            ('c', "Commit first".to_string()),
            ('a', "Abort".to_string()),
        ];
        for (width, height) in [(80, 24), (60, 30), (120, 40)] {
            let text = screen(width, height, |frame| {
                render_mount_scope(&mount, frame.area(), frame)
            });
            assert!(text.contains("[Esc] Abort"), "{text}");
            let text = screen(width, height, |frame| {
                render_custom(
                    "Uncommitted files",
                    &long,
                    &keys,
                    "Abort",
                    frame.area(),
                    frame,
                )
            });
            assert!(text.contains("[Esc] Abort"), "{text}");
            let text = screen(width, height, |frame| {
                render_custom(
                    "Note",
                    &long,
                    &keys[..1],
                    crate::command::prompts::ABORT_LABEL,
                    frame.area(),
                    frame,
                )
            });
            assert!(
                text.contains("[Enter] Commit first   [Esc] Cancel"),
                "{text}"
            );
        }
    }
}
