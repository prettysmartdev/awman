//! Draft navigation, dirty and discard rules of the task editor, driven with
//! keys against views as Layer 2 sends them. Pure: no terminal or gateway.
use super::*;
use crate::data::fs::task_store::{Task, TaskStatus};
use crate::data::ids::TaskId;

fn revision(seed: &str) -> TaskDefinitionRevision {
    let now = awman_time::DateTime::UNIX_EPOCH;
    TaskDefinitionRevision::of(
        &Task {
            id: TaskId::parse("task_00000000000040008000000000000001").unwrap(),
            name: "nightly".into(),
            description: seed.into(),
            repo_scope: "/repo".into(),
            mount_scope: MountScope::GitRoot,
            overlays: vec![],
            interval_secs: 60,
            status: TaskStatus::Active,
            agent: None,
            model: None,
            backoff_until: None,
            created_at: now,
            updated_at: now,
            last_run_at: None,
            trigger_requested_at: None,
            last_run_status: None,
            last_run_phase: None,
            building_image: None,
            unmet_env: vec![],
            prerequisites: None,
        },
        None,
    )
}

fn inheriting<T>(value: T) -> OverrideView<T> {
    OverrideView {
        own: None,
        inherited: Some(value),
        inherited_from: "global configuration".into(),
    }
}

fn agent(name: &str, models: &[&str]) -> TaskPoolAgent {
    TaskPoolAgent {
        agent: name.into(),
        models: models.iter().map(|m| m.to_string()).collect(),
    }
}

fn view(baseline: TaskEditorBaseline) -> TaskEditorView {
    TaskEditorView {
        draft: candidate_from_baseline(&baseline),
        baseline,
        state: TaskEditorState::Editing,
        preview: None,
        issues: vec![],
        notice: None,
        focus: None,
    }
}

pub(crate) fn new_view() -> TaskEditorView {
    view(TaskEditorBaseline {
        target: TaskEditorTarget::New,
        revision: None,
        identity: None,
        description: String::new(),
        interval_secs: 21_600,
        interval_text: "6h".into(),
        agent: inheriting("codex".into()),
        model: inheriting("default-model".into()),
        overlays: vec![],
        inherited_overlays: vec!["env(CI)".into()],
        pool: inheriting(vec![agent("claude", &["opus"]), agent("codex", &["mini"])]),
        prerequisites: None,
        prerequisite_summary: vec![],
        config_error: None,
        running: false,
    })
}

pub(crate) fn existing_view() -> TaskEditorView {
    let mut baseline = new_view().baseline;
    baseline.target = TaskEditorTarget::Existing {
        task_id: TaskId::parse("task_00000000000040008000000000000001").unwrap(),
    };
    baseline.revision = Some(revision("first"));
    baseline.identity = Some(TaskIdentityView {
        task_id: TaskId::parse("task_00000000000040008000000000000001").unwrap(),
        name: "nightly".into(),
        repo_scope: "/a/long/repository/path/that/must/be/readable/in/full".into(),
        mount_scope: MountScope::GitRoot,
        uses_worktree: true,
        durable_workspace: "/home/tasks/nightly".into(),
        read_only_reason: "Captured when the task was created.".into(),
    });
    baseline.description = "Check the build\nReport – π 日本語".into();
    baseline.agent.own = Some("claude".into());
    baseline.overlays = vec!["env(ONE)".into(), "env(TWO)".into(), "env(THREE)".into()];
    view(baseline)
}

pub(crate) fn press(editor: &mut SquadTaskEditor, code: KeyCode) -> EditorEvent {
    editor.key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn chord(editor: &mut SquadTaskEditor, code: KeyCode, modifiers: KeyModifiers) -> EditorEvent {
    editor.key(KeyEvent::new(code, modifiers))
}

pub(crate) fn type_text(editor: &mut SquadTaskEditor, text: &str) {
    for ch in text.chars() {
        press(
            editor,
            if ch == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(ch)
            },
        );
    }
}

/// Open `section` and select `row` with the arrow keys.
pub(crate) fn go(editor: &mut SquadTaskEditor, section: TaskEditorSection, row: Row) {
    while editor.screen != Screen::Overview {
        press(editor, KeyCode::Esc);
    }
    press(editor, KeyCode::Home);
    for _ in 0..section_index(&section) {
        press(editor, KeyCode::Down);
    }
    press(editor, KeyCode::Enter);
    press(editor, KeyCode::Home);
    let at = editor
        .rows(&section)
        .iter()
        .position(|r| *r == row)
        .unwrap_or_else(|| panic!("no row {row:?}"));
    for _ in 0..at {
        press(editor, KeyCode::Down);
    }
}

fn preview(ok: bool, issues: Vec<TaskEditorIssue>) -> TaskEditorPreview {
    TaskEditorPreview {
        ok,
        current_revision: None,
        issues,
        changes: vec![],
        required_approvals: vec![],
        workspace: None,
        refreshed_baseline: None,
    }
}

/// Layer 2's answer to the draft that was sent.
fn answer(editor: &mut SquadTaskEditor, state: TaskEditorState, checked: TaskEditorPreview) {
    let next = TaskEditorView {
        baseline: editor.baseline.clone(),
        draft: editor.draft.clone(),
        state,
        issues: checked.issues.clone(),
        preview: Some(checked),
        notice: None,
        focus: None,
    };
    editor.apply_view(next);
}

/// `r`, answered by an admitted preview.
fn checked(editor: &mut SquadTaskEditor) {
    let event = press(editor, KeyCode::Char('r'));
    assert!(
        matches!(&event, EditorEvent::Answer(TaskEditorAction::Preview { candidate, .. })
            if *candidate == editor.draft),
        "{event:?}"
    );
    answer(editor, TaskEditorState::Editing, preview(true, vec![]));
}

fn set_interval(editor: &mut SquadTaskEditor, value: &str) {
    go(editor, TaskEditorSection::Details, Row::Interval);
    press(editor, KeyCode::Enter);
    while !editor.text.as_ref().unwrap().edit.text.is_empty() {
        press(editor, KeyCode::Backspace);
    }
    type_text(editor, value);
    press(editor, KeyCode::Enter);
}

#[test]
fn sections_are_visited_in_any_order_with_one_draft_and_their_own_selection() {
    let mut editor = SquadTaskEditor::new(new_view());
    assert!(!editor.dirty());
    go(&mut editor, TaskEditorSection::Overlays, Row::AddOverlay);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "env(TOKEN)");
    assert_eq!(press(&mut editor, KeyCode::Enter), EditorEvent::None);
    go(&mut editor, TaskEditorSection::Details, Row::Name);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "nightly");
    press(&mut editor, KeyCode::Enter);
    press(&mut editor, KeyCode::Down);
    press(&mut editor, KeyCode::Down);

    // Out and into another section, then back without moving the overview.
    press(&mut editor, KeyCode::Esc);
    assert_eq!(editor.overview.selected(SECTIONS.len()), 0);
    press(&mut editor, KeyCode::End);
    press(&mut editor, KeyCode::Home);
    press(&mut editor, KeyCode::Enter);
    let details = &TaskEditorSection::Details;
    assert_eq!(editor.list(details).selected(3), 2, "selection was lost");
    assert_eq!(editor.task_name(), "nightly");
    assert_eq!(editor.overlays(), ["env(TOKEN)"]);
    assert!(editor.dirty());
}

#[test]
fn returning_a_field_to_its_stored_value_is_not_a_change() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "2h");
    assert!(editor.dirty() && editor.row_changed(Row::Interval));
    set_interval(&mut editor, "6h");
    assert!(!editor.dirty());
    assert_eq!(editor.draft.interval, Change::Keep);
    // `z` undoes one field and leaves the others.
    set_interval(&mut editor, "2h");
    go(&mut editor, TaskEditorSection::Agents, Row::Agent);
    press(&mut editor, KeyCode::Char('u'));
    assert_eq!(editor.draft.agent, OverrideEdit::Inherit);
    press(&mut editor, KeyCode::Char('z'));
    assert_eq!(editor.draft.agent, OverrideEdit::Keep);
    assert_eq!(editor.interval(), "2h");
}

#[test]
fn escape_backs_out_one_level_and_a_dirty_exit_asks_first() {
    let mut editor = SquadTaskEditor::new(existing_view());
    assert_eq!(press(&mut editor, KeyCode::Esc), EditorEvent::Close);

    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Details, Row::Interval);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "9");
    press(&mut editor, KeyCode::Esc);
    assert!(
        editor.text.is_none() && !editor.dirty(),
        "Esc cancels one field"
    );
    assert_ne!(editor.screen, Screen::Overview);
    set_interval(&mut editor, "2h");
    press(&mut editor, KeyCode::Esc);
    assert_eq!(editor.screen, Screen::Overview);
    assert_eq!(press(&mut editor, KeyCode::Esc), EditorEvent::None);
    assert!(editor.confirm_discard);
    // Keeping is the default answer.
    assert_eq!(press(&mut editor, KeyCode::Enter), EditorEvent::None);
    assert!(!editor.confirm_discard);
    assert_eq!(editor.interval(), "2h");
    press(&mut editor, KeyCode::Esc);
    assert_eq!(press(&mut editor, KeyCode::Char('d')), EditorEvent::Close);
}

#[test]
fn the_description_is_multiline_unicode_and_a_changed_text_is_not_dropped_by_one_key() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "Wenn π fällt\n日本語 🦀");
    press(&mut editor, KeyCode::Esc);
    assert!(editor.confirm_text);
    press(&mut editor, KeyCode::Char('k'));
    chord(&mut editor, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(editor.description(), "Wenn π fällt\n日本語 🦀");
    // Opening and leaving it unchanged asks nothing.
    press(&mut editor, KeyCode::Enter);
    press(&mut editor, KeyCode::Esc);
    assert!(editor.text.is_none() && !editor.confirm_text);
    // Ctrl-C with typed text still open asks before leaving, and keeping
    // returns to that text.
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "!");
    chord(&mut editor, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(editor.confirm_discard);
    press(&mut editor, KeyCode::Esc);
    assert!(editor.text.as_ref().unwrap().edit.text.contains('!'));
}

#[test]
fn overlays_are_added_edited_reordered_removed_and_emptied() {
    let overlays = TaskEditorSection::Overlays;
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, overlays.clone(), Row::Overlay(0));
    chord(&mut editor, KeyCode::Down, KeyModifiers::SHIFT);
    press(&mut editor, KeyCode::Char('J'));
    assert_eq!(editor.overlays(), ["env(TWO)", "env(THREE)", "env(ONE)"]);
    assert_eq!(editor.list(&overlays).cursor, 2, "the entry keeps focus");
    press(&mut editor, KeyCode::Char('J'));
    press(&mut editor, KeyCode::Char('K'));
    press(&mut editor, KeyCode::Char('K'));
    assert!(!editor.dirty(), "the stored order is no change");
    for _ in 0..3 {
        press(&mut editor, KeyCode::Char('d'));
    }
    assert_eq!(editor.draft.overlays, Change::Set(vec![]));
    assert!(editor.overlays().is_empty() && editor.dirty());
    assert!(editor.section_changed(&TaskEditorSection::Overlays));
    // An inherited overlay is shown but is not the task's to change.
    go(&mut editor, overlays, Row::InheritedOverlay(0));
    press(&mut editor, KeyCode::Char('d'));
    assert!(editor.notice.is_some());
}

#[test]
fn inherited_values_are_never_written_by_other_edits() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "12h");
    assert_eq!(editor.draft.agent, OverrideEdit::Keep);
    assert_eq!(editor.draft.model, OverrideEdit::Keep);
    assert_eq!(editor.draft.pool, OverrideEdit::Keep);
    assert_eq!(editor.draft.overlays, Change::Keep);
    assert_eq!(editor.draft.prerequisites, Change::Keep);
}

#[test]
fn a_pool_starts_from_the_inherited_copy_and_emptying_it_inherits_again() {
    let agents = TaskEditorSection::Agents;
    let mut editor = SquadTaskEditor::new(existing_view());
    assert!(editor.own_pool().is_none());
    go(&mut editor, agents.clone(), Row::PoolMode);
    press(&mut editor, KeyCode::Enter);
    assert_eq!(editor.own_pool().unwrap().len(), 2);
    go(&mut editor, agents.clone(), Row::AddModel(0));
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "sonnet");
    press(&mut editor, KeyCode::Enter);
    go(&mut editor, agents.clone(), Row::PoolModel(0, 1));
    press(&mut editor, KeyCode::Char('K'));
    assert_eq!(editor.own_pool().unwrap()[0].models, ["sonnet", "opus"]);
    go(&mut editor, agents.clone(), Row::PoolAgent(1));
    press(&mut editor, KeyCode::Char('d'));
    go(&mut editor, agents, Row::PoolAgent(0));
    press(&mut editor, KeyCode::Char('d'));
    assert!(editor.own_pool().is_none());
    assert!(!editor.dirty());
}

#[test]
fn identity_fields_of_an_existing_task_are_read_only_with_the_reason() {
    let mut editor = SquadTaskEditor::new(existing_view());
    for (section, row) in [
        (TaskEditorSection::Details, Row::Name),
        (TaskEditorSection::Workspace, Row::Workspace),
        (TaskEditorSection::Workspace, Row::MountScope),
    ] {
        go(&mut editor, section, row);
        press(&mut editor, KeyCode::Enter);
        assert!(editor.text.is_none());
        assert_eq!(
            editor.notice.as_deref(),
            Some("Captured when the task was created.")
        );
        press(&mut editor, KeyCode::Char('u'));
        press(&mut editor, KeyCode::Char('z'));
    }
    assert!(!editor.dirty());
}

#[test]
fn a_workspace_approval_is_explicit_and_belongs_to_one_path() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Workspace, Row::Workspace);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "/parent");
    // Choosing a path asks Layer 2 what it needs.
    assert!(matches!(
        press(&mut editor, KeyCode::Enter),
        EditorEvent::Answer(TaskEditorAction::Preview { .. })
    ));
    let mut asked = preview(false, vec![]);
    asked.required_approvals = vec![RequiredApproval {
        kind: WorkspaceApprovalKind::ParentDirectory,
        path: "/parent".into(),
        title: "Mount a parent directory?".into(),
        body: "Everything below it is visible.".into(),
    }];
    answer(&mut editor, TaskEditorState::Editing, asked);
    assert!(!editor.save_offered());
    go(&mut editor, TaskEditorSection::Workspace, Row::Approval(0));
    press(&mut editor, KeyCode::Enter);
    // Enter is not an answer to this question.
    press(&mut editor, KeyCode::Enter);
    assert!(editor.confirm_approval.is_some());
    press(&mut editor, KeyCode::Char('n'));
    let approvals = |editor: &SquadTaskEditor| editor.draft.create.clone().unwrap().approvals;
    assert!(approvals(&editor).is_empty());
    press(&mut editor, KeyCode::Enter);
    assert!(matches!(
        press(&mut editor, KeyCode::Char('y')),
        EditorEvent::Answer(TaskEditorAction::Preview { .. })
    ));
    assert_eq!(approvals(&editor).len(), 1);
    answer(&mut editor, TaskEditorState::Editing, preview(true, vec![]));
    go(&mut editor, TaskEditorSection::Workspace, Row::Workspace);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "/other");
    press(&mut editor, KeyCode::Enter);
    assert!(approvals(&editor).is_empty(), "approval outlived its path");
}

#[test]
fn a_folder_that_is_no_repository_root_offers_no_mount_scope() {
    fn choose(editor: &mut SquadTaskEditor, path: &str, checked: TaskEditorPreview) {
        go(editor, TaskEditorSection::Workspace, Row::Workspace);
        press(editor, KeyCode::Enter);
        while !editor.text.as_ref().unwrap().edit.text.is_empty() {
            press(editor, KeyCode::Backspace);
        }
        type_text(editor, path);
        press(editor, KeyCode::Enter);
        answer(editor, TaskEditorState::Editing, checked);
        go(editor, TaskEditorSection::Workspace, Row::MountScope);
        press(editor, KeyCode::Enter);
    }
    let scope = |editor: &SquadTaskEditor| editor.draft.create.as_ref().unwrap().mount_scope;
    let mut editor = SquadTaskEditor::new(new_view());
    let mut asked = preview(false, vec![]);
    asked.required_approvals = vec![RequiredApproval {
        kind: WorkspaceApprovalKind::NonGitRoot,
        path: "/plain".into(),
        title: "Use a plain folder?".into(),
        body: "Runs work directly in it.".into(),
    }];
    choose(&mut editor, "/plain", asked);
    assert_eq!(scope(&editor), MountScope::GitRoot);
    assert!(editor.notice.is_some());
    // Confirming the folder does not bring the choice back; a repository does.
    go(&mut editor, TaskEditorSection::Workspace, Row::Approval(0));
    press(&mut editor, KeyCode::Enter);
    press(&mut editor, KeyCode::Char('y'));
    answer(&mut editor, TaskEditorState::Editing, preview(true, vec![]));
    assert!(editor.plain_folder());
    choose(&mut editor, "/repo", preview(true, vec![]));
    assert_eq!(scope(&editor), MountScope::Cwd);
}

#[test]
fn save_needs_a_changed_draft_that_was_checked_exactly_as_it_stands() {
    let mut editor = SquadTaskEditor::new(existing_view());
    checked(&mut editor);
    assert!(!editor.save_offered(), "nothing changed");
    set_interval(&mut editor, "2h");
    assert!(!editor.save_offered());
    checked(&mut editor);
    assert!(editor.save_offered());
    go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(0));
    press(&mut editor, KeyCode::Char('d'));
    assert!(!editor.save_offered(), "an edit needs another check");
    checked(&mut editor);
    let EditorEvent::Answer(TaskEditorAction::Save { candidate }) =
        press(&mut editor, KeyCode::Char('s'))
    else {
        panic!("no save");
    };
    assert_eq!(candidate, editor.draft);
    // One save at a time, whatever is pressed while it runs.
    assert_eq!(press(&mut editor, KeyCode::Char('s')), EditorEvent::None);
    assert_eq!(press(&mut editor, KeyCode::Enter), EditorEvent::None);
    assert_eq!(
        chord(&mut editor, KeyCode::Char('c'), KeyModifiers::CONTROL),
        EditorEvent::Interrupt
    );
}

#[test]
fn a_problem_keeps_the_draft_and_enter_goes_to_its_field() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "soon");
    press(&mut editor, KeyCode::Char('r'));
    let problem = TaskEditorIssue {
        code: TaskEditorIssueCode::Invalid,
        field: TaskEditorField::Interval,
        message: "not an interval".into(),
    };
    answer(
        &mut editor,
        TaskEditorState::Editing,
        preview(false, vec![problem]),
    );
    assert_eq!(editor.interval(), "soon");
    press(&mut editor, KeyCode::Enter);
    assert_eq!(editor.screen, Screen::Section(TaskEditorSection::Details));
    assert_eq!(editor.list(&TaskEditorSection::Details).cursor, 2);
    assert_eq!(editor.issues_for(Row::Interval).count(), 1);
}

#[test]
fn a_conflict_keeps_the_draft_and_needs_a_review_against_the_latest_version() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "2h");
    checked(&mut editor);
    press(&mut editor, KeyCode::Char('s'));
    let mut conflict = existing_view();
    conflict.baseline.revision = Some(revision("second"));
    conflict.baseline.description = "Changed elsewhere".into();
    conflict.draft = editor.draft.clone();
    conflict.state = TaskEditorState::Stale;
    editor.apply_view(conflict);
    assert_eq!(editor.interval(), "2h");
    assert_eq!(editor.description(), "Changed elsewhere");
    assert!(!editor.save_offered());
    assert_eq!(press(&mut editor, KeyCode::Char('s')), EditorEvent::None);
    assert_ne!(editor.draft.opening_revision, editor.baseline.revision);
    checked(&mut editor);
    assert_eq!(editor.draft.opening_revision, editor.baseline.revision);
    assert!(editor.save_offered());
}

#[test]
fn a_removed_task_can_be_read_but_not_edited_or_saved() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "2h");
    checked(&mut editor);
    press(&mut editor, KeyCode::Char('s'));
    answer(&mut editor, TaskEditorState::Deleted, preview(true, vec![]));
    assert!(!editor.save_offered());
    for key in ['s', 'r'] {
        assert_eq!(press(&mut editor, KeyCode::Char(key)), EditorEvent::None);
    }
    go(&mut editor, TaskEditorSection::Details, Row::Interval);
    press(&mut editor, KeyCode::Enter);
    assert!(editor.text.is_none());
    assert_eq!(editor.interval(), "2h");
}

#[test]
fn an_uncertain_save_is_only_reconciled_and_never_saved_twice() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Details, Row::Name);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "nightly");
    press(&mut editor, KeyCode::Enter);
    checked(&mut editor);
    press(&mut editor, KeyCode::Enter);
    let uncertain = TaskEditorState::Uncertain {
        message: "connection reset".into(),
    };
    answer(&mut editor, uncertain, preview(true, vec![]));
    assert!(!editor.save_offered());
    assert_eq!(press(&mut editor, KeyCode::Char('s')), EditorEvent::None);
    assert!(matches!(
        press(&mut editor, KeyCode::Char('r')),
        EditorEvent::Answer(TaskEditorAction::Reconcile { .. })
    ));
    // The command that owns the receipt dies. A new-task baseline cannot
    // answer what happened to that save, so this draft remains read-only.
    editor.lose("the daemon went away");
    assert!(matches!(&editor.link, Link::Lost(reason) if reason.contains("unknown")));
    assert_eq!(press(&mut editor, KeyCode::Char('r')), EditorEvent::None);
    editor.apply_view(new_view());
    assert_eq!(editor.task_name(), "nightly");
    assert!(editor.notice.as_deref().unwrap().contains("unknown"));
    go(&mut editor, TaskEditorSection::Details, Row::Name);
    press(&mut editor, KeyCode::Enter);
    assert!(editor.text.is_none());
    assert_eq!(editor.task_name(), "nightly");
    assert_eq!(press(&mut editor, KeyCode::Char('r')), EditorEvent::None);
    assert!(!editor.save_offered());
    press(&mut editor, KeyCode::Esc);
    press(&mut editor, KeyCode::Esc);
    assert!(editor.confirm_discard);
    assert_eq!(press(&mut editor, KeyCode::Char('d')), EditorEvent::Close);
}

#[test]
fn a_blank_interval_is_kept_for_the_authoritative_preview() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "");
    assert!(editor.text.is_none());
    assert_eq!(editor.interval(), "");
    assert!(matches!(
        press(&mut editor, KeyCode::Char('r')),
        EditorEvent::Answer(TaskEditorAction::Preview { candidate, .. })
            if candidate.interval == Change::Set(String::new())
    ));
}

#[test]
fn workspace_path_preserves_significant_whitespace() {
    let mut editor = SquadTaskEditor::new(new_view());
    go(&mut editor, TaskEditorSection::Workspace, Row::Workspace);
    press(&mut editor, KeyCode::Enter);
    let path = " leading space/trailing space ";
    type_text(&mut editor, path);
    let expected = TaskWorkspace::Custom(PathBuf::from(path));
    assert!(matches!(
        press(&mut editor, KeyCode::Enter),
        EditorEvent::Answer(TaskEditorAction::Preview { candidate, .. })
            if candidate.create.as_ref().is_some_and(|create| create.workspace == expected)
    ));
    assert_eq!(editor.draft.create.unwrap().workspace, expected);
}

#[test]
fn a_preview_answered_elsewhere_does_not_replace_the_local_candidate() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "2h");
    press(&mut editor, KeyCode::Char('r'));
    editor.answered_elsewhere();
    let mut other = existing_view();
    other.draft.interval = Change::Set("3h".into());
    other.preview = Some(preview(true, vec![]));
    editor.apply_view(other.clone());
    assert_eq!(editor.interval(), "2h");
    assert!(editor.preview.is_none());
    assert!(!editor.save_offered());

    editor.answered_elsewhere();
    other.state = TaskEditorState::Uncertain {
        message: "lost response".into(),
    };
    other.preview = None;
    editor.apply_view(other);
    assert!(matches!(
        press(&mut editor, KeyCode::Char('r')),
        EditorEvent::Answer(TaskEditorAction::Reconcile { .. })
    ));
    assert!(!editor.requested_save());
    editor.command_saved_elsewhere();
    assert!(matches!(editor.link, Link::Lost(_)));
    assert_eq!(editor.interval(), "2h");
}

#[test]
fn a_foreign_refresh_during_list_input_keeps_the_original_entry() {
    for changed in [true, false] {
        let mut editor = SquadTaskEditor::new(existing_view());
        go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(2));
        press(&mut editor, KeyCode::Enter);
        if changed {
            type_text(&mut editor, "-draft");
        }
        editor.answered_elsewhere();
        let mut latest = existing_view();
        latest.baseline.revision = Some(revision("second"));
        latest.baseline.overlays.clear();
        latest.draft = candidate_from_baseline(&latest.baseline);
        editor.apply_view(latest);
        assert_eq!(editor.state, TaskEditorState::Stale);
        press(&mut editor, KeyCode::Enter);
        assert!(editor.text.is_none());
        assert!(!editor.save_offered());
        if changed {
            assert_eq!(
                editor.overlays(),
                ["env(ONE)", "env(TWO)", "env(THREE)-draft"]
            );
            assert_eq!(editor.list(&TaskEditorSection::Overlays).cursor, 2);
            assert!(editor.dirty());
        } else {
            assert!(editor.overlays().is_empty());
            assert!(!editor.dirty());
        }
    }

    let mut first = existing_view();
    first.baseline.pool.own = Some(vec![agent("claude", &["opus", "sonnet"])]);
    let mut editor = SquadTaskEditor::new(first);
    go(&mut editor, TaskEditorSection::Agents, Row::PoolModel(0, 1));
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "-draft");
    editor.answered_elsewhere();
    let mut latest = existing_view();
    latest.baseline.revision = Some(revision("second"));
    latest.draft = candidate_from_baseline(&latest.baseline);
    editor.apply_view(latest);
    press(&mut editor, KeyCode::Enter);
    assert_eq!(
        editor.own_pool().unwrap().as_slice(),
        &[agent("claude", &["opus", "sonnet-draft"])]
    );
    assert_eq!(editor.state, TaskEditorState::Stale);
    assert!(!editor.save_offered());
}

#[test]
fn a_key_at_the_list_boundary_keeps_the_viewport() {
    let section = TaskEditorSection::Overlays;
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, section.clone(), Row::InheritedOverlay(0));
    editor.inspector(&section).offset.set(5);
    editor.viewport().offset.set(7);
    press(&mut editor, KeyCode::Down);
    assert_eq!(editor.inspector(&section).offset.get(), 5);
    assert_eq!(editor.viewport().offset.get(), 7);
    press(&mut editor, KeyCode::Up);
    assert_eq!(editor.inspector(&section).offset.get(), 0);
    assert_eq!(editor.viewport().offset.get(), 0);
}

#[test]
fn a_draft_locked_during_input_keeps_text_but_takes_no_new_edits() {
    let mut editor = SquadTaskEditor::new(existing_view());
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    press(&mut editor, KeyCode::Enter);
    let original = editor.text.as_ref().unwrap().edit.text.clone();
    editor.answered_elsewhere();
    let mut other = existing_view();
    other.state = TaskEditorState::Uncertain {
        message: "lost response".into(),
    };
    editor.apply_view(other);
    type_text(&mut editor, "extra\n");
    editor.paste("pasted");
    press(&mut editor, KeyCode::Backspace);
    assert_eq!(editor.text.as_ref().unwrap().edit.text, original);
    chord(&mut editor, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(editor.description(), original);
    assert!(editor.text.is_none());
    assert!(!editor.save_offered());
}

#[test]
fn paste_inserts_multiline_unicode_at_the_caret_without_running_commands() {
    let mut editor = SquadTaskEditor::new(new_view());
    editor.paste("n\ns\x03");
    assert!(!editor.dirty());
    go(&mut editor, TaskEditorSection::Details, Row::Description);
    press(&mut editor, KeyCode::Enter);
    type_text(&mut editor, "beforeafter");
    for _ in 0..5 {
        press(&mut editor, KeyCode::Left);
    }
    editor.paste("π\r\n\t日本\rs\x03");
    chord(&mut editor, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(editor.description(), "beforeπ\n\t日本\nsafter");
}

#[test]
fn a_lost_command_keeps_the_draft_open_for_editing_and_reconnects_to_the_same_task() {
    let mut editor = SquadTaskEditor::new(existing_view());
    set_interval(&mut editor, "2h");
    editor.lose("connection refused");
    go(&mut editor, TaskEditorSection::Overlays, Row::Overlay(0));
    press(&mut editor, KeyCode::Char('d'));
    assert_eq!(press(&mut editor, KeyCode::Char('r')), EditorEvent::Reopen);
    // Meanwhile the task was changed elsewhere.
    let mut latest = existing_view();
    latest.baseline.revision = Some(revision("second"));
    latest.draft = candidate_from_baseline(&latest.baseline);
    editor.apply_view(latest);
    assert_eq!(editor.interval(), "2h");
    assert_eq!(editor.overlays(), ["env(TWO)", "env(THREE)"]);
    assert_eq!(editor.state, TaskEditorState::Stale);
}
