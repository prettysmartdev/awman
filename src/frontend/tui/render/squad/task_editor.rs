//! Drawing of the sectioned Squad task editor (WI 0150). Every rule and every
//! change shown here was worded by Layer 2 or read from the draft; nothing is
//! judged.
use crate::data::fs::task_store::{MountScope, TaskWorkspace};
use crate::data::squad_task_editor::*;
use crate::frontend::render_helpers::{terminal_safe_line, terminal_safe_text, truncate_display};
use crate::frontend::tui::dialogs::squad_task_editor::{
    section_title, Link, Row, Screen, SquadTaskEditor, TextTarget, SECTIONS,
};
use crate::frontend::tui::render::dialog::input::render_textarea;
use crate::frontend::tui::sectioned_editor::render::*;
use ratatui::prelude::*;
use ratatui::widgets::{Paragraph, Wrap};

fn scope_label(scope: MountScope) -> &'static str {
    match scope {
        MountScope::GitRoot => "Whole repository",
        MountScope::Cwd => "Selected folder only",
        MountScope::Directory => "Plain folder, mounted directly",
    }
}

fn dialog_title(editor: &SquadTaskEditor) -> String {
    let name = terminal_safe_line(editor.task_name());
    match (editor.is_new(), name.is_empty()) {
        (true, true) => "New squad task".into(),
        (true, false) => format!("New squad task · {name}"),
        (false, _) => format!("Squad task · {name}"),
    }
}

/// What stands between the user and a save, in full.
fn state_banner(editor: &SquadTaskEditor) -> Option<String> {
    if let Link::Lost(reason) = &editor.link {
        if editor.lost_create_save() {
            return Some(format!(
                "{}. Your draft is kept for reference. Check the task list before starting another task.",
                terminal_safe_line(reason)
            ));
        }
        return Some(format!(
            "{}. Your draft is kept here. Press r to reconnect and review it.",
            terminal_safe_line(reason)
        ));
    }
    match &editor.state {
        TaskEditorState::Editing => None,
        TaskEditorState::Stale => Some(
            "This task was changed elsewhere. Nothing was overwritten and your draft is kept. \
             Press r to review it against the latest version."
                .into(),
        ),
        TaskEditorState::Deleted => Some(
            "This task was removed elsewhere. Nothing was saved, and saving will not create it \
             again. The draft can still be read."
                .into(),
        ),
        TaskEditorState::Uncertain { message } => Some(format!(
            "The result of the save is unknown ({}). It may or may not have been saved. \
             Press r to check again.",
            terminal_safe_line(message)
        )),
    }
}

fn first_line(text: &str) -> String {
    let mut lines = text.trim_end().lines();
    let first = terminal_safe_line(lines.next().unwrap_or_default());
    match lines.count() {
        0 => first,
        1 => format!("{first}  (+1 line)"),
        more => format!("{first}  (+{more} lines)"),
    }
}

fn pool_text(pool: &[TaskPoolAgent]) -> String {
    pool.iter()
        .map(|entry| entry.agent.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn override_value(own: Option<&String>, view: &OverrideView<String>) -> String {
    match own {
        Some(value) => format!("Own: {value}"),
        None => match &view.inherited {
            Some(value) => format!("Inherited: {value}"),
            None => "Inherited: default".into(),
        },
    }
}

/// The task's workspace path as chosen or captured.
fn workspace_text(editor: &SquadTaskEditor) -> String {
    match (&editor.baseline.identity, &editor.draft.create) {
        (Some(identity), _) => identity.repo_scope.display().to_string(),
        (None, Some(create)) => match &create.workspace {
            TaskWorkspace::Default => "Default task workspace".into(),
            TaskWorkspace::Custom(path) => path.display().to_string(),
        },
        (None, None) => String::new(),
    }
}

fn prerequisites_value(editor: &SquadTaskEditor) -> String {
    match (&editor.draft.prerequisites, &editor.baseline.prerequisites) {
        (Change::Set(_), _) => "Decided in this draft".into(),
        (Change::Keep, Some(_)) => "Decided".into(),
        (Change::Keep, None) => "Not decided".into(),
    }
}

/// Empty inputs only. Review still checks the values and decides whether to offer Save.
fn missing_detail(editor: &SquadTaskEditor, row: Row) -> Option<&'static str> {
    match row {
        Row::Name if editor.task_name().trim().is_empty() => Some("name"),
        Row::Description if editor.description().trim().is_empty() => Some("description"),
        Row::Interval if editor.interval().trim().is_empty() => Some("interval"),
        _ => None,
    }
}

/// `(label, value)` of one row, on one line each.
fn row_text(editor: &SquadTaskEditor, row: Row) -> (String, String) {
    let pool = editor.own_pool();
    let (label, value) = match row {
        Row::Name => ("Name".to_string(), terminal_safe_line(editor.task_name())),
        Row::Description => ("Description".into(), first_line(editor.description())),
        Row::Interval => ("Interval".into(), format!("Every {}", editor.interval())),
        Row::Workspace => ("Workspace".into(), workspace_text(editor)),
        Row::MountScope => (
            "Mount scope".into(),
            match (&editor.baseline.identity, &editor.draft.create) {
                (Some(identity), _) => scope_label(identity.mount_scope).into(),
                (None, Some(_)) if editor.plain_folder() => {
                    scope_label(MountScope::Directory).into()
                }
                (None, Some(create)) if editor.custom_workspace() => {
                    scope_label(create.mount_scope).into()
                }
                _ => "The task's own folder".into(),
            },
        ),
        Row::Approval(i) => (
            editor
                .approvals
                .get(i)
                .map(|approval| approval.title.clone())
                .unwrap_or_default(),
            "Needs your confirmation".into(),
        ),
        Row::Agent => (
            "Leader agent".into(),
            override_value(editor.own_agent(), &editor.baseline.agent),
        ),
        Row::Model => (
            "Leader model".into(),
            override_value(editor.own_model(), &editor.baseline.model),
        ),
        Row::PoolMode => (
            "Agent pool".into(),
            match (pool, &editor.baseline.pool.inherited) {
                (Some(pool), _) => format!("Own pool: {}", pool_text(pool)),
                (None, Some(inherited)) if !inherited.is_empty() => {
                    format!("Inherited: {}", pool_text(inherited))
                }
                (None, _) => "Inherited: every configured agent".into(),
            },
        ),
        Row::PoolAgent(i) => {
            let entry = pool.and_then(|pool| pool.get(i));
            (
                format!(
                    "Agent {}",
                    entry.map_or(String::new(), |entry| entry.agent.clone())
                ),
                match entry.map_or(0, |entry| entry.models.len()) {
                    0 => "No models listed".into(),
                    1 => "1 model".into(),
                    n => format!("{n} models"),
                },
            )
        }
        Row::PoolModel(i, j) => (
            format!("  Model {}", j + 1),
            format!(
                "  {}",
                pool.and_then(|pool| pool.get(i))
                    .and_then(|entry| entry.models.get(j))
                    .cloned()
                    .unwrap_or_default()
            ),
        ),
        Row::AddModel(i) => (
            "  + Add model".into(),
            format!(
                "  For {}",
                pool.and_then(|pool| pool.get(i))
                    .map_or("", |entry| entry.agent.as_str())
            ),
        ),
        Row::AddAgent => (
            "+ Add agent".into(),
            if pool.is_some() {
                "To the task's own pool".into()
            } else {
                "Starts the task's own pool".into()
            },
        ),
        Row::Overlay(i) => (
            format!("Overlay {}", i + 1),
            editor.overlays().get(i).cloned().unwrap_or_default(),
        ),
        Row::AddOverlay => (
            "+ Add overlay".into(),
            if editor.overlays().is_empty() {
                "The task has no overlays".into()
            } else {
                "At the end of the list".into()
            },
        ),
        Row::InheritedOverlay(i) => (
            "Inherited overlay  [read-only]".into(),
            editor
                .baseline
                .inherited_overlays
                .get(i)
                .cloned()
                .unwrap_or_default(),
        ),
        Row::Prerequisites => ("Workflow prerequisites".into(), prerequisites_value(editor)),
    };
    let fixed = !editor.is_new() && matches!(row, Row::Name | Row::Workspace | Row::MountScope);
    let mut label = terminal_safe_line(&label);
    if fixed {
        label.push_str("  [read-only]");
    }
    if editor.row_changed(row) {
        label.push_str("  [changed]");
    }
    if editor.issues_for(row).next().is_some() {
        label.push_str("  [!]");
    }
    let value = if missing_detail(editor, row).is_some() {
        "(required)".into()
    } else {
        terminal_safe_line(&value)
    };
    (label, value)
}

fn muted(text: impl Into<String>) -> Line<'static> {
    Line::styled(text.into(), Style::default().fg(Color::DarkGray))
}

/// A value shown whole: every line, nothing truncated.
fn whole(text: &str) -> Vec<Line<'static>> {
    terminal_safe_text(text)
        .split('\n')
        .map(|line| Line::from(line.to_owned()))
        .collect()
}

/// The task's own value and, apart from it, what applies without one.
fn override_lines(
    own: Option<String>,
    inherited: Option<String>,
    from: &str,
) -> Vec<Line<'static>> {
    let mut lines = vec![muted("This task's own value")];
    let inheriting = own.is_none();
    lines.extend(own.map_or_else(|| vec![Line::from("None")], |own| whole(&own)));
    lines.push(Line::from(""));
    lines.push(muted(if inheriting {
        "Inherited value, in use"
    } else {
        "Inherited value, used when cleared"
    }));
    lines.extend(inherited.map_or_else(|| vec![Line::from("None")], |value| whole(&value)));
    if !from.is_empty() {
        lines.push(muted(format!("From {}", terminal_safe_line(from))));
    }
    lines.push(Line::from(""));
    lines
}

fn pool_lines(pool: &[TaskPoolAgent]) -> String {
    pool.iter()
        .map(|entry| {
            if entry.models.is_empty() {
                entry.agent.clone()
            } else {
                format!("{}: {}", entry.agent, entry.models.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The inspector of the selected row: its whole value, then what it is for.
fn row_details(editor: &SquadTaskEditor, row: Row) -> Vec<Line<'static>> {
    let baseline = &editor.baseline;
    let fixed = |value: String| {
        let mut lines = whole(&value);
        lines.push(Line::from(""));
        if let Some(identity) = &baseline.identity {
            lines.push(muted(identity.read_only_reason.clone()));
        }
        lines
    };
    let with_help = |value: &str, help: &str| {
        let mut lines = whole(value);
        lines.push(Line::from(""));
        lines.push(muted(help));
        lines
    };
    let mut details = match row {
        Row::Name if !editor.is_new() => fixed(editor.task_name().to_owned()),
        Row::Name => with_help(
            editor.task_name(),
            "A short name for the task, such as nightly-triage. It cannot be changed later.",
        ),
        Row::Description => with_help(
            editor.description(),
            "Say when the task should act and what to do each time it does. \
             The leader agent reads this text on every evaluation.",
        ),
        Row::Interval => with_help(
            editor.interval(),
            "How often the task is evaluated: 30m, 6h, 24h. The leader decides at each \
             evaluation whether there is something to do.",
        ),
        Row::Workspace => match (&baseline.identity, &editor.draft.create) {
            (Some(identity), _) => {
                let mut lines = fixed(identity.repo_scope.display().to_string());
                lines.push(Line::from(""));
                lines.push(muted("Durable task folder"));
                lines.extend(whole(&identity.durable_workspace.display().to_string()));
                lines
            }
            (None, create) => {
                let mut lines = whole(&workspace_text(editor));
                if let Some(captured) = editor
                    .preview
                    .as_ref()
                    .and_then(|preview| preview.workspace.as_ref())
                {
                    lines.push(Line::from(""));
                    lines.push(muted("The task will use"));
                    lines.extend(whole(&captured.repo_scope.display().to_string()));
                }
                lines.push(Line::from(""));
                lines.push(muted(
                    "The default is a folder of the task's own. Press Enter to choose a folder or \
                     repository instead, or u for the default. It cannot be changed later.",
                ));
                if create
                    .as_ref()
                    .is_some_and(|create| !create.approvals.is_empty())
                {
                    lines.push(Line::styled(
                        "✓ You confirmed this folder.",
                        Style::default().fg(Color::Green),
                    ));
                }
                lines
            }
        },
        Row::MountScope => match &baseline.identity {
            Some(identity) => {
                let mut lines = fixed(scope_label(identity.mount_scope).into());
                lines.push(Line::from(""));
                lines.push(muted(if identity.uses_worktree {
                    "Each run works in its own worktree."
                } else {
                    "Runs work directly in this folder."
                }));
                lines
            }
            None => {
                let value = row_text(editor, Row::MountScope).1;
                with_help(
                    &value,
                    "How much of a custom repository the task's containers see. \
                     It cannot be changed later.",
                )
            }
        },
        Row::Approval(i) => editor.approvals.get(i).map_or_else(Vec::new, |approval| {
            with_help(
                &format!("{}\n\n{}", approval.path.display(), approval.body),
                "Press Enter to read this and confirm or refuse it.",
            )
        }),
        Row::Agent | Row::Model => {
            let (own, view, help) = if row == Row::Agent {
                (
                    editor.own_agent(),
                    &baseline.agent,
                    "The agent that evaluates the task and leads its runs.",
                )
            } else {
                (
                    editor.own_model(),
                    &baseline.model,
                    "The model the leader agent uses.",
                )
            };
            let mut lines =
                override_lines(own.cloned(), view.inherited.clone(), &view.inherited_from);
            lines.push(muted(help));
            lines
        }
        Row::PoolMode | Row::AddAgent => {
            let view = &baseline.pool;
            let mut lines = override_lines(
                editor.own_pool().map(|pool| pool_lines(pool)),
                view.inherited
                    .as_deref()
                    .filter(|pool| !pool.is_empty())
                    .map(pool_lines),
                &view.inherited_from,
            );
            lines.push(muted(if row == Row::AddAgent && editor.own_pool().is_none() {
                "Adding an agent starts the task's own pool, which replaces the whole inherited \
                 pool. Press Enter on Agent pool to start from a copy of it instead."
            } else {
                "The agents and models a run may use. The task inherits the whole pool or has \
                 its own; the two are never merged."
            }));
            lines
        }
        Row::PoolAgent(i) | Row::AddModel(i) => {
            let entry = editor.own_pool().and_then(|pool| pool.get(i));
            with_help(
                &entry.map_or(String::new(), |entry| {
                    pool_lines(std::slice::from_ref(entry))
                }),
                "Agents are listed by name. The order of their models is kept.",
            )
        }
        Row::PoolModel(..) => with_help(
            row_text(editor, row).1.trim(),
            "The order of an agent's models is kept.",
        ),
        Row::Overlay(i) => with_help(
            editor.overlays().get(i).map_or("", String::as_str),
            "Overlays apply in this order.",
        ),
        Row::AddOverlay => vec![
            Line::from("dir(), ssh(), env() or skill()"),
            Line::from(""),
            muted(
                "An overlay gives the task's containers a folder, an SSH key, environment \
                 variables or a skill.",
            ),
        ],
        Row::InheritedOverlay(i) => with_help(
            baseline
                .inherited_overlays
                .get(i)
                .map_or("", String::as_str),
            "The daemon adds this overlay to every run. Change it in the global configuration.",
        ),
        Row::Prerequisites => {
            let mut lines = Vec::new();
            if matches!(editor.draft.prerequisites, Change::Set(_)) {
                lines.push(Line::from("New decisions are in this draft."));
                lines.push(muted("Press r to see them in the review."));
                lines.push(Line::from(""));
            }
            lines.push(muted("Stored with the task"));
            if baseline.prerequisite_summary.is_empty() {
                lines.push(Line::from("No decisions"));
            }
            for line in &baseline.prerequisite_summary {
                lines.extend(whole(line));
            }
            lines.push(Line::from(""));
            lines.push(muted(
                "Which commit identity, SSH access and tokens runs may use. Runs never ask: \
                 without a decision they are denied.",
            ));
            lines
        }
    };
    if matches!(row, Row::Agent | Row::Model | Row::PoolMode | Row::AddAgent)
        && editor.is_new()
        && editor.custom_workspace()
    {
        details.insert(0, muted("The defaults shown are daemon-wide. The selected repository can supply its own settings."));
    }
    if row == Row::Model && (editor.row_changed(Row::Agent) || editor.row_changed(Row::PoolMode)) {
        details.push(muted("The inherited model shown is the opening value. Changing the leader or pool can change it."));
    }
    details
}

fn row_keys(editor: &SquadTaskEditor, row: Row) -> &'static str {
    match row {
        _ if editor.locked().is_some() => "[↑/↓] browse  [Esc] back",
        Row::Name | Row::Workspace | Row::MountScope if !editor.is_new() => {
            "[↑/↓] browse  [Esc] back"
        }
        Row::InheritedOverlay(_) => "[↑/↓] browse  [Esc] back",
        Row::Name | Row::Description | Row::Interval => {
            "[Enter] edit  [z] undo  [r] review  [Esc] back"
        }
        Row::Workspace => {
            "[Enter] choose a folder or repository  [u] default workspace  [r] review  [Esc] back"
        }
        Row::MountScope if editor.custom_workspace() && !editor.plain_folder() => {
            "[Enter/Space] change  [z] undo  [r] review  [Esc] back"
        }
        Row::MountScope => "[↑/↓] move  [r] review  [Esc] back",
        Row::Approval(_) => "[Enter] read and confirm  [r] review  [Esc] back",
        Row::Agent | Row::Model => {
            "[Enter] set own value  [u] use inherited  [z] undo  [r] review  [Esc] back"
        }
        Row::PoolMode if editor.own_pool().is_some() => {
            "[Enter] add agent  [u] use inherited pool  [z] undo  [r] review  [Esc] back"
        }
        Row::PoolMode => "[Enter] make the task's own pool  [z] undo  [r] review  [Esc] back",
        Row::PoolAgent(_) => {
            "[Enter] rename  [d] remove  [u] use inherited pool  [z] undo  [Esc] back"
        }
        Row::PoolModel(..) => {
            "[Enter] edit  [d] remove  [Shift-↑/↓ or K/J] move  [z] undo  [Esc] back"
        }
        Row::AddModel(_) | Row::AddAgent => "[Enter] add  [z] undo  [r] review  [Esc] back",
        Row::Overlay(_) => {
            "[Enter] edit  [d] remove  [Shift-↑/↓ or K/J] move  [z] undo  [Esc] back"
        }
        Row::AddOverlay => "[Enter] add  [z] undo  [r] review  [Esc] back",
        Row::Prerequisites => "[Enter] decide  [z] undo  [r] review  [Esc] back",
    }
}

fn input_label(target: TextTarget) -> (&'static str, &'static str) {
    match target {
        TextTarget::Name => ("Task name", "Name"),
        TextTarget::Description => ("Description", "Text"),
        TextTarget::Interval => ("Interval (30m, 6h, 24h)", "Interval"),
        TextTarget::WorkspacePath => ("Path of the folder or repository", "Path"),
        TextTarget::Agent => ("Leader agent", "Agent"),
        TextTarget::Model => ("Leader model", "Model"),
        TextTarget::Overlay(_) => ("Overlay: dir() ssh() env() skill()", "Overlay"),
        TextTarget::PoolAgent(_) => ("Agent name", "Agent"),
        TextTarget::PoolModel(..) => ("Model name", "Model"),
    }
}

fn section_summary(editor: &SquadTaskEditor, section: &TaskEditorSection) -> String {
    let count = |n: usize, noun: &str| match n {
        0 => format!("no {noun}s"),
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    };
    match section {
        TaskEditorSection::Details => format!(
            "every {} · {}",
            editor.interval(),
            if editor.description().trim().is_empty() {
                "no description yet".into()
            } else {
                first_line(editor.description())
            }
        ),
        TaskEditorSection::Workspace => workspace_text(editor),
        TaskEditorSection::Agents => format!(
            "{} · {}",
            match (editor.own_agent(), &editor.baseline.agent.inherited) {
                (Some(own), _) => format!("own leader {own}"),
                (None, Some(inherited)) => format!("inherited leader {inherited}"),
                (None, None) => "default leader".into(),
            },
            match editor.own_pool() {
                Some(pool) => format!("own pool of {}", count(pool.len(), "agent")),
                None => "inherited pool".into(),
            }
        ),
        TaskEditorSection::Overlays => count(editor.overlays().len(), "overlay"),
        TaskEditorSection::Prerequisites => prerequisites_value(editor),
        TaskEditorSection::Review if editor.save_offered() => "ready to save".into(),
        TaskEditorSection::Review if editor.dirty() => "unsaved changes".into(),
        TaskEditorSection::Review => "no changes".into(),
    }
}

fn section_overview(editor: &SquadTaskEditor, section: &TaskEditorSection) -> (String, String) {
    let rows = editor.rows(section);
    let mut summary = section_summary(editor, section);
    let mut marks = String::new();
    let changed = editor.section_changed(section);
    let problems = rows
        .iter()
        .any(|row| editor.issues_for(*row).next().is_some());
    if editor.is_new() {
        match section {
            TaskEditorSection::Details => {
                let missing: Vec<_> = rows
                    .iter()
                    .filter_map(|&row| missing_detail(editor, row))
                    .collect();
                if !missing.is_empty() {
                    summary = format!("Missing {}", missing.join(", "));
                    marks.push_str("  [required]");
                }
            }
            TaskEditorSection::Workspace if !editor.approvals.is_empty() => {
                marks.push_str("  [confirm]");
            }
            TaskEditorSection::Review => {}
            _ if !problems && !changed => marks.push_str("  [optional]"),
            _ => {}
        }
    }
    if marks.is_empty() && changed {
        marks.push_str("  [changed]");
    }
    if problems {
        marks.push_str("  [!]");
    }
    (summary, marks)
}

/// Problems that belong to no field, for the overview.
fn general_issues(editor: &SquadTaskEditor) -> impl Iterator<Item = &TaskEditorIssue> {
    editor.issues.iter().filter(|issue| {
        matches!(
            issue.field,
            TaskEditorField::General | TaskEditorField::Revision | TaskEditorField::Target
        ) && issue.code != TaskEditorIssueCode::NoChanges
    })
}

fn issue_line(issue: &TaskEditorIssue) -> String {
    use TaskEditorField as F;
    let field = match &issue.field {
        F::Name => "Name".into(),
        F::Workspace => "Workspace".into(),
        F::MountScope => "Mount scope".into(),
        F::Description => "Description".into(),
        F::Interval => "Interval".into(),
        F::Agent => "Leader agent".into(),
        F::Model => "Leader model".into(),
        F::Overlay(i) => format!("Overlay {}", i + 1),
        F::Overlays => "Overlays".into(),
        F::Pool(i) => format!("Pool agent {}", i + 1),
        F::PoolList => "Agent pool".into(),
        F::Prerequisites => "Prerequisites".into(),
        F::Revision | F::Target | F::General => String::new(),
    };
    let message = terminal_safe_text(&issue.message);
    if field.is_empty() {
        format!("! {message}")
    } else {
        format!("! {field}: {message}")
    }
}

const RUNNING_NOTE: &str =
    "A run is in progress. It keeps its settings; changes apply to later evaluations and runs.";

fn overview(editor: &SquadTaskEditor, width: u16) -> (Vec<String>, usize) {
    let mut lines: Vec<String> = general_issues(editor).map(issue_line).collect();
    if editor.baseline.running {
        lines.push(RUNNING_NOTE.into());
    }
    if let Some(error) = &editor.baseline.config_error {
        lines.push(format!(
            "! The task's config.json cannot be read, so its agent pool cannot be changed: {}",
            terminal_safe_line(error)
        ));
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let selected = editor.overview.selected(SECTIONS.len());
    let cursor = lines.len() + selected;
    for (i, section) in SECTIONS.iter().enumerate() {
        let (summary, marks) = section_overview(editor, section);
        let body = format!(
            "{} {:<22} {}",
            if i == selected { "›" } else { " " },
            section_title(section),
            terminal_safe_line(&summary),
        );
        // One row per section, whatever the values are.
        let room = usize::from(width)
            .saturating_sub(unicode_width::UnicodeWidthStr::width(marks.as_str()));
        lines.push(format!("{}{marks}", truncate_display(&body, room)));
    }
    (lines, cursor)
}

/// One pending change; a value of several lines gets a block of its own.
fn push_change(lines: &mut Vec<String>, change: &TaskPendingChange) {
    let safe = |value: &Option<String>| value.as_deref().map(terminal_safe_text);
    let (from, to) = (safe(&change.from), safe(&change.to));
    let long = |value: &Option<String>| value.as_ref().is_some_and(|value| value.contains('\n'));
    if !long(&from) && !long(&to) {
        lines.push(change_line(&change.label, from.as_deref(), to.as_deref()));
        return;
    }
    lines.push(format!("  {}:", change.label));
    for (label, value) in [("Before", from), ("After", to)] {
        if let Some(value) = value {
            lines.push(format!("    {label}"));
            if value.is_empty() {
                lines.push("      (none)".into());
            } else {
                lines.extend(value.split('\n').map(|line| format!("      {line}")));
            }
        }
    }
}

fn review(editor: &SquadTaskEditor) -> Vec<String> {
    let mut lines = Vec::new();
    if editor.save_offered() {
        lines.push("✓ The draft is ready. Press Enter or s to save it.".into());
        lines.push(String::new());
    }
    let issues: Vec<_> = editor
        .issues
        .iter()
        .filter(|issue| {
            issue.code != TaskEditorIssueCode::NoChanges
                // Listed with their own prompt below.
                && issue.code != TaskEditorIssueCode::ApprovalRequired
        })
        .collect();
    if !issues.is_empty() {
        lines.push(format!("{HEADING}Problems"));
        lines.extend(issues.into_iter().map(issue_line));
        lines.push(String::new());
    }
    if !editor.approvals.is_empty() {
        lines.push(format!("{HEADING}Confirmations needed"));
        for approval in &editor.approvals {
            lines.push(format!(
                "! {}: {}",
                terminal_safe_line(&approval.title),
                terminal_safe_line(&approval.path.display().to_string())
            ));
        }
        lines.push("  Press a to read and answer.".into());
        lines.push(String::new());
    }
    lines.push(format!("{HEADING}Pending changes"));
    match &editor.preview {
        Some(preview) if preview.changes.is_empty() => lines.push("  No pending changes".into()),
        Some(preview) => {
            for change in &preview.changes {
                push_change(&mut lines, change);
            }
        }
        None if !editor.dirty() && !editor.is_new() => lines.push("  No pending changes".into()),
        None => {
            for section in &SECTIONS {
                if *section == TaskEditorSection::Overlays && editor.section_changed(section) {
                    lines.push("  Overlays:".into());
                    if editor.overlays().is_empty() {
                        lines.push("    (none)".into());
                    } else {
                        lines.extend(
                            editor
                                .overlays()
                                .iter()
                                .map(|overlay| format!("    {}", terminal_safe_line(overlay))),
                        );
                    }
                    continue;
                }
                for row in editor.rows(section) {
                    if editor.row_changed(row) {
                        let (label, value) = row_text(editor, row);
                        let label = label.split("  [").next().unwrap_or_default().trim();
                        lines.push(format!("  {label}: {}", value.trim()));
                    }
                }
            }
            if editor.locked().is_none() {
                lines.push("  Not checked yet. Press r to check the draft before saving.".into());
            }
        }
    }
    if let Some(workspace) = editor
        .preview
        .as_ref()
        .and_then(|preview| preview.workspace.as_ref())
        .filter(|_| editor.is_new())
    {
        lines.push(String::new());
        lines.push(format!("{HEADING}Captured for good"));
        lines.push(format!(
            "  Workspace: {}",
            terminal_safe_line(&workspace.repo_scope.display().to_string())
        ));
        lines.push(format!(
            "  Mount scope: {}",
            scope_label(workspace.mount_scope)
        ));
        lines.push(format!(
            "  Runs work in {}",
            if workspace.uses_worktree {
                "their own worktree"
            } else {
                "this folder directly"
            }
        ));
    }
    if editor.is_new() && !matches!(editor.draft.prerequisites, Change::Set(_)) {
        lines.push(String::new());
        lines.push(
            "  No prerequisite decisions: runs are denied commit identity, SSH and tokens.".into(),
        );
    }
    if editor.baseline.running {
        lines.push(String::new());
        lines.push(format!("  {RUNNING_NOTE}"));
    }
    lines
}

fn review_footer(editor: &SquadTaskEditor) -> String {
    let mut keys = Vec::new();
    if editor.save_offered() {
        keys.push("[Enter/s] save");
    } else if editor.locked().is_none() {
        if !editor.approvals.is_empty() {
            keys.push("[a] confirm");
        }
        if editor.first_problem().is_some() {
            keys.push("[Enter] go to problem");
        }
    }
    keys.push(match (&editor.link, &editor.state) {
        _ if editor.lost_create_save() => "",
        (Link::Lost(_), _) => "[r] reconnect",
        (_, TaskEditorState::Stale) => "[r] review against latest",
        (_, TaskEditorState::Deleted) => "",
        _ => "[r] check again",
    });
    keys.push("[PgUp/PgDn] scroll");
    keys.push("[Esc] back");
    keys.retain(|key| !key.is_empty());
    keys.join("  ")
}

/// The multiline description, on a screen of its own.
fn render_description(editor: &SquadTaskEditor, area: Rect, frame: &mut Frame) {
    let Some(input) = &editor.text else { return };
    let inner = text_screen_frame(&dialog_title(editor), area, frame);
    if inner.is_empty() {
        return;
    }
    let (hint, warn) = if editor.confirm_text {
        (
            "Drop the text you changed?  [d] drop it  [Esc/k] keep editing",
            true,
        )
    } else if editor.locked().is_some() {
        ("Draft locked. [Ctrl-S] keep typed text  [Esc] cancel", true)
    } else {
        (
            "[Ctrl-S or Ctrl-Enter] done  [Enter] new line  [Esc] cancel",
            false,
        )
    };
    let hint_rows = (wrapped_rows(&[Line::from(hint)], inner.width) as u16)
        .min(inner.height.saturating_sub(1))
        .min(2);
    let heading = u16::from(inner.height >= 8);
    if heading > 0 {
        frame.render_widget(
            Paragraph::new("Description: when the task acts and what it does").style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }
    let body = Rect::new(
        inner.x,
        inner.y + heading,
        inner.width,
        inner.height.saturating_sub(heading + hint_rows),
    );
    // Too short for a frame: show the row being typed instead of nothing.
    if body.height >= 3 {
        render_textarea(&input.edit, body, frame);
    } else if body.height > 0 {
        input.edit.set_page_rows(1);
        let layout = input.edit.wrapped(body.width.into());
        let (row, column) = layout.cursor_position(input.edit.cursor);
        let row_area = Rect::new(body.x, body.y, body.width, 1);
        frame.render_widget(Paragraph::new(layout.line(row).to_string()), row_area);
        frame.set_cursor_position(Position::new(
            body.x + (column as u16).min(body.width.saturating_sub(1)),
            body.y,
        ));
    }
    if hint_rows > 0 {
        frame.render_widget(
            Paragraph::new(hint)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(if warn { Color::Yellow } else { Color::DarkGray })),
            Rect::new(inner.x, inner.bottom() - hint_rows, inner.width, hint_rows),
        );
    }
}

fn render_section(
    editor: &SquadTaskEditor,
    section: &TaskEditorSection,
    row: Row,
    area: Rect,
    frame: &mut Frame,
) {
    let rows = editor.rows(section);
    let mut issues: Vec<String> = editor
        .issues_for(row)
        .map(|issue| terminal_safe_line(&issue.message))
        .collect();
    let banner = state_banner(editor);
    issues.extend(banner.clone());
    let waiting = editor.link == Link::Waiting;
    let notice = editor.notice.clone().or(banner);
    let label = row_text(editor, row).0;
    render_list_inspector(
        ListInspector {
            title: &dialog_title(editor),
            heading: section_title(section),
            dirty: editor.dirty(),
            clean_label: if editor.is_new() {
                "Not created yet"
            } else {
                "Saved"
            },
            list_title: section_title(section),
            rows: rows.iter().map(|row| row_text(editor, *row)).collect(),
            cursor: editor.list(section),
            list_focused: editor.text.is_none(),
            inspector_title: label.trim(),
            inspector_lines: &|_| row_details(editor, row),
            inspector_focused: editor.text.is_some(),
            inspector_scroll: Some(editor.inspector(section)),
            issues,
            input: editor.text.as_ref().map(|input| InspectorInput {
                label: input_label(input.target).0,
                edit: &input.edit,
            }),
            status_is_notice: notice.is_some(),
            status: notice.unwrap_or_else(|| {
                "Changes stay in your draft until you save from Review and save.".into()
            }),
            help: if waiting {
                "Working…  [Ctrl-C] stop"
            } else if editor.text.is_some() {
                "[Enter] done  [Esc] cancel"
            } else {
                row_keys(editor, row)
            },
        },
        area,
        frame,
    );
}

/// The narrow or short terminal's section: rows, then the selected row's
/// details, as one scrolling screen.
fn section_lines(
    editor: &SquadTaskEditor,
    section: &TaskEditorSection,
    selected: Row,
    width: u16,
) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let mut cursor = 0;
    for row in editor.rows(section) {
        let (label, value) = row_text(editor, row);
        if row == selected {
            cursor = lines.len();
        }
        let line = format!(
            "{} {label}: {}",
            if row == selected { "›" } else { " " },
            value.trim_start()
        );
        lines.push(truncate_display(&line, width.into()));
    }
    lines.push(String::new());
    lines.extend(editor.issues_for(selected).map(issue_line));
    lines.extend(
        row_details(editor, selected)
            .into_iter()
            .map(|line| format!("  {line}")),
    );
    (lines, cursor)
}

pub(in crate::frontend::tui::render) fn render(
    editor: &SquadTaskEditor,
    area: Rect,
    frame: &mut Frame,
) {
    editor.list_inspector_visible.set(false);
    let confirming = editor.confirm_discard || editor.confirm_approval.is_some();
    if !confirming
        && editor
            .text
            .as_ref()
            .is_some_and(|input| input.target == TextTarget::Description)
    {
        render_description(editor, area, frame);
        return;
    }
    let selected = match &editor.screen {
        Screen::Section(section) if *section != TaskEditorSection::Review => {
            let rows = editor.rows(section);
            Some((section, rows[editor.list(section).selected(rows.len())]))
        }
        _ => None,
    };
    if let Some((section, row)) = selected.filter(|_| !confirming && list_inspector_fits(area)) {
        editor.list_inspector_visible.set(true);
        render_section(editor, section, row, area, frame);
        return;
    }
    // Everything else is one scrolling text screen.
    let width = text_screen_width(area).max(1);
    let approval = editor
        .confirm_approval
        .and_then(|index| editor.approvals.get(index));
    let (heading, (lines, cursor_line), footer) = if editor.confirm_discard {
        (
            "Unsaved changes",
            (DISCARD_LINES.map(String::from).to_vec(), 0),
            DISCARD_FOOTER.to_string(),
        )
    } else if let Some(approval) = approval {
        let mut lines = vec![
            terminal_safe_line(&approval.title),
            format!(
                "  {}",
                terminal_safe_line(&approval.path.display().to_string())
            ),
            String::new(),
        ];
        lines.extend(
            terminal_safe_text(&approval.body)
                .split('\n')
                .map(str::to_owned),
        );
        (
            "Confirm the workspace",
            (lines, 0),
            "[y] use this folder  [n/Esc] not yet  [↑/↓] scroll".into(),
        )
    } else if let Some((section, row)) = selected {
        (
            section_title(section),
            section_lines(editor, section, row, width),
            if editor.text.is_some() {
                "[Enter] done  [Esc] cancel".into()
            } else {
                row_keys(editor, row).to_string()
            },
        )
    } else if editor.screen == Screen::Overview {
        (
            "Overview",
            overview(editor, width),
            match (&editor.link, &editor.state) {
                _ if editor.lost_create_save() => "[↑/↓] section  [Enter] open  [Esc] close".into(),
                (Link::Lost(_), _) => {
                    "[↑/↓] section  [Enter] open  [r] reconnect  [Esc] close".into()
                }
                (_, TaskEditorState::Deleted) => "[↑/↓] section  [Enter] open  [Esc] close".into(),
                (_, TaskEditorState::Uncertain { .. }) => {
                    "[↑/↓] section  [Enter] open  [r] check save  [Esc] close".into()
                }
                _ => "[↑/↓] section  [Enter] open  [r] review  [Esc] close".into(),
            },
        )
    } else {
        (
            section_title(&TaskEditorSection::Review),
            (review(editor), 0),
            review_footer(editor),
        )
    };
    let banner = state_banner(editor);
    let notice = match (&banner, &editor.notice) {
        _ if confirming => None,
        (Some(banner), Some(notice)) => Some(format!("{notice}\n{banner}")),
        (banner, notice) => banner.clone().or_else(|| notice.clone()),
    };
    let viewport = editor.viewport();
    let metrics = render_text_screen(
        TextScreen {
            title: &dialog_title(editor),
            heading,
            notice: notice.as_deref(),
            lines,
            cursor_line,
            scroll: viewport.offset.get(),
            follow_cursor: !viewport.detached.get(),
            footer: if editor.link == Link::Waiting {
                "Working…  [Ctrl-C] stop".into()
            } else {
                footer
            },
            footer_max_rows: 2,
            input: editor.text.as_ref().filter(|_| !confirming).map(|input| {
                let (label, short) = input_label(input.target);
                TextScreenInput {
                    label: label.into(),
                    short_label: short.into(),
                    edit: &input.edit,
                }
            }),
        },
        area,
        frame,
    );
    if let Some(metrics) = metrics {
        viewport
            .max
            .set(metrics.rows.saturating_sub(metrics.body_height));
        viewport.page_rows.set(metrics.body_height);
        viewport.applied.set(metrics.scroll);
    }
}

#[cfg(test)]
mod tests;
