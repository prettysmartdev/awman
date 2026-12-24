//! Dialogs that take something from the user: a line, a block of text, a
//! choice from a list, a config edit.
//!
//! Split out of `render/dialog.rs` by WI 0114 F-51: one `render_*` per
//! dialog variant, so the 1,700-line `match` in `render_dialog` is one call
//! per arm.

use super::super::*;
use crate::frontend::tui::dialogs;
use crate::frontend::tui::text_edit::TextEdit;

pub(crate) fn render_text_input(
    title: &str,
    prompt: &str,
    editor: &TextEdit,
    area: Rect,
    frame: &mut Frame,
) {
    use crate::frontend::render_helpers::{terminal_safe_line, terminal_safe_text};
    let dialog_w = area.width.min(84);
    let prompt = terminal_safe_text(prompt);
    let prompt_lines =
        super::review::prose_rows(&prompt, dialog_w.saturating_sub(4).max(1) as usize);
    let dialog_h = (prompt_lines.len().min(u16::MAX as usize) as u16)
        .saturating_add(9)
        .min(area.height);
    let inner = dialogs::render_dialog_frame(
        &terminal_safe_line(title),
        Color::Cyan,
        dialogs::centered_fixed(dialog_w, dialog_h, area),
        frame,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let hint_h = u16::from(inner.height > 1);
    let input_h = if inner.height >= 5 { 3 } else { 1 };
    let prompt_h = inner.height.saturating_sub(hint_h + input_h);
    frame.render_widget(
        Paragraph::new(prompt_lines.join("\n")).style(Style::default().fg(Color::Gray)),
        Rect {
            height: prompt_h,
            ..inner
        },
    );
    let input_area = Rect {
        y: inner.y + prompt_h,
        height: input_h,
        ..inner
    };
    let input_inner = if input_h == 3 {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let rect = block.inner(input_area);
        frame.render_widget(block, input_area);
        rect
    } else {
        input_area
    };
    // Keep the editing cursor visible when retained/rejected text exceeds the field width.
    let before = terminal_safe_line(&editor.text[..editor.cursor]);
    let mut offset = 0;
    let mut cursor_w = unicode_width::UnicodeWidthStr::width(before.as_str());
    for ch in before.chars() {
        if cursor_w < input_inner.width as usize {
            break;
        }
        cursor_w = cursor_w.saturating_sub(unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0));
        offset += ch.len_utf8();
    }
    let safe = terminal_safe_line(&editor.text);
    let visible = safe.get(offset..).unwrap_or_default();
    frame.render_widget(
        Paragraph::new(visible).style(Style::default().fg(Color::White)),
        input_inner,
    );
    if hint_h > 0 {
        let hint = if title == dialogs::NEW_TAB_DIALOG_TITLE {
            "[Enter] submit  [Esc] cancel"
        } else {
            "[Enter] submit  [Esc] cancel  [Ctrl-C] interrupt"
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
            Rect {
                y: inner.y + inner.height - 1,
                height: 1,
                ..inner
            },
        );
    }
    if input_inner.width > 0 && input_inner.height > 0 {
        frame.set_cursor_position(Position::new(
            input_inner.x + (cursor_w as u16).min(input_inner.width - 1),
            input_inner.y,
        ));
    }
}

/// A masked single-line prompt: one `•` per typed character, nothing else of
/// the value reaches the screen (WI 0149). Typing is append-only.
pub(crate) fn render_secret_input(
    title: &str,
    prompt: &str,
    buffer: &dialogs::SecretBuffer,
    area: Rect,
    frame: &mut Frame,
) {
    let dialog_w = area
        .width
        .saturating_sub(8)
        .clamp(50, 80)
        .min(area.width.saturating_sub(2));
    // Wrapped to the dialog, so a long prompt grows the dialog instead of
    // running under the input box.
    let prompt_rows = super::review::prose_rows(prompt, dialog_w.saturating_sub(4) as usize);
    let prompt_lines = prompt_rows.len() as u16;
    // Frame (4), blank, input box (3), blank, hint.
    let dialog_h = (prompt_lines + 10).min(area.height);
    let dialog_area = dialogs::centered_fixed(dialog_w, dialog_h, area);
    let inner = dialogs::render_dialog_frame(title, Color::Cyan, dialog_area, frame);
    let prompt_lines = prompt_lines.min(inner.height.saturating_sub(4));
    frame.render_widget(
        Paragraph::new(prompt_rows.join("\n")).style(Style::default().fg(Color::Gray)),
        Rect {
            height: prompt_lines,
            ..inner
        },
    );
    let input_area = Rect {
        y: inner.y + prompt_lines + 1,
        height: 3,
        ..inner
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let input_inner = input_block.inner(input_area);
    frame.render_widget(input_block, input_area);
    let shown = buffer
        .len()
        .min(input_inner.width.saturating_sub(1) as usize);
    frame.render_widget(
        Paragraph::new("•".repeat(shown)).style(Style::default().fg(Color::White)),
        input_inner,
    );
    let hint_y = input_area.y + input_area.height + 1;
    if hint_y < inner.y + inner.height {
        frame.render_widget(
            Paragraph::new("  [Enter] submit   [Esc] cancel")
                .style(Style::default().fg(Color::DarkGray)),
            Rect {
                y: hint_y,
                height: 1,
                ..inner
            },
        );
    }
    frame.set_cursor_position(Position::new(input_inner.x + shown as u16, input_inner.y));
}

pub(crate) fn render_multiline_input(
    title: &str,
    prompt: &str,
    editor: &TextEdit,
    area: Rect,
    frame: &mut Frame,
) {
    let dialog_area = dialogs::centered_rect(70, 60, area);
    let inner = dialogs::render_dialog_frame(title, Color::Cyan, dialog_area, frame);

    // Layout: prompt lines, 1-row gap, bordered textarea, 1-row gap, hint.
    let prompt_lines = prompt.lines().count() as u16;
    let prompt_area = Rect {
        height: prompt_lines,
        ..inner
    };
    frame.render_widget(
        Paragraph::new(prompt).style(Style::default().fg(Color::Gray)),
        prompt_area,
    );

    // Textarea with a visible border.
    let textarea_y = inner.y + prompt_lines + 1;
    let hint_reserve: u16 = 2; // 1-row gap + 1-row hint
    let textarea_h = inner
        .height
        .saturating_sub(prompt_lines + 1 + hint_reserve)
        .max(3);
    let textarea_area = Rect {
        x: inner.x,
        y: textarea_y,
        width: inner.width,
        height: textarea_h,
    };
    render_textarea(editor, textarea_area, frame);

    // Hint row below the textarea.
    let hint_y = textarea_area.y + textarea_area.height + 1;
    if hint_y < inner.y + inner.height {
        let hint_area = Rect {
            y: hint_y,
            height: 1,
            ..inner
        };
        frame.render_widget(
            Paragraph::new("  [Ctrl+Enter / Ctrl+S] submit   [Enter] newline   [Esc] cancel")
                .style(Style::default().fg(Color::DarkGray)),
            hint_area,
        );
    }
}

/// A bordered multiline text field with its cursor, scrolled to keep the
/// cursor in view.
pub(crate) fn render_textarea(editor: &TextEdit, textarea_area: Rect, frame: &mut Frame) {
    let textarea_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let textarea_inner = textarea_block.inner(textarea_area);
    frame.render_widget(textarea_block, textarea_area);

    // Render editor text inside the bordered textarea with wrapping.
    let inner_w = textarea_inner.width as usize;
    let inner_h = textarea_inner.height as usize;
    editor.set_page_rows(inner_h);

    // Rendering and navigation use the same word-wrapped byte ranges.
    let layout = editor.wrapped(inner_w);
    let (cursor_visual_row, cursor_visual_col) = layout.cursor_position(editor.cursor);

    // Scroll to keep cursor visible.
    let scroll_offset = if cursor_visual_row >= inner_h {
        cursor_visual_row - inner_h + 1
    } else {
        0
    };

    // Render visible lines.
    let visible: Vec<Line> = (0..layout.rows.len())
        .skip(scroll_offset)
        .take(inner_h)
        .map(|row| Line::from(layout.line(row)))
        .collect();
    frame.render_widget(
        Paragraph::new(visible).style(Style::default().fg(Color::White)),
        textarea_inner,
    );

    // Place the cursor at the correct visual position.
    let display_row = cursor_visual_row.saturating_sub(scroll_offset);
    let cx =
        textarea_inner.x + (cursor_visual_col as u16).min(textarea_inner.width.saturating_sub(1));
    let cy = textarea_inner.y + display_row as u16;
    if cx < textarea_inner.x + textarea_inner.width && cy < textarea_inner.y + textarea_inner.height
    {
        frame.set_cursor_position(Position::new(cx, cy));
    }
}

pub(crate) fn render_list_picker(
    title: &str,
    items: &[String],
    selected: usize,
    area: Rect,
    frame: &mut Frame,
) {
    // Width fits the longest item plus margin/prefix; height fits up
    // to all items plus a hint, capped to the terminal area.
    let max_item_w = items
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.as_str()))
        .max()
        .unwrap_or(0) as u16;
    let title_w = unicode_width::UnicodeWidthStr::width(title) as u16 + 4;
    let width = (max_item_w + 8)
        .max(title_w)
        .max(50)
        .min(area.width.saturating_sub(4));
    let body_h = items.len() as u16 + 1; // +1 for the hint row
    let height = (body_h + 4).min(area.height.saturating_sub(2)).max(7);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let inner = dialogs::render_dialog_frame(title, Color::Cyan, dialog_area, frame);
    // Reserve last row for the hint.
    let list_h = inner.height.saturating_sub(1);
    let list_area = Rect {
        height: list_h,
        ..inner
    };
    // Window items so the selection stays visible when the list is
    // taller than the dialog.
    let visible = list_h as usize;
    let start = selected
        .saturating_sub(visible.saturating_sub(1))
        .min(items.len().saturating_sub(visible).max(0));
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(i, item)| {
            let prefix = if i == selected { "▸ " } else { "  " };
            let style = if i == selected {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            Line::from(Span::styled(format!("{prefix}{item}"), style))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), list_area);
    let hint_area = Rect {
        y: inner.y + list_h,
        height: 1,
        ..inner
    };
    frame.render_widget(
        Paragraph::new("  [↑/↓] navigate   [Enter] select   [Esc] cancel")
            .style(Style::default().fg(Color::DarkGray)),
        hint_area,
    );
}

/// Render `text` with a visible `|` cursor at byte offset `cursor`, windowed
/// to at most `max` terminal columns so the cursor never scrolls out of a narrow
/// table cell. `…` marks clipped content on either side.
pub(crate) fn cursor_window(text: &str, cursor: usize, max: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if max == 0 {
        return String::new();
    }
    let cursor = cursor.min(text.len());
    let mut with_cursor = String::with_capacity(text.len() + 1);
    with_cursor.push_str(&text[..cursor]);
    with_cursor.push('|');
    with_cursor.push_str(&text[cursor..]);
    if UnicodeWidthStr::width(with_cursor.as_str()) <= max {
        return with_cursor;
    }
    if max == 1 {
        return "|".into();
    }
    let mut start = cursor;
    let mut before_width = 0;
    for (index, ch) in text[..cursor].char_indices().rev() {
        let width = ch.width().unwrap_or(0);
        if before_width + width > max.saturating_sub(3) {
            break;
        }
        start = index;
        before_width += width;
    }
    let mut window = String::new();
    if start > 0 {
        window.push('…');
    }
    window.push_str(&text[start..cursor]);
    window.push('|');
    let mut used = UnicodeWidthStr::width(window.as_str());
    let mut end = cursor;
    for (index, ch) in text[cursor..].char_indices() {
        let width = ch.width().unwrap_or(0);
        let next = cursor + index + ch.len_utf8();
        if used + width + usize::from(next < text.len()) > max {
            break;
        }
        window.push(ch);
        used += width;
        end = next;
    }
    if end < text.len() && used < max {
        window.push('…');
    }
    window
}

/// Render the config show dialog using a Ratatui `Table` widget.
///
/// The popup takes 90% of the terminal in both dimensions. The bottom pane
/// shows the full (wrapped) value of the selected row — or the inline editor
/// or the Ctrl+N add-mapping prompt — so long values are never lost to cell
/// truncation.
pub(crate) fn render_config_show(state: &dialogs::ConfigShowState, area: Rect, frame: &mut Frame) {
    render_config_table(state, None, &state.inspector, area, frame);
}

/// Shared config table, optionally scoped to a project draft.
pub(crate) fn render_config_table(
    state: &dialogs::ConfigShowState,
    project: Option<&str>,
    inspector: &dialogs::ConfigInspector,
    area: Rect,
    frame: &mut Frame,
) {
    let popup = dialogs::centered_rect(90, 90, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(project.map_or_else(
            || " awman config ".to_string(),
            |name| format!(" {name} · Project settings "),
        ))
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // ── Bottom pane content, computed first so its height can flex ──────
    use crate::data::config::show::ConfigRowKind;
    use crate::frontend::tui::dialogs::config_edit;
    let editing_value = state.editing && state.new_entry.is_none();
    let edit_buffer = || {
        let text = &state.editor.text;
        let cursor = state.editor.cursor.min(text.len());
        format!("{}|{}", &text[..cursor], &text[cursor..])
    };
    // The add-entry lines name the header the entry goes under and the scope
    // it will be written to, as the inline editor does: Ctrl+N writes to
    // whichever column is selected.
    let scope = if project.is_some() {
        "project draft"
    } else if state.edit_column == 0 {
        "global"
    } else {
        "repo"
    };
    let header = state.selected_header().map(|(_, row)| row);
    let header_field = header.map(|row| row.field.as_str()).unwrap_or_default();
    let header_meta = header.map(|row| row.meta.clone()).unwrap_or_default();
    let noun = config_edit::noun(&header_meta);
    let or = |text: &str, empty: &str| {
        if text.is_empty() {
            empty.to_string()
        } else {
            text.to_string()
        }
    };
    let (mut detail_text, format_hint): (String, Option<String>) = match &state.new_entry {
        Some(dialogs::NewMapEntryPhase::Key) => (
            format!(
                "  New {header_field} entry ({scope}) \u{2014} name: {}",
                edit_buffer()
            ),
            Some(config_edit::member_name_format()),
        ),
        Some(dialogs::NewMapEntryPhase::Value { key }) => (
            format!(
                "  {}{key} ({scope}) = {}",
                header
                    .and_then(|row| row.shape.child_prefix())
                    .unwrap_or_default(),
                edit_buffer()
            ),
            Some(config_edit::member_value_format(&header_meta)),
        ),
        Some(dialogs::NewMapEntryPhase::ListEntry) => (
            format!("  New {header_field} {noun} ({scope}): {}", edit_buffer()),
            Some(config_edit::ENTRY_FORMAT.to_string()),
        ),
        None => match state.rows.get(state.selected) {
            Some(row) if editing_value => (
                format!("  {} ({scope}) = {}", row.field, edit_buffer()),
                if row.shape == ConfigRowKind::ListEntry {
                    Some(config_edit::ENTRY_FORMAT.to_string())
                } else {
                    row.meta.format_help.clone().or(row.value_hint.clone())
                },
            ),
            // Project settings: the draft, the saved effective value and its
            // provenance are three different things, labelled as such.
            Some(row) if project.is_some() => {
                let mut text = format!(
                    "  {}\n  draft: {}\n  saved effective: {} (from {})",
                    row.field,
                    or(&row.repo, "not set"),
                    or(&row.effective, "none"),
                    row.global
                );
                for line in config_edit::meta_lines(&row.meta, state.context_pending) {
                    text.push_str("\n  ");
                    text.push_str(&line);
                }
                (text, row.value_hint.clone())
            }
            Some(row) => {
                let full = if state.edit_column == 0 {
                    &row.global
                } else {
                    &row.repo
                };
                let full = if full.is_empty() {
                    &row.effective
                } else {
                    full
                };
                let text = if full.is_empty() {
                    format!("  {} (no value set)", row.field)
                } else {
                    format!("  {} = {full}", row.field)
                };
                let mut text = if row.read_only {
                    format!("{text}  [read-only]")
                } else {
                    text
                };
                for line in config_edit::meta_lines(&row.meta, false) {
                    text.push_str("\n  ");
                    text.push_str(&line);
                }
                (
                    text,
                    row.meta.format_help.clone().or(row.value_hint.clone()),
                )
            }
            None => (String::new(), None),
        },
    };

    if state.editing {
        // All input phases need a cursor viewport, including new members
        // without a table cell. Include the label so long keys cannot hide it.
        let label_len = detail_text
            .len()
            .saturating_sub(state.editor.text.len() + 1);
        detail_text = format!(
            "{}\n{}",
            &detail_text[..label_len],
            cursor_window(
                &state.editor.text,
                state.editor.cursor,
                inner.width as usize,
            )
        );
    }

    // The detail pane grows with its content (wrapped at the popup width) up
    // to a third of the popup, so long values stay fully readable.
    let detail_lines = Paragraph::new(detail_text.clone())
        .wrap(ratatui::widgets::Wrap { trim: false })
        .line_count(inner.width.max(1))
        .min(u16::MAX as usize) as u16;
    let max_detail = (inner.height / 3).max(2);
    let detail_height = detail_lines.clamp(2, max_detail);
    let hint_height = (inner.height / 3).clamp(2, 8);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(detail_height),
            Constraint::Length(hint_height),
        ])
        .split(inner);
    let table_area = chunks[0];
    let detail_area = chunks[1];
    let hint_area = chunks[2];

    // Column widths mirror the `widths` constraints below (34/22/22/22),
    // minus the 3 single-cell gaps ratatui inserts between the 4 columns.
    // Cell values are truncated to these widths so long values don't
    // overflow; the Field column gets the largest share because dotted
    // names of expanded map/list members are the longest.
    let usable = table_area.width.saturating_sub(3) as u32;
    let field_w = (usable * 34 / 100) as usize;
    let col_w = (usable * 22 / 100) as usize;

    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let header = Row::new(vec![
        Cell::from("Field").style(header_style),
        Cell::from(if project.is_some() {
            "Source"
        } else {
            "Global"
        })
        .style(header_style),
        Cell::from(if project.is_some() {
            "Project draft"
        } else {
            "Repo"
        })
        .style(header_style),
        Cell::from(if project.is_some() {
            "Effective (saved)"
        } else {
            "Effective"
        })
        .style(header_style),
    ])
    .height(1);

    // Window rows so the selection stays visible when the table has more
    // rows than fit (e.g. expanded map members),
    // mirroring the ListPicker windowing pattern above.
    let row_height = if project.is_some() && table_area.height >= 16 {
        2
    } else {
        1
    };
    let visible = (table_area.height.saturating_sub(1) / row_height) as usize;
    let start = state
        .selected
        .saturating_sub(visible.saturating_sub(1))
        .min(state.rows.len().saturating_sub(visible));

    let rows: Vec<Row> = state
        .rows
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(i, row)| {
            let is_selected = i == state.selected;
            let cell_editing = is_selected && editing_value;

            let gval = if cell_editing && state.edit_column == 0 {
                cursor_window(&state.editor.text, state.editor.cursor, col_w)
            } else {
                sidebar::truncate_path(&config_edit::cell_text(&row.global), col_w)
            };
            let rval = if cell_editing && state.edit_column == 1 {
                cursor_window(&state.editor.text, state.editor.cursor, col_w)
            } else {
                sidebar::truncate_path(&config_edit::cell_text(&row.repo), col_w)
            };

            let (gcell, rcell) = if is_selected && !state.editing {
                let col_style = Style::default().fg(Color::Black).bg(Color::White);
                if state.edit_column == 0 {
                    (Cell::from(gval).style(col_style), Cell::from(rval))
                } else {
                    (Cell::from(gval), Cell::from(rval).style(col_style))
                }
            } else if cell_editing {
                let edit_style = Style::default().fg(Color::Black).bg(Color::Green);
                if state.edit_column == 0 {
                    (Cell::from(gval).style(edit_style), Cell::from(rval))
                } else {
                    (Cell::from(gval), Cell::from(rval).style(edit_style))
                }
            } else {
                (Cell::from(gval), Cell::from(rval))
            };

            let r = Row::new(vec![
                Cell::from(sidebar::truncate_path(
                    &config_edit::cell_text(&row.field),
                    field_w,
                )),
                gcell,
                rcell,
                Cell::from(sidebar::truncate_path(
                    &config_edit::cell_text(&row.effective),
                    col_w,
                )),
            ])
            .height(row_height);
            if is_selected {
                r.style(Style::default().fg(Color::White).bg(Color::DarkGray))
            } else if row.read_only {
                r.style(Style::default().fg(Color::DarkGray))
            } else {
                r
            }
        })
        .collect();

    let widths = [
        Constraint::Percentage(34),
        Constraint::Percentage(22),
        Constraint::Percentage(22),
        Constraint::Percentage(22),
    ];
    let table = Table::new(rows, widths).header(header);
    frame.render_widget(table, table_area);

    let detail_style = if state.editing {
        Style::default().fg(Color::Green)
    } else {
        Style::default().fg(Color::Gray)
    };
    let max_offset = (detail_lines as usize).saturating_sub(detail_area.height as usize);
    inspector.max_offset.set(max_offset);
    inspector.page_rows.set(detail_area.height as usize);
    let offset = if state.editing {
        max_offset
    } else {
        inspector.offset.get().min(max_offset)
    };
    inspector.offset.set(offset);
    frame.render_widget(
        Paragraph::new(detail_text)
            .style(detail_style)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        detail_area,
    );

    // Hint pane: one line with the rejection reason (when the last save
    // attempt failed) or the field's expected value format, one line with
    // the active key bindings.
    let mut hint_lines: Vec<Line> = Vec::new();
    hint_lines.push(match &state.error {
        Some(reason) => Line::from(Span::styled(
            format!("  ✗ {reason}"),
            Style::default().fg(Color::Red),
        )),
        None => Line::from(Span::styled(
            match format_hint {
                Some(hint) => format!("  {hint}"),
                None => String::new(),
            },
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )),
    });
    let key = |k: &str| Span::styled(k.to_string(), Style::default().fg(Color::Yellow));
    hint_lines.push(match &state.new_entry {
        Some(dialogs::NewMapEntryPhase::Key) => Line::from(vec![
            Span::styled("  New entry name", Style::default().fg(Color::Green)),
            Span::raw("  |  "),
            key("Enter"),
            Span::raw("=next  "),
            key("Esc"),
            Span::raw("=cancel"),
        ]),
        Some(dialogs::NewMapEntryPhase::Value { .. }) => Line::from(vec![
            Span::styled("  New entry value", Style::default().fg(Color::Green)),
            Span::raw("  |  "),
            key("Enter"),
            Span::raw(if project.is_some() {
                "=add to draft  "
            } else {
                "=save entry  "
            }),
            key("Esc"),
            Span::raw("=cancel"),
        ]),
        Some(dialogs::NewMapEntryPhase::ListEntry) => Line::from(vec![
            Span::styled("  New entry", Style::default().fg(Color::Green)),
            Span::raw("  |  "),
            key("Enter"),
            Span::raw("=save entry  "),
            key("Esc"),
            Span::raw("=cancel"),
        ]),
        None if state.editing => Line::from(vec![
            Span::styled("  Editing", Style::default().fg(Color::Green)),
            Span::raw("  |  "),
            key("Enter"),
            Span::raw("=save  "),
            key("Esc"),
            Span::raw("=cancel  "),
            key("\u{2190}\u{2192}"),
            Span::raw("=cursor  "),
            key("Home/End"),
            Span::raw("=jump"),
        ]),
        None => {
            // The row's shape and Layer 2's capabilities decide what is
            // offered; nothing is advertised that the row does not allow.
            let selected = state.rows.get(state.selected);
            let mut spans = vec![
                key("  \u{2191}\u{2193}"),
                Span::raw("=row  "),
                key("PgUp/PgDn"),
                Span::raw("=page  "),
                key("\u{2190}\u{2192}"),
                Span::raw("=col  "),
            ];
            let header_shape = selected.is_some_and(|row| row.shape.is_header());
            if !header_shape && selected.is_some_and(|row| !row.read_only) {
                spans.push(key("Enter/e"));
                spans.push(Span::raw("=edit  "));
            }
            if state.add_allowed() {
                match selected.map(|row| &row.shape) {
                    Some(ConfigRowKind::ListHeader { .. } | ConfigRowKind::ListEntry) => {
                        spans.push(key("Ctrl+N"));
                        spans.push(Span::raw(format!("=add {scope} {noun}  ")));
                    }
                    _ => {
                        spans.push(key("Ctrl+N"));
                        spans.push(Span::raw(format!("=add {scope} entry  ")));
                    }
                }
            }
            if state.entry_remove_allowed() {
                spans.push(key("d"));
                spans.push(Span::raw(format!("=remove {scope} entry  ")));
            }
            if state.unset_allowed() {
                spans.push(key("u"));
                spans.push(Span::raw(format!("=remove {scope} override  ")));
            }
            spans.push(key("Alt+PgUp/PgDn"));
            spans.push(Span::raw("=inspect  "));
            spans.push(key("Esc"));
            spans.push(Span::raw("=close"));
            Line::from(spans)
        }
    });
    if let (Some(keys), true) = (&state.key_hints, project.is_some()) {
        hint_lines[1] = Line::from(format!(" {keys}"));
    }
    let keys = Paragraph::new(hint_lines.pop().unwrap_or_default())
        .wrap(ratatui::widgets::Wrap { trim: false });
    let key_rows =
        (keys.line_count(hint_area.width.max(1)) as u16).min(hint_area.height.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(hint_lines).wrap(ratatui::widgets::Wrap { trim: false }),
        Rect::new(
            hint_area.x,
            hint_area.y,
            hint_area.width,
            hint_area.height.saturating_sub(key_rows),
        ),
    );
    frame.render_widget(
        keys,
        Rect::new(
            hint_area.x,
            hint_area.bottom().saturating_sub(key_rows),
            hint_area.width,
            key_rows,
        ),
    );
}

#[cfg(test)]
mod config_viewport_tests {
    use super::cursor_window;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn cursor_windows_keep_a_cursor_with_wide_characters_and_tiny_widths() {
        let text = "日本語abcdef日本語";
        for cursor in text.char_indices().map(|(n, _)| n).chain([text.len()]) {
            for width in 1..20 {
                let window = cursor_window(text, cursor, width);
                assert!(
                    window.contains('|'),
                    "cursor={cursor}, width={width}: {window}"
                );
                assert!(window.width() <= width, "{window}");
            }
        }
    }
}
