//! Wrapped recovery tables. Actions stay in the footer while report text scrolls.
use super::review::prose_rows;
use crate::frontend::tui::dialogs::{
    self,
    host_settings::{HostSettingsState, HostSettingsView},
};
use crate::frontend::{
    host_settings as text,
    render_helpers::{terminal_safe_line, terminal_safe_text},
};
use ratatui::{prelude::*, widgets::Paragraph};

pub(crate) fn render(state: &HostSettingsState, area: Rect, frame: &mut Frame) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let width = area.width.min(108);
    let frame_title = match &state.view {
        HostSettingsView::Sizes(v) => terminal_safe_line(&v.title),
        HostSettingsView::Exclusions(v) => terminal_safe_line(&v.title),
    };
    let inner = dialogs::render_dialog_frame(
        &frame_title,
        Color::Yellow,
        dialogs::centered_fixed(width, area.height.min(38), area),
        frame,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = inner.width as usize;
    let ((heading, warning), mut rows, tail, mut actions, dismiss) = match &state.view {
        HostSettingsView::Sizes(v) => (
            (
                v.heading.clone(),
                crate::command::prompts::HOST_SETTINGS_EXCLUSION_WARNING.to_string(),
            ),
            text::sizes_rows(v),
            text::sizes_tail(v),
            v.actions
                .iter()
                .map(|(key, label, kind)| {
                    if *kind == crate::data::host_settings_recovery::SizesActionKind::Open {
                        format!("[{key}/Enter] {label}")
                    } else {
                        format!("[{key}] {label}")
                    }
                })
                .collect::<Vec<_>>(),
            v.dismiss_label.clone(),
        ),
        HostSettingsView::Exclusions(v) => (
            (String::new(), v.warning.clone()),
            text::exclusion_rows(v),
            vec![text::remaining(v)],
            v.actions
                .iter()
                .map(|(key, label, _)| format!("[{key}] {label}"))
                .collect::<Vec<_>>(),
            v.dismiss_label.clone(),
        ),
    };
    let paths: Vec<String> = match &state.view {
        HostSettingsView::Sizes(v) => v
            .inventory
            .rows
            .iter()
            .map(|row| text::path(&row.path))
            .collect(),
        HostSettingsView::Exclusions(v) => v
            .entries
            .iter()
            .map(|entry| text::path(&entry.path))
            .collect(),
    };
    for (row, path) in rows.iter_mut().zip(&paths) {
        let short = super::super::command_box::truncate_middle(path, (w / 2).max(1));
        *row = row.replace(path, &short);
    }
    actions.push(format!("[Esc] {dismiss}"));
    actions.push("[Ctrl-C] interrupt".into());
    let mut footer = prose_rows(&terminal_safe_line(&actions.join("  ")), w);
    footer.push("↑/↓ select · PgUp/PgDn scroll".into());
    // At very small sizes show the compact key legend, leaving a report row.
    if footer.len() + 2 >= inner.height as usize {
        let keys = match &state.view {
            HostSettingsView::Sizes(v) => v
                .actions
                .iter()
                .map(|(k, _, _)| format!("[{k}]"))
                .collect::<Vec<_>>(),
            HostSettingsView::Exclusions(v) => v
                .actions
                .iter()
                .map(|(k, _, _)| format!("[{k}]"))
                .collect::<Vec<_>>(),
        };
        footer = prose_rows(&format!("{} [Esc] [Ctrl-C] ↑↓ PgUp/Dn", keys.join(" ")), w);
    }
    let footer_h = footer.len().min(inner.height.saturating_sub(1) as usize) as u16;
    let mut body_h = inner.height.saturating_sub(footer_h);
    let mut body_area = Rect {
        height: body_h,
        ..inner
    };
    // The warning stays on screen while the exclusion list scrolls.
    // The heading (total or partial status) is plain; the warning is yellow.
    {
        let mut pinned: Vec<Line<'static>> = prose_rows(&terminal_safe_text(&heading), w)
            .into_iter()
            .filter(|line| !heading.is_empty() || !line.is_empty())
            .map(Line::from)
            .collect();
        pinned.extend(
            prose_rows(&terminal_safe_text(&warning), w)
                .into_iter()
                .map(|line| Line::styled(line, Style::default().fg(Color::Yellow))),
        );
        let warning_h = pinned.len().min(body_h.saturating_sub(1) as usize) as u16;
        frame.render_widget(
            Paragraph::new(pinned),
            Rect {
                height: warning_h,
                ..inner
            },
        );
        body_h -= warning_h;
        body_area.y += warning_h;
        body_area.height = body_h;
    }
    let mut lines: Vec<Line<'static>> = vec![];
    let mut selected_range = None;
    for (i, row) in rows.iter().enumerate() {
        let start = lines.len();
        let selected = state.selected == i;
        let prefix = if selected { "›" } else { " " };
        let style = if selected {
            Style::default().fg(Color::Cyan).bold()
        } else {
            Style::default()
        };
        for line in table_rows(&format!("{prefix} {}. {row}", i + 1), w) {
            lines.push(Line::styled(line, style));
        }
        if selected {
            selected_range = Some((start, lines.len()));
        }
    }
    if rows.is_empty() {
        lines.push(Line::from("  (none)"));
    }
    for line in tail {
        lines.extend(table_rows(&line, w).into_iter().map(Line::from));
    }
    // The complete selected path remains available below the compact table.
    if let Some(path) = paths.get(state.selected) {
        lines.extend(
            prose_rows(&format!("Selected path: {path}"), w)
                .into_iter()
                .map(Line::from),
        );
    }
    let max_scroll = lines.len().saturating_sub(body_h as usize);
    state.max_scroll.set(max_scroll);
    let mut scroll = state.scroll.get().min(max_scroll);
    let viewport = (inner.width, body_h);
    let resized = state.viewport.replace(viewport) != viewport;
    if state.reveal_selected.replace(false) || resized {
        if let Some((start, end)) = selected_range {
            if start < scroll {
                scroll = start;
            } else if end > scroll + body_h as usize {
                scroll = if end - start > body_h as usize {
                    start
                } else {
                    end.saturating_sub(body_h as usize)
                };
            }
        }
    }
    scroll = scroll.min(max_scroll);
    state.scroll.set(scroll);
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(scroll)
                .take(body_h as usize)
                .collect::<Vec<_>>(),
        ),
        body_area,
    );
    frame.render_widget(
        Paragraph::new(footer.join("\n")).style(Style::default().fg(Color::Gray)),
        Rect {
            y: inner.y + inner.height - footer_h,
            height: footer_h,
            ..inner
        },
    );
}

/// A table row as laid out (aligned columns keep their spacing) when it
/// fits; word-wrapped only when it does not.
fn table_rows(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    if text.width() <= width {
        vec![text.to_string()]
    } else {
        prose_rows(text, width)
    }
}
