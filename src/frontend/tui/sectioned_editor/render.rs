//! Drawing shared by sectioned editors: the stable list beside a focused
//! inspector, and the text screen (overview, review and the narrow-terminal
//! fallback). Callers decide every word shown.
use super::nav::ListCursor;
use crate::frontend::render_helpers::truncate_display;
use crate::frontend::tui::dialogs;
use crate::frontend::tui::text_edit::TextEdit;
use ratatui::prelude::*;
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, HighlightSpacing, List, ListItem, ListState, Paragraph, Wrap,
};

/// Marks a line [`styled`] shows as a section heading.
pub const HEADING: &str = "§ ";
/// The discard confirmation, shown as the text screen's lines.
pub const DISCARD_LINES: [&str; 2] = [
    "! You have unsaved changes.",
    "Discard them and close the editor, or keep editing?",
];
/// The keys [`super::nav::discard_key`] answers.
pub const DISCARD_FOOTER: &str = "[d] discard changes  [Esc/k] keep editing";

/// Style one line by its prefix: heading, problem, success or selected row.
pub fn styled(line: String) -> Line<'static> {
    if let Some(heading) = line.strip_prefix(HEADING) {
        Line::styled(
            heading.to_uppercase(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else if line.trim_start().starts_with("! ") {
        Line::styled(line, Style::default().fg(Color::Yellow))
    } else if line.starts_with("✓ ") {
        Line::styled(line, Style::default().fg(Color::Green))
    } else if line.starts_with("› ") {
        Line::styled(
            line,
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Line::from(line)
    }
}

/// Lines `text` occupies when wrapped at `width`.
pub fn wrapped_rows(lines: &[Line], width: u16) -> usize {
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
}

/// A bordered single-line input with its cursor.
pub fn input_box(edit: &TextEdit, area: Rect, frame: &mut Frame) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let input = block.inner(area);
    frame.render_widget(block, area);
    input_line(edit, input, frame);
}

/// One row of editable text with its cursor, scrolled to keep the cursor in
/// view.
pub fn input_line(edit: &TextEdit, input: Rect, frame: &mut Frame) {
    if input.is_empty() {
        return;
    }
    let before = unicode_width::UnicodeWidthStr::width(&edit.text[..edit.cursor]);
    let overflow = before.saturating_sub(input.width.saturating_sub(1) as usize);
    let mut skipped = 0;
    let mut start = 0;
    for (index, ch) in edit.text.char_indices() {
        if index >= edit.cursor || skipped >= overflow {
            break;
        }
        skipped += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        start = index + ch.len_utf8();
    }
    frame.render_widget(Paragraph::new(&edit.text[start..]), input);
    frame.set_cursor_position(Position::new(
        input.x
            + unicode_width::UnicodeWidthStr::width(&edit.text[start..edit.cursor])
                .min(input.width.saturating_sub(1) as usize) as u16,
        input.y,
    ));
}

/// The centered area of an editor dialog.
pub fn dialog_area(area: Rect, max_height: u16) -> Rect {
    let width = area.width.saturating_sub(4).clamp(1, 116);
    let height = area.height.saturating_sub(2).clamp(1, max_height);
    dialogs::centered_fixed(width, height, area)
}

fn text_frame_fits(outer: Rect) -> bool {
    // Four cells of padding/border plus room for a heading, a body row,
    // and key hints. Preserve a usable input width as well.
    outer.width >= 12 && outer.height >= 8
}

/// On a very short terminal even the dialog's padding can hide the input.
/// Use the available region directly until there is room for the frame.
pub fn text_screen_frame(title: &str, area: Rect, frame: &mut Frame) -> Rect {
    let outer = dialog_area(area, 38);
    if text_frame_fits(outer) {
        dialogs::render_dialog_frame(title, Color::Cyan, outer, frame)
    } else {
        frame.render_widget(Clear, area);
        area
    }
}

pub fn text_screen_width(area: Rect) -> u16 {
    let outer = dialog_area(area, 38);
    if text_frame_fits(outer) {
        outer.width - 4
    } else {
        area.width
    }
}

/// One pending change on the review screen.
pub fn change_line(label: &str, from: Option<&str>, to: Option<&str>) -> String {
    match (from, to) {
        (Some(from), Some(to)) => format!("  {label}: {from} → {to}"),
        (None, Some(to)) => format!("  {label}: → {to}"),
        (Some(from), None) => format!("  {label}: {from} → (removed)"),
        (None, None) => format!("  {label}"),
    }
}

/// Whether the terminal is large enough for [`render_list_inspector`]; below
/// this the editor shows its section as a [`TextScreen`].
pub fn list_inspector_fits(area: Rect) -> bool {
    (area.width >= 94 && area.height >= 18) || (area.width >= 50 && area.height >= 24)
}

/// A rounded pane, highlighted while focused.
pub fn panel(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused {
            Color::Cyan
        } else {
            Color::DarkGray
        }))
        .title(title)
}

/// A list row of constant height: bold label, value, blank; both truncated.
pub fn stable_row(label: &str, value: &str, width: u16) -> ListItem<'static> {
    ListItem::new(vec![
        Line::styled(
            truncate_display(label, width.into()),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::from(truncate_display(value, width.into())),
        Line::from(""),
    ])
}

/// The input open inside the inspector.
pub struct InspectorInput<'a> {
    pub label: &'a str,
    pub edit: &'a TextEdit,
}

/// A section shown as a list beside (or above) the inspector of its
/// selected row.
pub struct ListInspector<'a> {
    /// Dialog title.
    pub title: &'a str,
    /// Section name, shown above the panes with the dirty marker.
    pub heading: &'a str,
    pub dirty: bool,
    /// Shown beside the heading while nothing is changed ("Saved").
    pub clean_label: &'a str,
    /// List pane title, without padding.
    pub list_title: &'a str,
    /// `(label, value)` per row; each becomes a [`stable_row`].
    pub rows: Vec<(String, String)>,
    pub cursor: &'a ListCursor,
    pub list_focused: bool,
    /// Inspector pane title, without padding.
    pub inspector_title: &'a str,
    /// The inspector body, given the pane's inner height.
    pub inspector_lines: &'a dyn Fn(u16) -> Vec<Line<'static>>,
    pub inspector_focused: bool,
    /// Render-measured scrolling of a body longer than its pane.
    pub inspector_scroll: Option<&'a dialogs::ConfigInspector>,
    /// Problems of the selected row, without the `! ` prefix. Each goes to
    /// the top of the body, so the last one is shown first.
    pub issues: Vec<String>,
    pub input: Option<InspectorInput<'a>>,
    /// First footer row.
    pub status: String,
    /// The status is a notice rather than standing guidance.
    pub status_is_notice: bool,
    /// Key hints for the current focus.
    pub help: &'a str,
}

/// Draw a [`ListInspector`]: side by side when wide, stacked otherwise. The
/// list keeps its viewport in `cursor.offset`.
pub fn render_list_inspector(view: ListInspector, area: Rect, frame: &mut Frame) {
    let inner = dialogs::render_dialog_frame(view.title, Color::Cyan, dialog_area(area, 38), frame);
    let layout = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                view.heading,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if view.dirty {
                    "   ● Unsaved changes".to_string()
                } else {
                    format!("   {}", view.clean_label)
                },
                Style::default().fg(if view.dirty {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ),
        ])),
        layout[0],
    );
    let panes = if inner.width >= 86 {
        Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)])
            .split(layout[1])
    } else {
        Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(9.min(layout[1].height / 2)),
        ])
        .split(layout[1])
    };
    let selected = view.cursor.selected(view.rows.len());
    let block = panel(format!(" {} ", view.list_title), view.list_focused).title_bottom(
        Line::from(format!(
            " {} / {} · ↑↓ move ",
            selected + 1,
            view.rows.len()
        ))
        .right_aligned(),
    );
    let width = block.inner(panes[0]).width.saturating_sub(2);
    let mut state = ListState::default()
        .with_offset(view.cursor.offset.get())
        .with_selected(Some(selected));
    let list = List::new(
        view.rows
            .iter()
            .map(|(label, value)| stable_row(label, value, width)),
    )
    .block(block)
    .highlight_symbol("› ")
    .highlight_spacing(HighlightSpacing::Always)
    .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_stateful_widget(list, panes[0], &mut state);
    view.cursor.offset.set(state.offset());
    inspector(&view, panes[1], frame);
    let footer = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(layout[2]);
    frame.render_widget(
        Paragraph::new(truncate_display(&view.status, footer[0].width.into())).style(
            Style::default().fg(if view.status_is_notice {
                Color::Yellow
            } else {
                Color::DarkGray
            }),
        ),
        footer[0],
    );
    frame.render_widget(
        Paragraph::new(view.help).wrap(Wrap { trim: false }),
        footer[1],
    );
}

fn inspector(view: &ListInspector, area: Rect, frame: &mut Frame) {
    let mut block = panel(
        format!(" {} ", view.inspector_title),
        view.inspector_focused,
    );
    let inner = block.inner(area);
    if inner.is_empty() {
        frame.render_widget(block, area);
        return;
    }
    let mut lines = (view.inspector_lines)(inner.height);
    for issue in &view.issues {
        lines.insert(
            0,
            Line::styled(format!("! {issue}"), Style::default().fg(Color::Yellow)),
        );
    }
    let input_height = if view.input.is_some() {
        3.min(inner.height)
    } else {
        0
    };
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(input_height),
    );
    let mut offset = 0;
    if let Some(scroll) = view.inspector_scroll {
        let rows = wrapped_rows(&lines, body.width);
        let max = rows.saturating_sub(body.height.into());
        offset = scroll.offset.get().min(max);
        scroll.offset.set(offset);
        scroll.max_offset.set(max);
        scroll.page_rows.set(body.height.into());
        if max > 0 {
            let last = (offset + usize::from(body.height)).min(rows);
            block = block.title_bottom(
                Line::from(format!(" {last} / {rows} · Alt-PgUp/PgDn ")).right_aligned(),
            );
        }
    }
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((offset.min(u16::MAX.into()) as u16, 0)),
        body,
    );
    if let Some(input) = &view.input {
        let area = Rect::new(
            inner.x,
            inner.bottom() - input_height,
            inner.width,
            input_height,
        );
        input_box(input.edit, area, frame);
        frame.render_widget(
            Paragraph::new(format!(" {} ", input.label)).style(Style::default().fg(Color::Cyan)),
            Rect::new(area.x + 1, area.y, area.width.saturating_sub(2), 1),
        );
    }
}

/// The input open under a text screen.
pub struct TextScreenInput<'a> {
    pub label: String,
    /// Used by the one-row input of short terminals.
    pub short_label: String,
    pub edit: &'a TextEdit,
}

/// A dialog of wrapped lines with a heading, optional notice, optional input
/// and key hints.
pub struct TextScreen<'a> {
    pub title: &'a str,
    pub heading: &'a str,
    pub notice: Option<&'a str>,
    /// Body lines, styled by [`styled`]; a line may contain newlines.
    pub lines: Vec<String>,
    /// Index into `lines` of the selected line.
    pub cursor_line: usize,
    /// Requested scroll; it is clamped to the content.
    pub scroll: usize,
    /// Scroll further when needed to keep `cursor_line` visible.
    pub follow_cursor: bool,
    pub footer: String,
    /// The footer wraps up to this many rows.
    pub footer_max_rows: u16,
    pub input: Option<TextScreenInput<'a>>,
}

/// Where the body ended up, for callers that page it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextScreenMetrics {
    /// Wrapped rows of the whole body.
    pub rows: usize,
    pub body_height: usize,
    /// The scroll applied.
    pub scroll: usize,
}

/// Draw a [`TextScreen`]. Returns `None` when the terminal has no room at
/// all.
pub fn render_text_screen(
    view: TextScreen,
    area: Rect,
    frame: &mut Frame,
) -> Option<TextScreenMetrics> {
    let inner = text_screen_frame(view.title, area, frame);
    if inner.is_empty() {
        return None;
    }
    frame.render_widget(
        Paragraph::new(view.heading).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let footer_rows = if view.footer_max_rows > 1 {
        Paragraph::new(view.footer.clone())
            .wrap(Wrap { trim: false })
            .line_count(inner.width.max(1))
            .min(view.footer_max_rows.into())
            .min(inner.height.saturating_sub(3).max(1) as usize) as u16
    } else {
        1
    };
    let footer_y = inner.bottom().saturating_sub(footer_rows);
    let mut top = inner.y.saturating_add(2).min(footer_y);
    if let Some(notice) = view.notice {
        if top < footer_y {
            let notice = Paragraph::new(notice.to_owned())
                .style(Style::default().fg(Color::Yellow))
                .wrap(Wrap { trim: false });
            let height = (notice.line_count(inner.width.max(1)) as u16)
                // Keep space for the input and its controls on compact screens.
                .min(footer_y.saturating_sub(top).saturating_sub(4).max(1));
            frame.render_widget(notice, Rect::new(inner.x, top, inner.width, height));
            top += height;
        }
    }
    let input_height = if view.input.is_some() && footer_y >= top + 4 {
        3
    } else {
        0
    };
    let body_area = Rect::new(
        inner.x,
        top,
        inner.width,
        footer_y.saturating_sub(top).saturating_sub(input_height),
    );
    let cursor_line = view
        .lines
        .iter()
        .take(view.cursor_line)
        .map(|line| line.split('\n').count())
        .sum::<usize>();
    let text: Vec<Line> = view
        .lines
        .into_iter()
        .flat_map(|line| line.split('\n').map(str::to_owned).collect::<Vec<_>>())
        .map(styled)
        .collect();
    let rows = wrapped_rows(&text, body_area.width);
    let cursor_rows = wrapped_rows(&text[..cursor_line.min(text.len())], body_area.width);
    let mut scroll = view.scroll;
    // Keep the selected row visible without storing render state.
    if view.follow_cursor && cursor_rows + 2 > scroll + body_area.height as usize {
        scroll = (cursor_rows + 2).saturating_sub(body_area.height as usize);
    }
    let scroll = scroll.min(rows.saturating_sub(body_area.height as usize));
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((scroll as u16, 0)),
        body_area,
    );
    if let Some(input) = view.input.as_ref().filter(|_| input_height > 0) {
        let area = Rect::new(inner.x, footer_y - 3, inner.width, 3);
        input_box(input.edit, area, frame);
        frame.render_widget(
            Paragraph::new(format!(" {} ", input.label)).style(Style::default().fg(Color::Cyan)),
            Rect::new(area.x + 1, area.y, area.width.saturating_sub(2), 1),
        );
    } else if let Some(input) = view.input.as_ref() {
        // Too short for the boxed input: never accept keys into a hidden
        // field. Show a compact one-row input (over the body, or over the
        // heading when even that has no room) with its label and cursor.
        let y = if footer_y > top {
            footer_y - 1
        } else {
            inner.y
        };
        let row = Rect::new(inner.x, y, inner.width, 1);
        frame.render_widget(Clear, row);
        let prefix = format!("{}: ", input.short_label);
        let prefix_width = (unicode_width::UnicodeWidthStr::width(prefix.as_str()) as u16)
            .min(inner.width.saturating_sub(1) / 2);
        frame.render_widget(
            Paragraph::new(prefix).style(Style::default().fg(Color::Cyan)),
            Rect::new(row.x, row.y, prefix_width, 1),
        );
        input_line(
            input.edit,
            Rect::new(row.x + prefix_width, row.y, row.width - prefix_width, 1),
            frame,
        );
    }
    // With a single row the compact input takes the footer's place.
    let input_on_footer =
        input_height == 0 && view.input.is_some() && footer_y <= top && inner.y == footer_y;
    if !input_on_footer {
        frame.render_widget(
            Paragraph::new(view.footer)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::DarkGray)),
            Rect::new(inner.x, footer_y, inner.width, footer_rows),
        );
    }
    Some(TextScreenMetrics {
        rows,
        body_height: body_area.height as usize,
        scroll,
    })
}
