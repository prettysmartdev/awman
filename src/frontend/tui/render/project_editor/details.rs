//! Stable list and contextual inspector for the project metadata draft.
use super::*;
use crate::frontend::tui::sectioned_editor::render::{
    render_list_inspector, InspectorInput, ListInspector,
};

fn row(editor: &ProjectEditor, row: DetailRow) -> (String, String) {
    match row {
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
    }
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

/// The inspector body: the row's description, or the repository action menu
/// while it has focus.
fn inspector_lines(editor: &ProjectEditor, selected: DetailRow, height: u16) -> Vec<Line<'static>> {
    let Some(index) = editor.repository else {
        return description(editor, selected).1;
    };
    let (_, _, scope, primary, _) = editor.repo_view(index).unwrap();
    // The repository stays selected in the list while focus moves here.
    let mut lines = vec![Line::from("Repository settings"), Line::from("")];
    if height < 7 {
        lines.clear();
    }
    let compact = height < 11;
    for (i, (label, help)) in repository_actions(primary, scope).into_iter().enumerate() {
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
    lines
}

pub(super) fn render(editor: &ProjectEditor, busy: bool, area: Rect, frame: &mut Frame) {
    let rows = editor.detail_rows();
    let selected = rows[editor.details.selected(rows.len())];
    let (inspector_title, _, field) = description(editor, selected);
    // The setup source row also carries the primary-repository issues.
    let mut fields = vec![field];
    if selected == DetailRow::SetupSource {
        fields.push(ProjectEditorField::Primary);
    }
    let help = if busy {
        "Working…"
    } else if editor.text.is_some() {
        "[Enter] stage change   [Esc] cancel"
    } else if editor.repository.is_some() {
        "[↑/↓] action   [Enter] apply   [Esc] back"
    } else if !editor.may_edit_metadata() {
        "[↑/↓] browse   [Esc] back"
    } else {
        match selected {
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
    render_list_inspector(
        ListInspector {
            title: &format!("Project · {}", editor.baseline.name),
            heading: "Project details",
            dirty: editor.dirty(),
            clean_label: "Saved",
            list_title: &format!(
                "Project & repositories ({})",
                editor.draft.metadata.repos.len()
            ),
            rows: rows.iter().map(|r| row(editor, *r)).collect(),
            cursor: &editor.details,
            list_focused: editor.repository.is_none() && editor.text.is_none(),
            inspector_title: &inspector_title,
            inspector_lines: &|height| inspector_lines(editor, selected, height),
            inspector_focused: editor.text.is_some() || editor.repository.is_some(),
            inspector_scroll: None,
            issues: fields
                .iter()
                .flat_map(|field| editor.issues_for(field))
                .map(|issue| {
                    crate::frontend::tui::project_remediation::with_remediation(
                        &issue.message,
                        issue.code,
                    )
                })
                .collect(),
            input: editor.text.as_ref().map(|(target, edit)| InspectorInput {
                label: if *target == TextTarget::Name {
                    "Project name"
                } else {
                    "Absolute repository path"
                },
                edit,
            }),
            status,
            status_is_notice: editor.notice.is_some(),
            help,
        },
        area,
        frame,
    );
}
