//! Project strip and creation wizard. All paths and validation are supplied
//! by command-owned projections/results, never rediscovered by the renderer.
use super::*;
use crate::data::instance_snapshot::{ProjectEntryStatus, ProjectsProjection};
use crate::frontend::tui::app::ProjectNavigation;
use crate::frontend::tui::dialogs::project_wizard::Page;

/// The plus has its own pinned slot. The project viewport follows the
/// highlight (or active project), so overflow never strands either target.
pub fn strip_viewport(
    total: usize,
    height: u16,
    selecting: bool,
    target: usize,
) -> (usize, usize, u16) {
    let cell_height: u16 = if height >= 6 { 3 } else { 1 };
    let reserved = cell_height
        .saturating_mul(if selecting { 2 } else { 1 })
        .min(height);
    let count = ((height.saturating_sub(reserved) / cell_height) as usize).min(total);
    let start = target
        .saturating_add(1)
        .saturating_sub(count)
        .min(total.saturating_sub(count));
    (start, count, cell_height)
}

/// The strip slot a click on strip row `row` (counted from the top of the
/// strip, below the header) lands on, as a highlight index: a project
/// entry, `entries` for `+ new project`, `entries + 1` for Squad. Uses the
/// same pinned geometry [`render_strip`] draws.
pub fn strip_target_at(
    projection: &ProjectsProjection,
    highlight: Option<usize>,
    height: u16,
    row: u16,
) -> Option<usize> {
    if row >= height {
        return None;
    }
    let total = projection.entries.len();
    let selecting = highlight.is_some();
    let active = projection
        .entries
        .iter()
        .position(|e| e.id == projection.selected)
        .unwrap_or(0);
    let target = highlight.unwrap_or(active);
    let (start, count, stride) = strip_viewport(
        total,
        height,
        selecting,
        target.min(total.saturating_sub(1)),
    );
    if row >= height.saturating_sub(stride) {
        return Some(total + 1);
    }
    if selecting && height > stride && row >= height.saturating_sub(stride.saturating_mul(2)) {
        return Some(total);
    }
    let position = (row / stride) as usize;
    (position < count).then_some(start + position)
}

pub(super) fn render_header(area: Rect, frame: &mut Frame) {
    if area.width < 5 || area.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new("awman").centered().style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
        Rect::new(area.x, area.y + area.height / 2, area.width, 1),
    );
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
    let (start, count, stride) = strip_viewport(
        projection.entries.len(),
        area.height,
        selecting,
        target.min(projection.entries.len().saturating_sub(1)),
    );
    for (position, index) in (start..start + count).enumerate() {
        let entry = &projection.entries[index];
        let highlighted = app.projects.highlight == Some(index);
        let active = !app.projects.squad_selected && entry.id == projection.selected;
        let color = if highlighted {
            Color::Yellow
        } else if active {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let attention = entry.attention > 0 || !matches!(entry.status, ProjectEntryStatus::Ready);
        let label = if selecting {
            if entry.id.is_none() {
                "default"
            } else {
                entry.name.as_str()
            }
            .to_string()
        } else {
            // The square has an odd-width interior, so two letters cannot
            // have equal padding. Shared initials are resolved by expanding.
            entry.abbreviation.chars().take(1).collect::<String>()
        };
        let style = Style::default().fg(color).add_modifier(if active {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
        let compact_offset = u16::from(!selecting && area.width >= 7);
        let rect = Rect::new(
            area.x + compact_offset,
            area.y + position as u16 * stride,
            area.width
                .saturating_sub(compact_offset)
                .saturating_sub(u16::from(area.width > 2)),
            stride,
        );
        if attention && area.width > 2 {
            frame.render_widget(
                Paragraph::new("!").style(Style::default().fg(Color::Yellow)),
                Rect::new(area.right() - 1, rect.y + u16::from(stride == 3), 1, 1),
            );
        }
        if stride == 3 && rect.width >= 3 {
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
    if selecting && area.height > stride {
        let style = Style::default().fg(if target == projection.entries.len() {
            Color::Yellow
        } else {
            Color::DarkGray
        });
        let rect = Rect::new(
            area.x,
            area.bottom().saturating_sub(stride.saturating_mul(2)),
            area.width.saturating_sub(u16::from(area.width > 2)),
            stride,
        );
        let plus = Paragraph::new(if stride == 1 && area.width >= 3 {
            "[+] new project"
        } else {
            "+ new project"
        })
        .centered()
        .style(style);
        if stride == 3 && rect.width >= 3 {
            frame.render_widget(
                plus.block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(style),
                ),
                rect,
            );
        } else {
            frame.render_widget(plus, rect);
        }
    }
    if area.height > 0 {
        let highlighted = app.projects.highlight == Some(projection.entries.len() + 1);
        let style = Style::default().fg(if highlighted {
            Color::Yellow
        } else if app.projects.squad_selected {
            Color::Cyan
        } else {
            Color::DarkGray
        });
        let compact_offset = u16::from(!selecting && area.width >= 7);
        let rect = Rect::new(
            area.x + compact_offset,
            area.bottom().saturating_sub(stride),
            area.width
                .saturating_sub(compact_offset)
                .saturating_sub(u16::from(area.width > 2)),
            stride.min(area.height),
        );
        if projection.squad.attention > 0 && area.width > 2 {
            frame.render_widget(
                Paragraph::new("!").style(Style::default().fg(Color::Yellow)),
                Rect::new(area.right() - 1, rect.y + u16::from(stride == 3), 1, 1),
            );
        }
        let label = if selecting { "Squad" } else { "S" };
        let paragraph = Paragraph::new(label).centered().style(style);
        if stride == 3 && rect.width >= 3 {
            frame.render_widget(
                paragraph.block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(style),
                ),
                rect,
            );
        } else {
            frame.render_widget(paragraph, rect);
        }
    }
}

pub(super) fn selection_help(projects: &ProjectNavigation, highlight: usize) -> String {
    let projection = &projects.projection;
    let name = projection
        .entries
        .get(highlight)
        .map(|e| e.name.as_str())
        .unwrap_or(if highlight == projection.entries.len() {
            "New Project (+)"
        } else {
            "Squad"
        });
    let issue = projection
        .entries
        .get(highlight)
        .map(|e| match &e.status {
            ProjectEntryStatus::Ready => "".to_string(),
            ProjectEntryStatus::NeedsApproval => " — metadata needs approval".to_string(),
            ProjectEntryStatus::Unavailable { message, .. } => format!(" — {message}"),
        })
        .unwrap_or_default();
    format!(
        "{name}{issue}{} · ↑/↓ highlight · {} · Esc cancel",
        management_hints(projection, highlight),
        projects.selection_hint()
    )
}

/// `Ctrl-E <label>` / `Ctrl-D <label>` for the highlighted named project,
/// only for actions Layer 2's projection offers (WI 0118). Default and
/// `+ New Project` have no named entry, so they never show either.
fn management_hints(projection: &ProjectsProjection, highlight: usize) -> String {
    use crate::data::project::ProjectManagementAction as A;
    let Some(entry) = projection.entries.get(highlight).filter(|e| e.id.is_some()) else {
        return String::new();
    };
    // A record that cannot be read has no actions, only Layer 2's repair
    // diagnostic, which Ctrl-E shows.
    if matches!(entry.status, ProjectEntryStatus::Unavailable { .. })
        && !entry.actions.is_available(A::OpenEditor)
    {
        return " · Ctrl-E Repair details".into();
    }
    [("Ctrl-E", A::OpenEditor), ("Ctrl-D", A::Delete)]
        .into_iter()
        .filter_map(|(key, action)| {
            entry
                .actions
                .get(action)
                .filter(|a| a.is_available())
                .map(|a| format!(" · {key} {}", a.label))
        })
        .collect()
}

/// Width of the key column in the empty state's shortcut list. Every
/// shortcut row is padded to the same width, so centring keeps the keys and
/// their descriptions in aligned columns.
const EMPTY_KEY_WIDTH: usize = 14;
const EMPTY_ACTION_WIDTH: usize = 30;

/// One aligned "key  action" row of the empty state.
fn empty_shortcut(key: &str, action: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{key:>EMPTY_KEY_WIDTH$}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::raw(format!("{action:<EMPTY_ACTION_WIDTH$}")),
    ])
}

/// The empty project view: what the project is, why it has nothing to show,
/// and the keys that work here. Only keys `App::handle_project_key` honours in
/// an empty project are listed.
fn empty_lines(
    name: &str,
    status: Option<&ProjectEntryStatus>,
    status_text: &str,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![
        Line::from(Span::styled(
            name.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled("No tabs open", dim)),
        Line::default(),
    ];
    match status {
        Some(ProjectEntryStatus::Unavailable { message, .. }) => {
            lines.push(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(Color::Red),
            )));
            lines.push(Line::default());
            lines.push(empty_shortcut("x", "Close this project"));
        }
        Some(ProjectEntryStatus::NeedsApproval) => {
            lines.push(Line::from(Span::styled(
                "This project's metadata needs approval before tabs can open.",
                Style::default().fg(Color::Yellow),
            )));
            lines.push(Line::default());
        }
        _ => lines.push(empty_shortcut("Enter / Ctrl-T", "Open a new tab")),
    }
    lines.push(empty_shortcut("Ctrl-P", "Switch or create a project"));
    lines.push(empty_shortcut("Ctrl-C", "Quit"));
    if matches!(status, None | Some(ProjectEntryStatus::Ready)) {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("In a tab, try", dim)));
        lines.push(Line::from(vec![
            Span::styled("chat", Style::default().fg(Color::Green)),
            Span::styled("  ·  ", dim),
            Span::styled("exec workflow", Style::default().fg(Color::Green)),
            Span::styled("  ·  ", dim),
            Span::styled("new spec", Style::default().fg(Color::Green)),
            Span::styled("  ·  ", dim),
            Span::styled("ready", Style::default().fg(Color::Green)),
        ]));
    }
    if !status_text.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            status_text.to_string(),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines
}

pub(super) fn render_empty(app: &App, area: Rect, frame: &mut Frame) {
    let entry = app
        .projects
        .projection
        .entry(app.projects.projection.selected);
    let name = entry.map_or("Default", |e| e.name.as_str());
    let status = entry.map(|e| &e.status);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            format!(" {name} "),
            Style::default().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let lines = empty_lines(name, status, &app.status_bar.text);
    // Centre the whole block vertically; each line is centred horizontally.
    // Lines wider than the panel wrap, so count the rows they will take.
    let rows: u16 = lines
        .iter()
        .map(|line| {
            let width = line.width().max(1) as u16;
            width.div_ceil(inner.width.max(1))
        })
        .sum();
    let height = rows.min(inner.height);
    let content = Rect::new(
        inner.x,
        inner.y + (inner.height - height) / 2,
        inner.width,
        height,
    );
    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: false }),
        content,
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
                    .unwrap_or_else(|| selection_help(&app.projects, highlight)),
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
    if let Some(editor) = &app.projects.editor {
        super::project_editor::render_editor(editor, app.projects.busy(), area, frame);
        return;
    }
    if let Some(dialog) = &app.projects.delete {
        super::project_editor::render_delete(dialog, app.projects.busy(), area, frame);
        return;
    }
    let width = area.width.saturating_sub(4).clamp(1, 92);
    let height = area
        .height
        .saturating_sub(2)
        .min(
            if app
                .projects
                .wizard
                .as_ref()
                .is_some_and(|w| w.page == Page::Preview)
            {
                25
            } else {
                20
            },
        )
        .max(1);
    let dialog_area = dialogs::centered_fixed(width, height, area);
    let Some(w) = &app.projects.wizard else {
        return;
    };
    let title = "New project";
    let inner = dialogs::render_dialog_frame(title, Color::Cyan, dialog_area, frame);
    if inner.is_empty() {
        return;
    }
    let (step, heading, lines, editor, scroll, footer) = {
        let (number, heading) = match w.page {
            Page::Name => (1, "Project name"),
            Page::Path => (2, "Repository or working directory"),
            Page::Slug => (3, "Repository slug"),
            Page::Scope => (4, "Mount scope"),
            Page::Bindings => (5, "Repositories"),
            Page::Setup => (6, "Setup source"),
            Page::Agent => (7, "Default agent"),
            Page::Preview => (
                if w.draft.setup_source == crate::data::project::SetupSource::Project {
                    8
                } else {
                    7
                },
                "Review and create",
            ),
            Page::Created => (
                if w.draft.setup_source == crate::data::project::SetupSource::Project {
                    8
                } else {
                    7
                },
                "Project created",
            ),
        };
        let editing = matches!(w.page, Page::Name | Page::Path | Page::Slug | Page::Agent);
        let lines = if editing {
            let mut lines = match w.page {
                Page::Name => vec![
                    "Give this group of repositories a name you will recognize.".to_string(),
                    "Up to 64 characters; names must be unique.".to_string(),
                ],
                Page::Path => vec![
                    "Choose a repository or working directory on this computer.".to_string(),
                    "Enter its absolute path; ~ is not expanded.".to_string(),
                ],
                Page::Agent => vec![
                    "Choose the agent used by default in this project's tabs.".to_string(),
                    "For example: claude, codex, copilot or a custom agent name.".to_string(),
                    "Leave blank to inherit your global default agent.".to_string(),
                ],
                _ => vec![
                    "The folder name used inside agent containers.".to_string(),
                    "Use lowercase letters, numbers, dots, dashes or underscores.".to_string(),
                    "The starting slug comes from this directory's name.".to_string(),
                    match &w.draft.repos[w.binding].source {
                        crate::data::frontend_protocol::RepoDraftSourceWire::Local { path } => {
                            format!("Repository: {}", path.display())
                        }
                        crate::data::frontend_protocol::RepoDraftSourceWire::Remote {
                            repo_url,
                            ..
                        } => {
                            format!("Repository: {repo_url}")
                        }
                    },
                ],
            };
            if let Some(error) = &w.error {
                lines.push(format!("Error: {error}"));
            }
            lines
        } else {
            w.lines()
        };
        (
            format!(
                "Step {number} of {}",
                if w.draft.setup_source == crate::data::project::SetupSource::Project {
                    8
                } else {
                    7
                }
            ),
            heading,
            lines,
            editing.then_some(&w.editor),
            w.scroll.max(if w.page == Page::Bindings {
                w.binding.saturating_mul(2).saturating_sub(5) as u16
            } else {
                0
            }),
            if w.page == Page::Created && w.first_tab_opened {
                "[Enter/Esc] done"
            } else if w.page == Page::Created {
                "[Enter] retry first tab  [Esc] done"
            } else if w.page == Page::Scope || w.page == Page::Setup {
                "[↑/↓/Space] choose  [Enter] next  [Shift+Tab] back  [Esc] cancel"
            } else if w.page == Page::Bindings {
                "[↑/↓] select  [a] add  [e] edit  [r] remove  [p] primary  [Enter] next"
            } else if w.page == Page::Preview && w.validation.as_ref().is_some_and(|v| v.ok) {
                "[Enter] create project  [Shift+Tab] back  [PgUp/PgDn] scroll"
            } else if w.page == Page::Preview {
                "[Shift+Tab] fix details  [v] check again  [PgUp/PgDn] scroll"
            } else {
                "[Enter] next  [Shift+Tab] back  [Esc] cancel"
            },
        )
    };
    frame.render_widget(
        Paragraph::new(step).style(Style::default().fg(Color::DarkGray)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height > 1 {
        frame.render_widget(
            Paragraph::new(heading).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }
    let footer_y = inner.bottom().saturating_sub(1);
    let input_height = if editor.is_some() && footer_y >= inner.y + 6 {
        3
    } else {
        0
    };
    let body_y = inner.y.saturating_add(3);
    let body_height = footer_y
        .saturating_sub(body_y)
        .saturating_sub(input_height + u16::from(input_height > 0));
    let body = Rect::new(inner.x, body_y, inner.width, body_height);
    let option_page = app
        .projects
        .wizard
        .as_ref()
        .is_some_and(|w| matches!(w.page, Page::Scope | Page::Bindings | Page::Setup));
    let text: Vec<Line> = lines
        .into_iter()
        .map(|line| {
            if line.starts_with("✓ ") && option_page {
                Line::styled(
                    line,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else if line.starts_with("✓ ") {
                Line::styled(line, Style::default().fg(Color::Green))
            } else if line.starts_with("! ") {
                Line::styled(line, Style::default().fg(Color::Yellow))
            } else if line == "REPOSITORIES"
                || line.starts_with("SETUP CHECK")
                || line.starts_with("PROJECT  ")
            {
                Line::styled(
                    line,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else if line.starts_with("Error:")
                || line.starts_with("Missing ")
                || line.contains(" (project_")
            {
                Line::styled(line, Style::default().fg(Color::Yellow))
            } else {
                Line::from(line)
            }
        })
        .collect();
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    let rows = paragraph.line_count(body.width);
    let scroll = scroll.min(rows.saturating_sub(body.height as usize) as u16);
    frame.render_widget(paragraph.scroll((scroll, 0)), body);
    if let Some(editor) = editor.filter(|_| input_height > 0) {
        let box_area = Rect::new(inner.x, footer_y - 3, inner.width, 3);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let input = block.inner(box_area);
        frame.render_widget(block, box_area);
        let cursor_prefix = &editor.text[..editor.cursor];
        let cursor_width = unicode_width::UnicodeWidthStr::width(cursor_prefix);
        let overflow = cursor_width.saturating_sub(input.width.saturating_sub(1) as usize);
        let mut skipped_width = 0;
        let mut start = 0;
        for (index, ch) in editor.text.char_indices() {
            if index >= editor.cursor || skipped_width >= overflow {
                break;
            }
            skipped_width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            start = index + ch.len_utf8();
        }
        let visible = &editor.text[start..];
        frame.render_widget(
            Paragraph::new(visible).style(Style::default().fg(Color::White)),
            input,
        );
        frame.set_cursor_position(Position::new(
            input.x
                + unicode_width::UnicodeWidthStr::width(&editor.text[start..editor.cursor])
                    .min(input.width.saturating_sub(1) as usize) as u16,
            input.y,
        ));
    }
    if inner.height > 0 {
        frame.render_widget(
            Paragraph::new(if app.projects.busy() {
                "Working…"
            } else {
                footer
            })
            .style(Style::default().fg(Color::DarkGray)),
            Rect::new(inner.x, footer_y, inner.width, 1),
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
            assert!(count as u16 * cell + cell.saturating_mul(2).min(height) <= height);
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
                crate::frontend::tui::app::project_strip_width(width, false, false, 0),
                0
            );
            let strip = crate::frontend::tui::app::project_strip_width(width, true, false, 0);
            assert!(strip <= 7);
            if width > 0 {
                assert!(strip < width);
            }
            if strip >= 5 {
                assert_eq!(strip % 2, 1);
            }
            let expanded = crate::frontend::tui::app::project_strip_width(width, true, true, 16);
            if expanded >= 5 {
                assert_eq!(expanded % 2, 1);
            }
        }
    }
}
