//! Project strip and creation wizard. All paths and validation are supplied
//! by command-owned projections/results, never rediscovered by the renderer.
use super::*;
use crate::data::instance_snapshot::{ProjectEntryStatus, ProjectsProjection};
use crate::frontend::tui::dialogs::project_wizard::Page;

/// The plus has its own pinned slot. The project viewport follows the
/// highlight (or active project), so overflow never strands either target.
pub fn strip_viewport(
    total: usize,
    height: u16,
    selecting: bool,
    target: usize,
) -> (usize, usize, u16) {
    let cell_height = if height >= 6 { 3 } else { 1 };
    let reserved = if selecting {
        cell_height.min(height)
    } else {
        0
    };
    let count = ((height.saturating_sub(reserved) / cell_height) as usize).min(total);
    let start = target
        .saturating_add(1)
        .saturating_sub(count)
        .min(total.saturating_sub(count));
    (start, count, cell_height)
}

pub(super) fn render_strip(app: &App, area: Rect, frame: &mut Frame) {
    let projection = &app.projects.projection;
    let selecting = app.projects.highlight.is_some();
    let active = projection
        .entries
        .iter()
        .position(|e| e.id == projection.selected)
        .unwrap_or(0);
    let target = app.projects.highlight.unwrap_or(active);
    let (start, count, height) = strip_viewport(
        projection.entries.len(),
        area.height,
        selecting,
        target.min(projection.entries.len().saturating_sub(1)),
    );
    for (position, index) in (start..start + count).enumerate() {
        let entry = &projection.entries[index];
        let highlighted = app.projects.highlight == Some(index);
        let active = entry.id == projection.selected;
        let color = if highlighted {
            Color::Yellow
        } else if active {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let attention = entry.attention > 0 || !matches!(entry.status, ProjectEntryStatus::Ready);
        let label = format!(
            "{}{}{}",
            if active { "•" } else { "" },
            entry.abbreviation,
            if attention { "!" } else { "" }
        );
        let style = Style::default().fg(color).add_modifier(if active {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
        let style = if highlighted {
            style.bg(Color::DarkGray)
        } else {
            style
        };
        let rect = Rect::new(
            area.x,
            area.y + position as u16 * height,
            area.width,
            height,
        );
        if height == 3 && area.width >= 3 {
            frame.render_widget(
                Paragraph::new(label).centered().style(style).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(style),
                ),
                rect,
            );
        } else {
            frame.render_widget(Paragraph::new(label).style(style), rect);
        }
    }
    if selecting && area.height > 0 {
        let style = Style::default().fg(if target == projection.entries.len() {
            Color::Yellow
        } else {
            Color::DarkGray
        });
        let rect = Rect::new(
            area.x,
            area.bottom().saturating_sub(height),
            area.width,
            height.min(area.height),
        );
        let plus = Paragraph::new(if height == 1 && area.width >= 3 {
            "[+]"
        } else {
            "+"
        })
        .centered()
        .style(style);
        if height == 3 && area.width >= 3 {
            frame.render_widget(
                plus.block(Block::default().borders(Borders::ALL).border_style(style)),
                rect,
            );
        } else {
            frame.render_widget(plus, rect);
        }
    }
}

pub(super) fn selection_help(projection: &ProjectsProjection, highlight: usize) -> String {
    let name = projection
        .entries
        .get(highlight)
        .map(|e| e.name.as_str())
        .unwrap_or("Create project (+)");
    let issue = projection
        .entries
        .get(highlight)
        .map(|e| match &e.status {
            ProjectEntryStatus::Ready => "".to_string(),
            ProjectEntryStatus::NeedsApproval => " — metadata needs approval".to_string(),
            ProjectEntryStatus::Unavailable { message, .. } => format!(" — {message}"),
        })
        .unwrap_or_default();
    format!("{name}{issue} · ↑/↓ highlight · Enter/Ctrl-P select · Esc cancel")
}

pub(super) fn render_empty(app: &App, area: Rect, frame: &mut Frame) {
    let entry = app
        .projects
        .projection
        .entry(app.projects.projection.selected);
    let name = entry.map_or("Default", |e| e.name.as_str());
    let mut lines = vec![
        Line::from(format!("{name}: no tabs")),
        Line::from("[ + Create tab ]  Enter / Ctrl-T"),
        Line::from("Ctrl-P: projects"),
    ];
    if let Some(entry) = entry {
        match &entry.status {
            ProjectEntryStatus::Unavailable { message, .. } => {
                lines.push(Line::from(message.clone()))
            }
            ProjectEntryStatus::NeedsApproval => {
                lines.push(Line::from("Metadata needs approval before launching tabs."))
            }
            _ => {}
        }
    }
    if !app.status_bar.text.is_empty() {
        lines.push(Line::from(app.status_bar.text.clone()));
    }
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(name),
        ),
        area,
    );
    if let Some(highlight) = app.projects.highlight {
        let row = Rect::new(
            area.x,
            area.bottom().saturating_sub(1),
            area.width,
            area.height.min(1),
        );
        frame.render_widget(
            Paragraph::new(
                app.projects
                    .error
                    .clone()
                    .unwrap_or_else(|| selection_help(&app.projects.projection, highlight)),
            )
            .style(Style::default().fg(Color::Yellow)),
            row,
        );
    }
}

pub(super) fn render_modal(app: &App, area: Rect, frame: &mut Frame) {
    if !app.projects.modal() || area.is_empty() {
        return;
    }
    let margin_x = if area.width > 30 { 2 } else { 0 };
    let margin_y = if area.height > 8 { 1 } else { 0 };
    let dialog_area = area.inner(Margin::new(margin_x, margin_y));
    frame.render_widget(Clear, dialog_area);
    let mut follow_line = None;
    let (title, lines, scroll, footer) = if let Some(wizard) = &app.projects.wizard {
        let mut lines = wizard.lines();
        if matches!(wizard.page, Page::Name | Page::Path | Page::Slug) {
            // A visible insertion marker follows the shared editor's UTF-8 cursor.
            let text = &wizard.editor.text;
            let cursor = wizard.editor.cursor;
            let label = match wizard.page {
                Page::Name => "Name",
                Page::Path => "Repository / working directory",
                _ => "Slug (blank suggests one)",
            };
            lines = vec![format!("{label}: {}│{}", &text[..cursor], &text[cursor..])];
            follow_line = Some(0);
        } else if wizard.page == Page::Bindings {
            follow_line = Some(wizard.binding + 1);
        }
        (
            "New project",
            lines,
            wizard.scroll,
            if wizard.page == Page::Created {
                "Enter: first tab · a: refresh agent (when offered) · Esc: done"
            } else {
                "Enter: next · Shift-Tab: back · Esc: cancel · PgUp/PgDn: scroll"
            },
        )
    } else {
        let picker = app.projects.tab_picker.as_ref().unwrap();
        let mut lines = vec![format!(
            "Subdirectory (optional): {}│{}",
            &picker.subdir.text[..picker.subdir.cursor],
            &picker.subdir.text[picker.subdir.cursor..]
        )];
        if let Some(entry) = app
            .projects
            .projection
            .entry(app.projects.projection.selected)
        {
            if let Some(repo) = entry.repos.get(picker.primary) {
                lines.push(format!(
                    "Primary (Up/Down): {} — {}",
                    repo.slug, repo.root_display
                ));
            }
        }
        if let Some(error) = &picker.error {
            lines.push(format!("Error: {error}"));
        }
        (
            "New project tab",
            lines,
            0,
            "Enter: create tab · Esc: cancel",
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = if dialog_area.width >= 3 && dialog_area.height >= 3 {
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);
        inner
    } else {
        dialog_area
    };
    let footer_height = u16::from(inner.height >= 2);
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(footer_height),
    );
    let text: Vec<Line> = lines.into_iter().map(Line::from).collect();
    let rows = |line: &Line| {
        line.width()
            .max(1)
            .div_ceil(body.width.max(1) as usize)
            .min(u16::MAX as usize) as u16
    };
    let estimated_rows = text.iter().map(rows).fold(0u16, u16::saturating_add);
    let follow_scroll = follow_line.map_or(0, |index| {
        text.iter()
            .take(index + 1)
            .map(rows)
            .fold(0u16, u16::saturating_add)
            .saturating_sub(body.height)
    });
    let scroll = scroll
        .max(follow_scroll)
        .min(estimated_rows.saturating_sub(body.height));
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body,
    );
    if footer_height > 0 {
        let footer = if app.projects.busy() {
            "Working…"
        } else {
            footer
        };
        frame.render_widget(
            Paragraph::new(footer).style(Style::default().fg(Color::Yellow)),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
}

#[cfg(test)]
mod viewport_tests {
    use super::*;
    #[test]
    fn overflow_scrolls_to_highlight_and_always_reserves_the_plus_slot() {
        for height in 0..50 {
            let (start, count, cell) = strip_viewport(100, height, true, 99);
            assert!(count as u16 * cell + cell.min(height) <= height);
            if count > 0 {
                assert!((start..start + count).contains(&99));
            }
            assert!(start + count <= 100);
        }
        assert_eq!(strip_viewport(2, 24, false, 1), (0, 2, 3));
    }
    #[test]
    fn narrow_layout_reserves_content_and_default_keeps_its_full_width() {
        for width in 0..100 {
            assert_eq!(
                crate::frontend::tui::app::project_strip_width(width, false),
                0
            );
            let strip = crate::frontend::tui::app::project_strip_width(width, true);
            assert!(strip <= 6);
            if width > 0 {
                assert!(strip < width);
            }
        }
    }
}
