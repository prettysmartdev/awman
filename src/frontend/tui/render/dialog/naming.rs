//! Branch and worktree names (WI 0172): the always-visible block in the
//! prerequisite review and the unified name editor.
//!
//! Everything shown is Layer 2's draft (`NamingReview`): values, origins,
//! notes, warnings, errors and available alternatives. Nothing here decides
//! whether a name is valid or what it should be. Values are word-wrapped,
//! never truncated, so a long branch or path can always be read in full;
//! the one field being edited scrolls horizontally around its cursor.

use super::super::*;
use super::review::wrap_words;
use crate::data::naming_review::{
    NamingField, NamingFieldKind, NamingFieldOrigin, NamingReview, NamingReviewRow,
};
use crate::frontend::tui::dialogs::{self, NamingEditorState};
use crate::frontend::tui::text_edit::TextEdit;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Heading of the block in the review, and the CLI's (`render_lines`).
pub(super) const HEADING: &str = "Branch and worktree names";
/// Widest the editor grows.
const MAX_WIDTH: u16 = 100;
/// Columns before a value: selection marker (2) + label (10).
const LABEL_COLS: usize = 12;
/// List rows kept before the footer's optional rows (the selected field
/// and Layer 2's hint line) are given room: enough for one repository.
const MIN_BODY_ROWS: usize = 8;

/// How a field's value came to be, when that is worth saying: Layer 2's
/// note for a read-only value, else the origin. A generated suggestion needs
/// no label.
pub(super) fn field_tag(field: &NamingField) -> Option<String> {
    let origin = match field.origin {
        NamingFieldOrigin::Generated => None,
        NamingFieldOrigin::Edited => Some("edited"),
        NamingFieldOrigin::Explicit => Some("explicit"),
        NamingFieldOrigin::PullRequestHead => Some("pull request head"),
        NamingFieldOrigin::Existing => Some("reused"),
        NamingFieldOrigin::NotApplicable => Some("not applicable"),
    };
    match (&field.note, origin) {
        (Some(note), Some(origin)) if !note.contains(origin) => Some(format!("{origin}: {note}")),
        (Some(note), _) => Some(note.clone()),
        (None, origin) => origin.map(str::to_string),
    }
}

fn kind_label(kind: NamingFieldKind) -> &'static str {
    match kind {
        NamingFieldKind::Branch => "Branch",
        NamingFieldKind::Worktree => "Worktree",
    }
}

fn row_heading(row: &NamingReviewRow, rows: usize) -> String {
    if row.is_primary && rows > 1 {
        format!("{} (primary)", row.repository)
    } else {
        row.repository.clone()
    }
}

/// A labelled value, wrapped under its label, with `tag` dimmed after it
/// (on its own row when it does not fit).
fn labelled(
    marker: &str,
    label: &str,
    value: &str,
    tag: Option<&str>,
    width: usize,
    style: Style,
) -> Vec<Line<'static>> {
    let first = format!("{marker}{label:<10}");
    let rest = " ".repeat(LABEL_COLS);
    let value = if value.is_empty() { "(empty)" } else { value };
    let rows = wrap_words(value, width, &first, &rest);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line<'static>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 { first.len() } else { rest.len() };
            let (head, body) = row.split_at(row.len().min(prefix));
            Line::from(vec![
                Span::styled(head.to_string(), Style::default().fg(Color::Gray)),
                Span::styled(body.to_string(), style),
            ])
        })
        .collect();
    if let Some(tag) = tag {
        let tag = format!("({tag})");
        let last_w = lines.last().map(Line::width).unwrap_or(0);
        if last_w + 2 + tag.width() <= width {
            if let Some(last) = lines.last_mut() {
                last.spans.push(Span::styled(format!("  {tag}"), dim));
            }
        } else {
            lines.extend(
                wrap_words(&tag, width, &rest, &rest)
                    .into_iter()
                    .map(|row| Line::from(Span::styled(row, dim))),
            );
        }
    }
    lines
}

/// A field's warning, error and available alternative, always shown.
fn field_problems(field: &NamingField, width: usize) -> Vec<Line<'static>> {
    let indent = " ".repeat(LABEL_COLS);
    let hang = " ".repeat(LABEL_COLS + 2);
    let mut lines = Vec::new();
    let mut push = |text: String, style: Style| {
        lines.extend(
            wrap_words(&text, width, &indent, &hang)
                .into_iter()
                .map(|row| Line::from(Span::styled(row, style))),
        );
    };
    if let Some(warning) = &field.warning {
        push(format!("! {warning}"), Style::default().fg(Color::Yellow));
    }
    if let Some(error) = &field.error {
        push(format!("✗ {error}"), Style::default().fg(Color::Red));
    }
    if let Some(suggestion) = &field.suggestion {
        push(
            format!("available: {suggestion}"),
            Style::default().fg(Color::Cyan),
        );
    }
    lines
}

/// The always-visible block in the prerequisite review: every repository,
/// its two names (labelled when explicit, reused, edited, …), its full
/// path, and every warning or error.
pub(super) fn overview_lines(review: &NamingReview, width: usize) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![Line::from(Span::styled(HEADING, bold))];
    for row in &review.rows {
        lines.push(Line::from(Span::styled(
            row_heading(row, review.rows.len()),
            bold,
        )));
        for (kind, field) in [
            (NamingFieldKind::Branch, &row.branch),
            (NamingFieldKind::Worktree, &row.worktree),
        ] {
            let style = if field.error.is_some() {
                Style::default().fg(Color::Red)
            } else {
                Style::default()
            };
            lines.extend(labelled(
                "  ",
                kind_label(kind),
                &field.value,
                field_tag(field).as_deref(),
                width,
                style,
            ));
            lines.extend(field_problems(field, width));
        }
        lines.extend(labelled("  ", "Path", &row.destination, None, width, dim));
    }
    lines
}

/// The list the editor scrolls, where the selection sits in it, and where
/// the text cursor goes while a field is being edited.
struct EditorBody {
    lines: Vec<Line<'static>>,
    /// The selection's repository heading row, and the first and last
    /// list rows of the selected field (with its warnings and errors).
    selected: (usize, usize, usize),
    /// (list row, column) of the text cursor.
    cursor: Option<(usize, usize)>,
}

/// The single row a field being edited occupies: the text scrolled
/// horizontally so the cursor is always inside it.
fn editing_line(label: &str, editor: &TextEdit, width: usize) -> (Line<'static>, usize) {
    let room = width.saturating_sub(LABEL_COLS).max(1);
    let before = editor.text[..editor.cursor].width();
    let skip = (before + 1).saturating_sub(room);
    let mut shown = String::new();
    let mut col = 0;
    for ch in editor.text.chars() {
        let w = ch.width().unwrap_or(0);
        if col >= skip && col + w - skip <= room {
            shown.push(ch);
        }
        col += w;
    }
    let line = Line::from(vec![
        Span::styled(
            format!("▸ {label:<10}"),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{shown:<room$}"),
            Style::default()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::UNDERLINED),
        ),
    ]);
    (line, LABEL_COLS + before - skip)
}

fn editor_body(state: &NamingEditorState, width: usize) -> EditorBody {
    let review = &state.request.review;
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected = (0, 0, 0);
    let mut cursor = None;
    for (index, row) in review.rows.iter().enumerate() {
        if index > 0 {
            lines.push(Line::from(""));
        }
        let heading_at = lines.len();
        lines.push(Line::from(vec![
            Span::styled(row_heading(row, review.rows.len()), bold),
            Span::styled(format!("  {}/{}", index + 1, review.rows.len()), dim),
        ]));
        for (kind, field) in [
            (NamingFieldKind::Branch, &row.branch),
            (NamingFieldKind::Worktree, &row.worktree),
        ] {
            let is_selected = index == state.row && kind == state.field;
            let start = lines.len();
            match (is_selected, state.editor.as_ref()) {
                (true, Some(editor)) => {
                    let (line, col) = editing_line(kind_label(kind), editor, width);
                    cursor = Some((lines.len(), col));
                    lines.push(line);
                }
                _ => {
                    let mut style = if field.error.is_some() {
                        Style::default().fg(Color::Red)
                    } else if field.editable {
                        Style::default()
                    } else {
                        Style::default().fg(Color::Gray)
                    };
                    if is_selected {
                        style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
                    }
                    let mut tag = field_tag(field);
                    if !field.editable {
                        tag = Some(match tag {
                            Some(tag) => format!("{tag} · read-only"),
                            None => "read-only".to_string(),
                        });
                    }
                    lines.extend(labelled(
                        if is_selected { "▸ " } else { "  " },
                        kind_label(kind),
                        &field.value,
                        tag.as_deref(),
                        width,
                        style,
                    ));
                }
            }
            lines.extend(field_problems(field, width));
            if is_selected {
                selected = (heading_at, start, lines.len().saturating_sub(1));
            }
        }
        lines.extend(labelled("  ", "Parent", &row.parent, None, width, dim));
        lines.extend(labelled("  ", "Path", &row.destination, None, width, dim));
    }
    EditorBody {
        lines,
        selected,
        cursor,
    }
}

/// The pinned footer, most important first: what the keys do now, what is
/// selected, then Layer 2's full hint line. The caller drops from the end
/// when the terminal is short.
fn editor_footer(state: &NamingEditorState, width: usize) -> (Vec<Line<'static>>, usize) {
    let review = &state.request.review;
    let dim = Style::default().fg(Color::DarkGray);
    let mut required = Vec::new();
    let problems = review
        .rows
        .iter()
        .flat_map(|row| [&row.branch, &row.worktree])
        .filter(|field| field.error.is_some())
        .count();
    if problems > 0 {
        required.push(Line::from(Span::styled(
            format!(
                "✗ {problems} name{} need{} attention",
                if problems == 1 { "" } else { "s" },
                if problems == 1 { "s" } else { "" },
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    let keys = if state.awaiting {
        "Saving…".to_string()
    } else if width < 36 {
        if state.editor.is_some() {
            "[Enter] Save  [Esc] Undo".into()
        } else if state.selected().is_some_and(|field| field.editable) {
            "[Enter] Edit  [d] Done  [Esc] Back".into()
        } else {
            "Read-only  [d] Done  [Esc] Back".into()
        }
    } else if state.editor.is_some() {
        "[Enter] Save field   [Esc] Discard edit   [←/→] Move cursor".to_string()
    } else {
        let edit = if state.selected().is_some_and(|field| field.editable) {
            "[Enter] Edit field"
        } else {
            "[Enter] (read-only)"
        };
        format!(
            "{edit}   [d] {}   [Esc] Back to review",
            state.request.done_label
        )
    };
    required.extend(
        wrap_words(&keys, width, "", "  ")
            .into_iter()
            .map(|row| Line::from(Span::styled(row, Style::default().fg(Color::Cyan)))),
    );
    let mut optional = Vec::new();
    if let Some(row) = review.rows.get(state.row) {
        let field = match state.field {
            NamingFieldKind::Branch => &row.branch,
            NamingFieldKind::Worktree => &row.worktree,
        };
        let mut about = format!(
            "{} › {}",
            row_heading(row, review.rows.len()),
            kind_label(state.field)
        );
        if !field.editable {
            about.push_str(" is read-only");
            if let Some(note) = &field.note {
                about.push_str(&format!(" ({note})"));
            }
        }
        optional.extend(
            wrap_words(&about, width, "", "  ")
                .into_iter()
                .map(|row| Line::from(Span::styled(row, Style::default().fg(Color::Gray)))),
        );
    }
    optional.extend(
        wrap_words(
            if state.editor.is_some() {
                "Ctrl-C cancels the command"
            } else {
                "↑/↓ select · PgUp/PgDn scroll · Ctrl-C cancel"
            },
            width,
            "",
            "",
        )
        .into_iter()
        .map(|row| Line::from(Span::styled(row, dim))),
    );
    let required_len = required.len();
    required.extend(optional);
    (required, required_len)
}

/// Shorten `text` to `width` columns with a trailing ellipsis.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        if out.width() + ch.width().unwrap_or(0) + 1 > width {
            break;
        }
        out.push(ch);
    }
    format!("{out}…")
}

/// The editor modal: a scrollable list of every repository's fields over a
/// footer that is always on screen. Writes the scroll it used back to
/// `state.scroll` so it can be echoed to Layer 2.
pub(crate) fn render_naming_editor(state: &NamingEditorState, area: Rect, frame: &mut Frame) {
    let width = MAX_WIDTH
        .min(area.width.saturating_sub(2))
        .max(area.width.min(20));
    let text_w = width.saturating_sub(4).max(1) as usize;
    let body = editor_body(state, text_w);
    let (mut footer, required) = editor_footer(state, text_w);

    // Inside the frame (4 rows): the list, one status row (blank, or the
    // scroll position) and the footer. A short terminal drops the optional
    // footer rows first so one repository's rows stay, then the footer
    // itself shrinks so at least one does.
    let max_inner = area.height.saturating_sub(2 + 4) as usize;
    let min_body = MIN_BODY_ROWS.min(body.lines.len());
    while footer.len() > required && 1 + footer.len() + min_body > max_inner {
        footer.pop();
    }
    footer.truncate(max_inner.saturating_sub(2));
    let footer_rows = 1 + footer.len();
    let body_h = max_inner.saturating_sub(footer_rows);
    let fits = body.lines.len() <= body_h;
    let inner_h = body.lines.len().min(body_h) + footer_rows;

    // Keep the selection in view with its repository's heading when both
    // fit, else the field itself (its first row when even that is taller
    // than the window); clamp a remembered scroll that no longer fits.
    let max_scroll = body.lines.len().saturating_sub(body_h);
    let mut scroll = state.scroll.get().min(max_scroll);
    let (heading, field_start, end) = body.selected;
    let start = if end + 1 - heading <= body_h {
        heading
    } else {
        field_start
    };
    state.page_rows.set(body_h.saturating_sub(1).max(1));
    if !state.inspecting && end >= scroll + body_h {
        scroll = (end + 1).saturating_sub(body_h);
    }
    if !state.inspecting && start < scroll {
        scroll = start;
    }
    if let Some((line, _)) = body.cursor {
        if line >= scroll + body_h {
            scroll = (line + 1).saturating_sub(body_h);
        }
    }
    let scroll = scroll.min(max_scroll);
    state.scroll.set(scroll);

    let title = fit(&state.request.title, width.saturating_sub(4) as usize);
    let dialog_area = dialogs::centered_fixed(width, inner_h as u16 + 4, area);
    let inner = dialogs::render_dialog_frame(&title, Color::Cyan, dialog_area, frame);
    let body_rows = (inner.height as usize).saturating_sub(footer_rows) as u16;
    let body_area = Rect {
        height: body_rows,
        ..inner
    };
    let visible: Vec<Line> = body
        .lines
        .iter()
        .skip(scroll)
        .take(body_rows as usize)
        .cloned()
        .collect();
    frame.render_widget(Paragraph::new(visible), body_area);

    let mut pinned = Vec::new();
    if !fits {
        let shown_to = (scroll + body_rows as usize).min(body.lines.len());
        let mut marks = String::new();
        if scroll > 0 {
            marks.push('▲');
        }
        if shown_to < body.lines.len() {
            marks.push('▼');
        }
        pinned.push(Line::from(Span::styled(
            fit(
                &format!(
                    "{marks} lines {}–{shown_to} of {} · PgUp/PgDn",
                    scroll + 1,
                    body.lines.len()
                ),
                text_w,
            ),
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        pinned.push(Line::from(""));
    }
    pinned.extend(footer);
    frame.render_widget(
        Paragraph::new(pinned),
        Rect {
            y: inner.y + body_rows,
            height: inner.height.saturating_sub(body_rows),
            ..inner
        },
    );

    if let Some((line, col)) = body.cursor {
        if line >= scroll && line < scroll + body_rows as usize && col < text_w {
            frame.set_cursor_position(Position::new(
                inner.x + col as u16,
                inner.y + (line - scroll) as u16,
            ));
        }
    }
}
