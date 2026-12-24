//! Project editor and deletion dialogs (WI 0118). Renders what Layer 2
//! returned — baseline, preview, save issues, approval review, action hints —
//! and the user's draft; it decides nothing.
use super::*;
use crate::data::project::{
    BindingChange, BindingDiffEntry, BindingEffect, BindingMountScope, PendingChange,
    ProjectEditorField, ProjectManagementAction, SetupSource, LEGACY_BASELINE_NOTICE,
};
use crate::frontend::tui::dialogs::config_edit;
use crate::frontend::tui::dialogs::project_editor::{
    display_value, DetailRow, ProjectDeleteConfirm, ProjectEditor, Screen, TextTarget,
};
use crate::frontend::tui::project_remediation::with_remediation;
use crate::frontend::tui::sectioned_editor::render::{
    self as shared, dialog_area, list_inspector_fits, render_text_screen, TextScreen,
    TextScreenInput, DISCARD_FOOTER, DISCARD_LINES, HEADING,
};

mod details;

fn scope_label(scope: BindingMountScope) -> &'static str {
    match scope {
        BindingMountScope::GitRoot => "Git root",
        BindingMountScope::Directory => "directory only",
    }
}
/// The repository menu's actions with their help text, in menu order (the
/// order `ProjectEditor::repository_action` indexes).
fn repository_actions(primary: bool, scope: BindingMountScope) -> [(String, &'static str); 3] {
    [
        (
            if primary {
                "Primary repository ✓"
            } else {
                "Make primary repository"
            }
            .into(),
            "The default working directory for new sessions.",
        ),
        (
            format!("Mount scope: {}", scope_label(scope)),
            "Choose this directory only or the full Git root.",
        ),
        (
            "Remove from project".into(),
            "Keeps the repository and its files on disk.",
        ),
    ]
}
fn setup_label(source: SetupSource) -> &'static str {
    match source {
        SetupSource::PrimaryRepo => "primary repository",
        SetupSource::Project => "project folder",
    }
}

/// Body lines of the current screen plus the line the cursor is on.
fn body(editor: &ProjectEditor) -> (Vec<String>, usize) {
    let mut lines = vec![];
    let mut cursor_line = 0;
    if let Some(index) = editor.repository {
        if let Some((slug, source, scope, primary, _)) = editor.repo_view(index) {
            lines.push(format!("{HEADING}{slug}"));
            lines.push(source);
            lines.push(String::new());
            lines.push("Choose how this repository is used by the project.".into());
            lines.push(String::new());
            for (i, (label, description)) in
                repository_actions(primary, scope).into_iter().enumerate()
            {
                if i == editor.repository_action {
                    cursor_line = lines.len();
                }
                lines.push(format!(
                    "{}[ {label} ]",
                    if i == editor.repository_action {
                        "› "
                    } else {
                        "  "
                    }
                ));
                lines.push(format!("    {description}"));
                lines.push(String::new());
            }
        }
        return (lines, cursor_line);
    }
    let marker = |selected: bool| if selected { "› " } else { "  " };
    match editor.screen {
        Screen::Overview => {
            if editor.read_only() {
                lines.push("! This project is read-only until its changes are approved.".into());
                lines.push(String::new());
            }
            for (i, section) in editor.sections().into_iter().enumerate() {
                if i == editor.overview_cursor {
                    cursor_line = lines.len();
                }
                lines.push(format!(
                    "{}{}",
                    marker(i == editor.overview_cursor),
                    section.title()
                ));
                lines.push(format!("    {}", section_summary(editor, section)));
                lines.push(String::new());
            }
            lines.push(String::new());
            lines.push(if editor.dirty() {
                "Unsaved changes are kept until you save or discard them.".into()
            } else {
                "No changes yet.".into()
            });
        }
        Screen::Details => {
            for (i, row) in editor.detail_rows().into_iter().enumerate() {
                let selected = i == editor.details.cursor;
                if selected {
                    cursor_line = lines.len();
                }
                let m = marker(selected);
                match row {
                    DetailRow::Name => {
                        lines.push(format!("{m}Name: {}", editor.draft.metadata.name));
                        issues(editor, &ProjectEditorField::Name, &mut lines);
                        lines.push(String::new());
                        lines.push(format!("{HEADING}Repositories"));
                    }
                    DetailRow::Repo(index) => {
                        if let Some((slug, source, scope, primary, new)) = editor.repo_view(index) {
                            lines.push(format!(
                                "{m}{slug}{}{} — {source}",
                                if primary { " (primary)" } else { "" },
                                if new { " [new]" } else { "" },
                            ));
                            lines.push(format!("    mount scope: {}", scope_label(scope)));
                            lines.push(String::new());
                        }
                        issues(editor, &ProjectEditorField::Repo(index), &mut lines);
                    }
                    DetailRow::AddRepo => lines.push(format!("{m}+ Add repository")),
                    DetailRow::SetupSource => {
                        issues(editor, &ProjectEditorField::Primary, &mut lines);
                        lines.push(String::new());
                        lines.push(format!(
                            "{m}Setup source: {}",
                            setup_label(editor.draft.metadata.setup_source)
                        ));
                        issues(editor, &ProjectEditorField::SetupSource, &mut lines);
                    }
                }
            }
            if !editor.may_edit_metadata() {
                lines.push(String::new());
                lines.push(hint(editor, ProjectManagementAction::EditMetadata));
            }
        }
        Screen::Settings => {
            settings_error_lines(editor, &mut lines);
            let pending = editor.settings_pending();
            let rows = editor.settings_rows();
            if rows.is_empty() && editor.settings_error().is_none() {
                lines.push("No project settings are available.".into());
            }
            let selected_at = editor.settings_cursor.min(rows.len().saturating_sub(1));
            if !rows.is_empty() {
                lines.push(format!("Setting {} of {}", selected_at + 1, rows.len()));
            }
            // The compact layout inspects the selected setting. Rendering
            // every row's full values made long lists hide the selected help.
            for (i, row) in rows.iter().enumerate().filter(|(i, _)| *i == selected_at) {
                let selected = i == selected_at;
                if selected {
                    cursor_line = lines.len();
                }
                let actionable =
                    editor.can_set(row) || editor.can_add(row) || editor.can_remove(row);
                lines.push(format!(
                    "{}{}{}",
                    marker(selected),
                    row.key,
                    if actionable { "" } else { " (read-only)" }
                ));
                if editor.text.is_some() {
                    let format = match editor.text.as_ref().map(|(target, _)| target) {
                        Some(TextTarget::ListEntry { .. }) => {
                            Some(config_edit::ENTRY_FORMAT.into())
                        }
                        Some(TextTarget::NewMember { .. }) => {
                            Some(config_edit::member_name_format())
                        }
                        _ => row.meta.format_help.clone(),
                    };
                    if let Some(format) = format {
                        lines.push(format);
                    }
                }
                let project = match (&row.draft, row.changed) {
                    (Some(v), true) => format!("{} (changed)", display_value(v)),
                    (None, true) => "unset (changed)".into(),
                    (Some(v), false) => display_value(v),
                    (None, false) => "not set".into(),
                };
                lines.push(format!("    project draft: {project}"));
                if row.added {
                    lines.push("    effective (saved): none yet (added in this draft)".into());
                } else {
                    lines.push(format!(
                        "    effective (saved): {} (from {})",
                        row.effective
                            .as_ref()
                            .map_or_else(|| "none".into(), display_value),
                        row.provenance
                    ));
                }
                if selected {
                    for line in config_edit::meta_lines(&row.meta, pending) {
                        lines.push(format!("    {line}"));
                    }
                }
                issues(
                    editor,
                    &ProjectEditorField::Config(row.key.clone()),
                    &mut lines,
                );
            }
            if !editor.may_edit_config() {
                lines.push(String::new());
                lines.push(hint(editor, ProjectManagementAction::EditConfig));
            }
        }
        Screen::Review => review_lines(editor, &mut lines),
        Screen::Approval => approval_lines(editor, &mut lines),
    }
    (lines, cursor_line)
}

/// A configuration-resolution failure, with its recovery, in place of an
/// empty catalogue.
fn settings_error_lines(editor: &ProjectEditor, lines: &mut Vec<String>) {
    if let Some(error) = editor.settings_error() {
        lines.push(format!(
            "! Project settings could not be loaded: {}",
            error.message
        ));
        lines.push(format!("  {}", error.recovery));
        lines.push("  Project details can still be edited and saved.".into());
        lines.push(String::new());
    }
}

fn hint(editor: &ProjectEditor, action: ProjectManagementAction) -> String {
    editor
        .actions()
        .get(action)
        .filter(|a| !a.is_available())
        .map_or_else(|| "Read-only.".into(), |a| format!("! {}", a.hint))
}

fn issues(editor: &ProjectEditor, field: &ProjectEditorField, lines: &mut Vec<String>) {
    for issue in editor.issues_for(field) {
        lines.push(format!(
            "    ! {} ({})",
            with_remediation(&issue.message, issue.code),
            issue.code
        ));
    }
}

fn section_summary(
    editor: &ProjectEditor,
    section: crate::frontend::tui::dialogs::project_editor::Section,
) -> String {
    use crate::frontend::tui::dialogs::project_editor::Section;
    match section {
        Section::Approval => "What changed since the last approval".into(),
        Section::Details => format!(
            "{} · {} repositor{} · setup from {}",
            editor.draft.metadata.name,
            editor.draft.metadata.repos.len(),
            if editor.draft.metadata.repos.len() == 1 {
                "y"
            } else {
                "ies"
            },
            setup_label(editor.draft.metadata.setup_source)
        ),
        Section::Settings if editor.settings_error().is_some() => {
            "! Settings could not be loaded; open for recovery steps".into()
        }
        Section::Settings => format!(
            "{} setting{} · {} staged change{}",
            settings_count(editor),
            if settings_count(editor) == 1 { "" } else { "s" },
            editor.draft.config.len(),
            if editor.draft.config.len() == 1 {
                ""
            } else {
                "s"
            }
        ),
        Section::Review => "Check every pending change, then save once".into(),
    }
}

fn change_line(change: &PendingChange) -> String {
    shared::change_line(&change.label, change.from.as_deref(), change.to.as_deref())
}

fn review_lines(editor: &ProjectEditor, lines: &mut Vec<String>) {
    if editor.stale {
        lines.push("! This project changed since you opened it. Your draft is kept; press r to review it against the latest version.".into());
        lines.push(String::new());
    }
    if !editor.issues.is_empty() {
        lines.push(format!("{HEADING}Problems"));
        for issue in &editor.issues {
            lines.push(format!(
                "! {} ({})",
                with_remediation(&issue.message, issue.code),
                issue.code
            ));
        }
        lines.push(String::new());
    }
    let Some(preview) = &editor.preview else {
        if !editor.dirty() {
            lines.push("No changes to save.".into());
        } else if editor.issues.is_empty() {
            lines.push("Checking the draft…".into());
        }
        return;
    };
    if preview.metadata_changes.is_empty() && preview.config_changes.is_empty() {
        lines.push("No changes to save.".into());
    }
    if !preview.metadata_changes.is_empty() {
        lines.push(format!("{HEADING}Project details"));
        lines.extend(preview.metadata_changes.iter().map(change_line));
        lines.push(String::new());
    }
    if !preview.config_changes.is_empty() {
        lines.push(format!("{HEADING}Settings"));
        lines.extend(preview.config_changes.iter().map(change_line));
        lines.push(String::new());
    }
    if !preview.affected_bindings.is_empty() {
        lines.push(format!("{HEADING}Affected repositories"));
        for b in &preview.affected_bindings {
            let effect = match b.effect {
                BindingEffect::Added => "added",
                BindingEffect::Removed => "removed",
                BindingEffect::Reauthorized => "re-checked",
                BindingEffect::Changed => "changed",
            };
            lines.push(format!(
                "  {} — {} ({}, {effect})",
                b.slug,
                b.source,
                scope_label(b.mount_scope)
            ));
        }
    }
    if preview.ok && editor.dirty() {
        lines.push(String::new());
        lines.push("✓ Ready to save. Saving writes every change above at once.".into());
    }
}

fn binding_line(b: &BindingDiffEntry) -> String {
    format!(
        "  {}{} — {} ({})",
        b.slug,
        if b.is_primary { " (primary)" } else { "" },
        b.source,
        scope_label(b.mount_scope)
    )
}

fn approval_lines(editor: &ProjectEditor, lines: &mut Vec<String>) {
    let Some(review) = &editor.baseline.approval_review else {
        lines.push("Nothing to review.".into());
        return;
    };
    let slug = |id| {
        review
            .current
            .iter()
            .find(|b| b.id == id)
            .map_or_else(|| id.to_string(), |b| b.slug.clone())
    };
    if review.previous_unavailable() {
        lines.push(format!("! {LEGACY_BASELINE_NOTICE}"));
        lines.push("Check every current repository below before approving.".into());
    } else {
        lines.push(format!("{HEADING}What changed"));
        if review.changes.is_empty() {
            lines.push("  No binding changes were found.".into());
        }
        for change in &review.changes {
            lines.push(match change {
                BindingChange::Added { binding } => {
                    format!("  + added {}", binding_line(binding).trim_start())
                }
                BindingChange::Removed { binding } => {
                    format!("  - removed {}", binding_line(binding).trim_start())
                }
                BindingChange::Moved { slug, from, to, .. } => {
                    format!("  {slug} moved: {from} → {to}")
                }
                BindingChange::SlugChanged { from, to, .. } => {
                    format!("  folder name: {from} → {to}")
                }
                BindingChange::MountScopeChanged { slug, from, to, .. } => format!(
                    "  {slug} mount scope: {} → {}",
                    scope_label(*from),
                    scope_label(*to)
                ),
                BindingChange::PrimaryChanged { from, to } => {
                    format!("  primary: {} → {}", slug(*from), slug(*to))
                }
                BindingChange::SetupSourceChanged { from, to } => format!(
                    "  setup source: {} → {}",
                    setup_label(*from),
                    setup_label(*to)
                ),
                BindingChange::Renamed { from, to } => format!("  name: {from} → {to}"),
            });
        }
    }
    lines.push(String::new());
    lines.push(format!("{HEADING}Current repositories"));
    lines.extend(review.current.iter().map(binding_line));
    lines.push(format!(
        "  setup source: {}",
        setup_label(review.current_setup_source)
    ));
    if !review.issues.is_empty() {
        lines.push(String::new());
        lines.push(format!("{HEADING}Problems"));
        for issue in &review.issues {
            lines.push(format!(
                "! {} ({})",
                with_remediation(&issue.message, issue.code),
                issue.code
            ));
        }
    }
    if !editor.approve_offered() {
        lines.push(String::new());
        lines.push(hint(editor, ProjectManagementAction::Approve));
    }
}

fn footer(editor: &ProjectEditor) -> String {
    if editor.repository.is_some() {
        return "[↑/↓] choose action   [Enter] apply to draft   [Esc] back".into();
    }
    if editor.confirm_discard {
        return DISCARD_FOOTER.into();
    }
    if editor.text.is_some() {
        return "[Enter] done  [Esc] cancel".into();
    }
    match editor.screen {
        Screen::Overview => "[↑/↓] section  [Enter] open  [Esc] close".into(),
        Screen::Details if editor.may_edit_metadata() => {
            "[Enter] edit/primary  [m] mount scope  [p] primary  [r] remove  [Esc] back".into()
        }
        Screen::Settings => editor.settings_keys(),
        Screen::Details => "[↑/↓] move  [Esc] back".into(),
        Screen::Review if editor.stale => "[r] review against latest  [Esc] back".into(),
        Screen::Review if editor.save_offered() => {
            "[Enter/s] save all  [v] check again  [Esc] back".into()
        }
        Screen::Review => "[v] check again  [Esc] back".into(),
        Screen::Approval if editor.approve_offered() => {
            "[a] approve  [PgUp/PgDn] scroll  [Esc] back".into()
        }
        Screen::Approval => "[PgUp/PgDn] scroll  [Esc] back".into(),
    }
}

/// What the open input is for, as its label.
fn input_label(target: &TextTarget, short: bool) -> String {
    match target {
        TextTarget::Name if short => "Name".into(),
        TextTarget::Name => "Project name".into(),
        TextTarget::AddRepository if short => "Path".into(),
        TextTarget::AddRepository => "Absolute path of the repository to add".into(),
        TextTarget::Config(key) => key.clone(),
        TextTarget::NewMember { header } => format!("New {header} name"),
        TextTarget::MemberValue { key, .. } => key.clone(),
        TextTarget::ListEntry { list, index: None } => format!("New {list} entry"),
        TextTarget::ListEntry {
            list,
            index: Some(n),
        } => format!("{list} entry {n}"),
    }
}

pub(super) fn render_editor(editor: &ProjectEditor, busy: bool, area: Rect, frame: &mut Frame) {
    if editor.screen == Screen::Details && !editor.confirm_discard && list_inspector_fits(area) {
        details::render(editor, busy, area, frame);
        return;
    }
    if editor.screen == Screen::Settings
        && !editor.confirm_discard
        && editor.settings_error().is_none()
        && area.width >= 65
        && area.height >= 16
    {
        super::dialog::input::render_config_table(
            &editor.config_table(),
            Some(&editor.draft.metadata.name),
            &editor.settings_inspector,
            area,
            frame,
        );
        return;
    }
    let title = format!("Project · {}", editor.baseline.name);
    let heading = match editor.screen {
        Screen::Overview => "Overview",
        Screen::Details => "Project details",
        Screen::Settings => "Project settings",
        Screen::Review => "Review and save",
        Screen::Approval => "Review changes",
    };
    let settings = editor.screen == Screen::Settings;
    let (lines, cursor_line) = if editor.confirm_discard {
        (DISCARD_LINES.map(String::from).to_vec(), 0)
    } else {
        body(editor)
    };
    // The settings fallback pages by the inspector's offset, not the cursor.
    let scroll = match (settings, &editor.text) {
        (false, _) => editor.scroll as usize,
        (true, Some(_)) => 0,
        (true, None) => editor.settings_inspector.offset.get(),
    };
    let metrics = render_text_screen(
        TextScreen {
            title: &title,
            heading,
            notice: editor.notice.as_deref(),
            lines,
            cursor_line,
            scroll,
            follow_cursor: !settings,
            footer: if busy {
                "Working…".to_string()
            } else {
                footer(editor)
            },
            footer_max_rows: if settings && editor.text.is_none() {
                3
            } else {
                1
            },
            input: editor.text.as_ref().map(|(target, edit)| TextScreenInput {
                label: input_label(target, false),
                short_label: input_label(target, true),
                edit,
            }),
        },
        area,
        frame,
    );
    if let Some(metrics) = metrics.filter(|_| settings) {
        let inspector = &editor.settings_inspector;
        inspector
            .max_offset
            .set(metrics.rows.saturating_sub(metrics.body_height));
        inspector.page_rows.set(metrics.body_height);
        inspector.offset.set(metrics.scroll);
    }
}

pub(super) fn render_delete(
    dialog: &ProjectDeleteConfirm,
    busy: bool,
    area: Rect,
    frame: &mut Frame,
) {
    let inner = dialogs::render_dialog_frame(
        &format!("Delete {}?", dialog.name),
        Color::Red,
        dialog_area(area, 16),
        frame,
    );
    if inner.is_empty() {
        return;
    }
    let mut lines = vec![Line::from(dialog.hint.clone()), Line::from("")];
    if !dialog.repos.is_empty() {
        lines.push(Line::from("These repositories remain on disk:"));
        lines.extend(dialog.repos.iter().map(|r| Line::from(format!("  {r}"))));
    }
    if let Some(error) = &dialog.error {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!("! {error}"),
            Style::default().fg(Color::Yellow),
        ));
    }
    let footer_y = inner.bottom().saturating_sub(1);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }),
        Rect::new(
            inner.x,
            inner.y,
            inner.width,
            footer_y.saturating_sub(inner.y),
        ),
    );
    let button = |label: &str, focused: bool| {
        Span::styled(
            format!("[ {label} ]"),
            if focused {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            } else {
                Style::default().fg(Color::DarkGray)
            },
        )
    };
    let footer = if busy {
        Line::from("Working…")
    } else {
        Line::from(vec![
            button("Cancel", !dialog.delete_focused),
            Span::raw("  "),
            button("Delete", dialog.delete_focused),
            Span::styled(
                "  [←/→] choose  [y] delete  [Esc] cancel",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    };
    frame.render_widget(
        Paragraph::new(footer),
        Rect::new(inner.x, footer_y, inner.width, 1),
    );
}

/// Settings rows that are leaves (headers are not counted as settings).
fn settings_count(editor: &ProjectEditor) -> usize {
    editor
        .settings_rows()
        .iter()
        .filter(|row| !row.shape.is_header())
        .count()
}
