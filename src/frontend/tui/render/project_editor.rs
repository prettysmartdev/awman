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
use crate::frontend::tui::text_edit::TextEdit;

mod details;

const HEADING: &str = "§ ";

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
                let selected = i == editor.details_cursor;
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
    match (&change.from, &change.to) {
        (Some(from), Some(to)) => format!("  {}: {from} → {to}", change.label),
        (None, Some(to)) => format!("  {}: → {to}", change.label),
        (Some(from), None) => format!("  {}: {from} → (removed)", change.label),
        (None, None) => format!("  {}", change.label),
    }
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
        return "[d] discard changes  [Esc/k] keep editing".into();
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

fn styled(line: String) -> Line<'static> {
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
fn wrapped_rows(lines: &[Line], width: u16) -> usize {
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
}

fn input_box(edit: &TextEdit, area: Rect, frame: &mut Frame) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let input = block.inner(area);
    frame.render_widget(block, area);
    input_line(edit, input, frame);
}

/// One row of editable text with its cursor, scrolled to keep the cursor in
/// view.
fn input_line(edit: &TextEdit, input: Rect, frame: &mut Frame) {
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

fn dialog_area(area: Rect, max_height: u16) -> Rect {
    let width = area.width.saturating_sub(4).clamp(1, 116);
    let height = area.height.saturating_sub(2).clamp(1, max_height);
    dialogs::centered_fixed(width, height, area)
}

pub(super) fn render_editor(editor: &ProjectEditor, busy: bool, area: Rect, frame: &mut Frame) {
    if editor.screen == Screen::Details
        && !editor.confirm_discard
        && ((area.width >= 94 && area.height >= 18) || (area.width >= 50 && area.height >= 24))
    {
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
    let inner = dialogs::render_dialog_frame(&title, Color::Cyan, dialog_area(area, 38), frame);
    if inner.is_empty() {
        return;
    }
    let heading = match editor.screen {
        Screen::Overview => "Overview",
        Screen::Details => "Project details",
        Screen::Settings => "Project settings",
        Screen::Review => "Review and save",
        Screen::Approval => "Review changes",
    };
    frame.render_widget(
        Paragraph::new(heading).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let footer_text = if busy {
        "Working…".to_string()
    } else {
        footer(editor)
    };
    let footer_rows = if editor.screen == Screen::Settings && editor.text.is_none() {
        Paragraph::new(footer_text.clone())
            .wrap(Wrap { trim: false })
            .line_count(inner.width.max(1))
            .min(3)
            .min(inner.height.saturating_sub(3).max(1) as usize) as u16
    } else {
        1
    };
    let footer_y = inner.bottom().saturating_sub(footer_rows);
    let mut top = inner.y.saturating_add(2).min(footer_y);
    if let Some(notice) = &editor.notice {
        if top < footer_y {
            let notice = Paragraph::new(notice.clone())
                .style(Style::default().fg(Color::Yellow))
                .wrap(Wrap { trim: false });
            let height = (notice.line_count(inner.width.max(1)) as u16)
                // Keep space for the input and its controls on compact screens.
                .min(footer_y.saturating_sub(top).saturating_sub(4).max(1));
            frame.render_widget(notice, Rect::new(inner.x, top, inner.width, height));
            top += height;
        }
    }
    let input_height = if editor.text.is_some() && footer_y >= top + 4 {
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
    let (lines, cursor_line) = if editor.confirm_discard {
        (
            vec![
                "! You have unsaved changes.".to_string(),
                "Discard them and close the editor, or keep editing?".to_string(),
            ],
            0,
        )
    } else {
        body(editor)
    };
    let cursor_line = lines
        .iter()
        .take(cursor_line)
        .map(|line| line.split('\n').count())
        .sum::<usize>();
    let text: Vec<Line> = lines
        .into_iter()
        .flat_map(|line| line.split('\n').map(str::to_owned).collect::<Vec<_>>())
        .map(styled)
        .collect();
    let rows = wrapped_rows(&text, body_area.width);
    let cursor_rows = wrapped_rows(&text[..cursor_line.min(text.len())], body_area.width);
    let mut scroll = editor.scroll as usize;
    // Keep the selected row visible without storing render state.
    if editor.screen != Screen::Settings && cursor_rows + 2 > scroll + body_area.height as usize {
        scroll = (cursor_rows + 2).saturating_sub(body_area.height as usize);
    }
    if editor.screen == Screen::Settings {
        let inspector = &editor.settings_inspector;
        let max = rows.saturating_sub(body_area.height as usize);
        inspector.max_offset.set(max);
        inspector.page_rows.set(body_area.height as usize);
        scroll = if editor.text.is_some() {
            0
        } else {
            inspector.offset.get().min(max)
        };
        inspector.offset.set(scroll);
    }
    let scroll = scroll.min(rows.saturating_sub(body_area.height as usize)) as u16;
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body_area,
    );
    if let Some((target, edit)) = editor.text.as_ref().filter(|_| input_height > 0) {
        let label = input_label(target, false);
        let area = Rect::new(inner.x, footer_y - 3, inner.width, 3);
        input_box(edit, area, frame);
        frame.render_widget(
            Paragraph::new(format!(" {label} ")).style(Style::default().fg(Color::Cyan)),
            Rect::new(area.x + 1, area.y, area.width.saturating_sub(2), 1),
        );
    } else if let Some((target, edit)) = editor.text.as_ref() {
        // Too short for the boxed input: never accept keys into a hidden
        // field. Show a compact one-row input (over the body, or over the
        // heading when even that has no room) with its label and cursor.
        let label = input_label(target, true);
        let y = if footer_y > top {
            footer_y - 1
        } else {
            inner.y
        };
        let row = Rect::new(inner.x, y, inner.width, 1);
        frame.render_widget(ratatui::widgets::Clear, row);
        let prefix = format!("{label}: ");
        let prefix_width = (unicode_width::UnicodeWidthStr::width(prefix.as_str()) as u16)
            .min(inner.width.saturating_sub(1) / 2);
        frame.render_widget(
            Paragraph::new(prefix).style(Style::default().fg(Color::Cyan)),
            Rect::new(row.x, row.y, prefix_width, 1),
        );
        input_line(
            edit,
            Rect::new(row.x + prefix_width, row.y, row.width - prefix_width, 1),
            frame,
        );
    }
    // With a single row the compact input takes the footer's place.
    let input_on_footer =
        input_height == 0 && editor.text.is_some() && footer_y <= top && inner.y == footer_y;
    if !input_on_footer {
        frame.render_widget(
            Paragraph::new(footer_text)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::DarkGray)),
            Rect::new(inner.x, footer_y, inner.width, footer_rows),
        );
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
