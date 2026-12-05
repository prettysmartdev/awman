//! Stable list and contextual inspector for the project metadata draft.
use super::*;
use ratatui::widgets::{HighlightSpacing, ListState};

fn panel(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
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

/// Clip by terminal columns, so long paths never change the list's row heights.
fn clipped(text: &str, width: u16) -> String {
    if unicode_width::UnicodeWidthStr::width(text) <= width as usize {
        return text.into();
    }
    let mut result = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let next = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + next > width.saturating_sub(1) as usize {
            break;
        }
        result.push(ch);
        used += next;
    }
    if width > 0 {
        result.push('…');
    }
    result
}

fn row(editor: &ProjectEditor, row: DetailRow, width: u16) -> ListItem<'static> {
    let (label, value) = match row {
        DetailRow::Name => ("Project name".into(), editor.draft.metadata.name.clone()),
        DetailRow::Repo(index) => {
            let (slug, source, scope, primary, new) = editor.repo_view(index).unwrap();
            (
                format!(
                    "{slug}{}{}",
                    if primary { "  [PRIMARY]" } else { "" },
                    if new { "  [NEW]" } else { "" }
                ),
                format!("{} · {source}", scope_label(scope)),
            )
        }
        DetailRow::AddRepo => (
            "+ Add repository".into(),
            "Bind another local checkout".into(),
        ),
        DetailRow::SetupSource => (
            "Setup source".into(),
            setup_label(editor.draft.metadata.setup_source).into(),
        ),
    };
    ListItem::new(vec![
        Line::styled(
            clipped(&label, width),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::from(clipped(&value, width)),
        Line::from(""),
    ])
}

fn description(
    editor: &ProjectEditor,
    row: DetailRow,
) -> (String, Vec<Line<'static>>, ProjectEditorField) {
    let muted = |text: &str| Line::styled(text.to_owned(), Style::default().fg(Color::DarkGray));
    match row {
        DetailRow::Name => ("Project name".into(), vec![
            Line::from(editor.draft.metadata.name.clone()), Line::from(""),
            Line::from("The name shown in the project sidebar."),
            muted("Renaming keeps the project folder and repository bindings."),
        ], ProjectEditorField::Name),
        DetailRow::Repo(index) => {
            let (slug, source, scope, primary, new) = editor.repo_view(index).unwrap();
            let mut lines = vec![
                muted("Location"), Line::from(source), Line::from(""),
                Line::styled(if primary { "PRIMARY REPOSITORY" } else { "BOUND REPOSITORY" }, Style::default().fg(Color::Cyan)),
                Line::from(if primary { "New sessions start here." } else { "Available alongside the primary repository." }),
                Line::from(""),
                muted("Mount scope"), Line::from(scope_label(scope)),
            ];
            if new { lines.push(Line::styled("New · pending save", Style::default().fg(Color::Yellow))); }
            (slug, lines, ProjectEditorField::Repo(index))
        }
        DetailRow::AddRepo => ("Add repository".into(), vec![
            Line::from("Connect an existing local checkout to this project."), Line::from(""),
            muted("Enter its absolute path. You can choose its mount scope and make it primary after adding it."),
        ], ProjectEditorField::General),
        DetailRow::SetupSource => ("Setup source".into(), vec![
            Line::styled(setup_label(editor.draft.metadata.setup_source), Style::default().fg(Color::Cyan)),
            Line::from(""), Line::from("Where this project gets its Dockerfiles, workflows, skills and work items."),
            Line::from(""), muted("Primary repository uses the primary checkout's setup. Project folder keeps setup with this project."),
        ], ProjectEditorField::SetupSource),
    }
}

fn inspector(editor: &ProjectEditor, selected: DetailRow, area: Rect, frame: &mut Frame) {
    let (title, mut lines, field) = description(editor, selected);
    let editing = editor.text.is_some() || editor.repository.is_some();
    let block = panel(format!(" {title} "), editing);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return;
    }
    if let Some(index) = editor.repository {
        let (_, _, scope, primary, _) = editor.repo_view(index).unwrap();
        // The repository stays selected in the list while focus moves here.
        lines = vec![Line::from("Repository settings"), Line::from("")];
        if inner.height < 7 {
            lines.clear();
        }
        let actions = [
            (
                if primary {
                    "Primary repository ✓".into()
                } else {
                    "Make primary repository".into()
                },
                "Default location for new sessions",
            ),
            (
                format!("Mount scope: {}", scope_label(scope)),
                "Toggle directory only / full Git root",
            ),
            (
                "Remove from project".into(),
                "Keeps all repository files on disk",
            ),
        ];
        let compact = inner.height < 11;
        for (i, (label, help)) in actions.into_iter().enumerate() {
            lines.push(Line::styled(
                format!(
                    "{} {label}",
                    if editor.repository_action == i {
                        "›"
                    } else {
                        " "
                    }
                ),
                if editor.repository_action == i {
                    Style::default()
                        .fg(Color::Black)
                        .bg(if i == 2 { Color::Yellow } else { Color::Cyan })
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ));
            if !compact {
                lines.push(Line::styled(
                    format!("  {help}"),
                    Style::default().fg(Color::DarkGray),
                ));
                lines.push(Line::from(""));
            }
        }
    }
    for issue in editor.issues_for(&field) {
        lines.insert(
            0,
            Line::styled(
                format!("! {}", issue.message),
                Style::default().fg(Color::Yellow),
            ),
        );
    }
    if selected == DetailRow::SetupSource {
        for issue in editor.issues_for(&ProjectEditorField::Primary) {
            lines.insert(
                0,
                Line::styled(
                    format!("! {}", issue.message),
                    Style::default().fg(Color::Yellow),
                ),
            );
        }
    }
    let input_height = if editor.text.is_some() {
        3.min(inner.height)
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }),
        Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(input_height),
        ),
    );
    if let Some((target, edit)) = &editor.text {
        let area = Rect::new(
            inner.x,
            inner.bottom() - input_height,
            inner.width,
            input_height,
        );
        input_box(edit, area, frame);
        let label = if *target == TextTarget::Name {
            " Project name "
        } else {
            " Absolute repository path "
        };
        frame.render_widget(
            Paragraph::new(label).style(Style::default().fg(Color::Cyan)),
            Rect::new(area.x + 1, area.y, area.width.saturating_sub(2), 1),
        );
    }
}

pub(super) fn render(editor: &ProjectEditor, busy: bool, area: Rect, frame: &mut Frame) {
    let inner = dialogs::render_dialog_frame(
        &format!("Project · {}", editor.baseline.name),
        Color::Cyan,
        dialog_area(area, 38),
        frame,
    );
    let layout = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "Project details",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if editor.dirty() {
                    "   ● Unsaved changes"
                } else {
                    "   Saved"
                },
                Style::default().fg(if editor.dirty() {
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
    let rows = editor.detail_rows();
    let selected = editor.details_cursor.min(rows.len() - 1);
    let block = panel(
        format!(
            " Project & repositories ({}) ",
            editor.draft.metadata.repos.len()
        ),
        editor.repository.is_none() && editor.text.is_none(),
    )
    .title_bottom(
        Line::from(format!(" {} / {} · ↑↓ move ", selected + 1, rows.len())).right_aligned(),
    );
    let width = block.inner(panes[0]).width.saturating_sub(2);
    let mut state = ListState::default()
        .with_offset(editor.details_offset.get())
        .with_selected(Some(selected));
    let list = List::new(rows.iter().map(|r| row(editor, *r, width)))
        .block(block)
        .highlight_symbol("› ")
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_stateful_widget(list, panes[0], &mut state);
    editor.details_offset.set(state.offset());
    inspector(editor, rows[selected], panes[1], frame);
    let help = if busy {
        "Working…"
    } else if editor.text.is_some() {
        "[Enter] stage change   [Esc] cancel"
    } else if editor.repository.is_some() {
        "[↑/↓] action   [Enter] apply   [Esc] back"
    } else if !editor.may_edit_metadata() {
        "[↑/↓] browse   [Esc] back"
    } else {
        match rows[selected] {
            DetailRow::Name => "[Enter] edit name   [Esc] back",
            DetailRow::Repo(_) => "[Enter] repository settings   [Esc] back",
            DetailRow::AddRepo => "[Enter] add repository   [Esc] back",
            DetailRow::SetupSource => "[Enter/Space] change source   [Esc] back",
        }
    };
    let status = editor.notice.clone().unwrap_or_else(|| {
        if !editor.may_edit_metadata() {
            hint(editor, ProjectManagementAction::EditMetadata)
        } else {
            "Changes stay in your draft. Save from Review and save.".into()
        }
    });
    let footer = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(layout[2]);
    frame.render_widget(
        Paragraph::new(clipped(&status, footer[0].width)).style(Style::default().fg(
            if editor.notice.is_some() {
                Color::Yellow
            } else {
                Color::DarkGray
            },
        )),
        footer[0],
    );
    frame.render_widget(Paragraph::new(help).wrap(Wrap { trim: false }), footer[1]);
}
