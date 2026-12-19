//! Project settings and config-dialog editing journeys (WI 0166) through the
//! real key handler and renderer.
//!
//! Most journeys inject the command's row projection (`ProjectConfigEntry`
//! rows with shape and `meta`) into an editor opened from a real baseline, so
//! the TUI state machine — map member addition, lossless list entries,
//! dispositions and draft bookkeeping — is proven independently of how
//! Layer 2 computes the rows. One journey runs the whole round trip through
//! the command-owned instance.
use super::*;
use crate::data::config::show::{
    ConfigDisposition, ConfigEditValue, ConfigFileTarget, ConfigListEdit, ConfigListOp,
    ConfigPendingEntry, ConfigRowCapabilities, ConfigRowKind, ConfigRowMeta, ConfigScopeValues,
    ConfigShowRejectedEdit, ConfigShowRow,
};
use crate::data::dialog::DialogResponse;
use crate::data::project::{ProjectConfigEntry, ProjectSettingsContext, ProjectSettingsError};
use crate::frontend::tui::dialogs::config_edit::escape_entry;
use crate::frontend::tui::dialogs::project_editor::{ProjectEditor, TextTarget};
use crate::frontend::tui::dialogs::{ConfigShowState, Dialog, NewMapEntryPhase};
use serde_json::{json, Value};

macro_rules! case {
    ($name:literal $(,)?) => {
        crate::data::project::testing::sandbox(TestCase::component(concat!(
            "frontend::tui::app::project_navigation::tests::editor::settings::",
            $name
        )))
    };
}

const FLAGS: &str = "agents.flags";
const MODELS: &str = "workflows.dynamic.agentsToModels";
const GUIDANCE: &str = "workflows.dynamic.guidance";

fn caps(set: bool, add_member: bool, remove_override: bool) -> ConfigRowCapabilities {
    ConfigRowCapabilities {
        set,
        add_member,
        remove_override,
    }
}

fn row(
    key: &str,
    shape: ConfigRowKind,
    project: Option<Value>,
    effective: Option<Value>,
    provenance: &str,
    meta: ConfigRowMeta,
) -> ProjectConfigEntry {
    ProjectConfigEntry {
        key: key.into(),
        project_value: project,
        effective_value: effective,
        provenance: provenance.into(),
        settable: meta.capabilities.set,
        shape,
        meta,
    }
}

fn collection(path: &str, noun: &str, capabilities: ConfigRowCapabilities) -> ConfigRowMeta {
    ConfigRowMeta {
        collection: Some(path.into()),
        member_noun: Some(noun.into()),
        capabilities,
        disposition: ConfigDisposition::Collection,
        ..Default::default()
    }
}

/// The rows Layer 2 projects for an owner, per the WI 0166 disposition
/// table: both maps empty in the project (one inherited flag member), a
/// stored guidance list, a process-level stored override, an opaque object
/// and a setup-dependent path.
fn projected_rows(project_file: &str) -> Vec<ProjectConfigEntry> {
    vec![
        row(
            "agents.default",
            ConfigRowKind::Scalar,
            None,
            Some(json!("claude")),
            "default",
            ConfigRowMeta {
                capabilities: caps(true, false, false),
                ..Default::default()
            },
        ),
        row(
            MODELS,
            ConfigRowKind::MapHeader {
                child_prefix: format!("{MODELS}."),
            },
            None,
            None,
            "default",
            collection(MODELS, "models", caps(false, true, false)),
        ),
        row(
            FLAGS,
            ConfigRowKind::MapHeader {
                child_prefix: format!("{FLAGS}."),
            },
            None,
            None,
            "default",
            collection(FLAGS, "flags", caps(false, true, false)),
        ),
        row(
            "agents.flags.codex",
            ConfigRowKind::MapEntry,
            None,
            Some(json!(["--x"])),
            "global",
            collection(FLAGS, "flags", caps(true, true, false)),
        ),
        row(
            GUIDANCE,
            ConfigRowKind::ListHeader {
                child_prefix: format!("{GUIDANCE}."),
            },
            Some(json!(["Plan first, then implement"])),
            Some(json!(["global rule", "Plan first, then implement"])),
            "project",
            collection(GUIDANCE, "instruction", caps(false, true, true)),
        ),
        row(
            &format!("{GUIDANCE}.0"),
            ConfigRowKind::ListEntry,
            Some(json!("Plan first, then implement")),
            None,
            "project",
            ConfigRowMeta {
                list_index: Some(0),
                ..collection(GUIDANCE, "instruction", caps(true, true, true))
            },
        ),
        row(
            "tui.backend",
            ConfigRowKind::Scalar,
            Some(json!("daemon")),
            Some(json!("daemon")),
            "project",
            ConfigRowMeta {
                capabilities: caps(false, false, true),
                disposition: ConfigDisposition::Restricted,
                reason: Some(
                    "Process/startup setting: selecting a project does not switch the running backend."
                        .into(),
                ),
                ..Default::default()
            },
        ),
        row(
            "runtime.builtin.imageSource",
            ConfigRowKind::ObjectHeader,
            None,
            None,
            "default",
            ConfigRowMeta {
                disposition: ConfigDisposition::FileOnly,
                reason: Some("This is an object; edit it in the config file.".into()),
                file_target: Some(ConfigFileTarget {
                    path: project_file.into(),
                    json_key: "runtime.builtin.imageSource".into(),
                }),
                ..Default::default()
            },
        ),
        row(
            "skills.setupDir",
            ConfigRowKind::Scalar,
            None,
            None,
            "default",
            ConfigRowMeta {
                capabilities: caps(true, false, false),
                help: Some("Relative paths resolve from the primary repository root.".into()),
                context_dependent: true,
                ..Default::default()
            },
        ),
    ]
}

/// Open the editor on a real project and give it the projected rows.
fn open_with_rows(app: &mut App, id: ProjectId) -> String {
    open_editor(app, id);
    let mut base = baseline(app, id);
    let file = format!("{}/config.json", base.project_dir);
    base.config = projected_rows(&file);
    base.settings_error = None;
    base.settings_context = Some(ProjectSettingsContext {
        setup_source: base.setup_source,
        primary: crate::data::project::CandidatePrimary::Existing(base.primary),
        project_file: Some(file.clone()),
    });
    app.projects.editor = Some(ProjectEditor::new(base));
    open_section(app, "Project settings");
    file
}

fn editor(app: &App) -> &ProjectEditor {
    app.projects.editor.as_ref().unwrap()
}

fn selected_key(app: &App) -> String {
    editor(app).selected_setting().unwrap().key
}

/// Move the settings cursor to the row `key` with the arrow keys.
fn focus(app: &mut App, key: &str) {
    let want = editor(app)
        .settings_rows()
        .iter()
        .position(|r| r.key == key)
        .unwrap_or_else(|| panic!("no row {key}"));
    bare(app, KeyCode::Home);
    for _ in 0..want {
        bare(app, KeyCode::Down);
    }
    assert_eq!(selected_key(app), key);
}

fn staged(app: &App, key: &str) -> Option<CandidateConfigChange> {
    editor(app)
        .draft
        .config
        .iter()
        .find(|c| c.key() == key)
        .cloned()
}

fn set(key: &str, value: Value) -> CandidateConfigChange {
    CandidateConfigChange::Set {
        key: key.into(),
        value,
    }
}

fn input(app: &App) -> Option<(TextTarget, String)> {
    editor(app)
        .text
        .as_ref()
        .map(|(target, edit)| (target.clone(), edit.text.clone()))
}

fn clear_input(app: &mut App) {
    bare(app, KeyCode::End);
    while input(app).is_some_and(|(_, text)| !text.is_empty()) {
        bare(app, KeyCode::Backspace);
    }
}

#[tokio::test]
async fn map_members_are_added_from_empty_maps_edited_and_removed_in_the_draft() {
    let s = case!("map_members_are_added_from_empty_maps_edited_and_removed_in_the_draft");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let before = config_bytes(&app, billing);
    open_with_rows(&mut app, billing);

    // The empty map header is discoverable and advertises the add key.
    focus(&mut app, FLAGS);
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("Ctrl+N: add entry (flags)"), "{frame}");

    // An invalid spelling keeps the input with a corrective error.
    ctrl(&mut app, 'n');
    assert!(matches!(
        input(&app),
        Some((TextTarget::NewMember { .. }, _))
    ));
    assert!(draw(&mut app, 140, 44).contains("New agents.flags entry"));
    type_text(&mut app, "Bad.Name");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, "Bad.Name");
    assert!(editor(&app)
        .notice
        .as_ref()
        .unwrap()
        .contains("invalid name"));

    // A name present only in another layer opens its value for an explicit
    // project override instead of replacing anything.
    clear_input(&mut app);
    type_text(&mut app, "codex");
    bare(&mut app, KeyCode::Enter);
    let (target, text) = input(&app).unwrap();
    assert_eq!(target, TextTarget::Config("agents.flags.codex".into()));
    assert_eq!(text, "--x");
    assert!(editor(&app)
        .notice
        .as_ref()
        .unwrap()
        .contains("inherited from global"));
    type_text(&mut app, ", --y");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, "agents.flags.codex"),
        Some(set("agents.flags.codex", json!(["--x", "--y"])))
    );

    // A custom agent that is not installed: name, then a JSON array that
    // keeps a comma and quotes inside single arguments.
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "my-agent");
    bare(&mut app, KeyCode::Enter);
    assert!(matches!(
        input(&app),
        Some((TextTarget::MemberValue { ref key, .. }, _)) if key == "agents.flags.my-agent"
    ));
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("agents.flags.my-agent"), "{frame}");
    assert!(frame.contains("Enter: add to draft"), "{frame}");
    type_text(&mut app, r#"["--dir", "a,b", "say \"hi\""]"#);
    bare(&mut app, KeyCode::Enter);
    let flags = json!(["--dir", "a,b", "say \"hi\""]);
    assert_eq!(
        staged(&app, "agents.flags.my-agent"),
        Some(set("agents.flags.my-agent", flags.clone()))
    );
    assert_eq!(selected_key(&app), "agents.flags.my-agent");
    let rows = editor(&app).settings_rows();
    let at = rows
        .iter()
        .position(|r| r.key == "agents.flags.my-agent")
        .unwrap();
    assert_eq!(
        rows[at - 1].key,
        "agents.flags.codex",
        "added after the map's last member"
    );
    assert!(rows[at].added && rows[at].changed);

    // A schema-equivalent spelling is refused; Esc cancels only that input.
    ctrl(&mut app, 'n');
    type_text(&mut app, "my_agent");
    bare(&mut app, KeyCode::Enter);
    assert!(editor(&app)
        .notice
        .as_ref()
        .unwrap()
        .contains("differ only"));
    bare(&mut app, KeyCode::Esc);
    assert!(input(&app).is_none());
    assert_eq!(editor(&app).draft.config.len(), 2);
    // An all-digit name is valid; Esc at the value step adds nothing.
    ctrl(&mut app, 'n');
    type_text(&mut app, "42");
    bare(&mut app, KeyCode::Enter);
    assert!(matches!(
        input(&app),
        Some((TextTarget::MemberValue { .. }, _))
    ));
    bare(&mut app, KeyCode::Esc);
    assert_eq!(editor(&app).draft.config.len(), 2);

    // Re-adding the exact new name edits its draft entry, preloaded with a
    // round-trippable form; an unchanged commit keeps one coalesced change.
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "my-agent");
    bare(&mut app, KeyCode::Enter);
    let (target, text) = input(&app).unwrap();
    assert_eq!(target, TextTarget::Config("agents.flags.my-agent".into()));
    assert_eq!(text, r#"["--dir","a,b","say \"hi\""]"#);
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        editor(&app)
            .draft
            .config
            .iter()
            .filter(|c| c.key() == "agents.flags.my-agent")
            .count(),
        1
    );
    assert_eq!(
        staged(&app, "agents.flags.my-agent"),
        Some(set("agents.flags.my-agent", flags))
    );

    // Models use the familiar comma list.
    focus(&mut app, MODELS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "my-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "gpt-5, o3");
    bare(&mut app, KeyCode::Enter);
    let models = format!("{MODELS}.my-agent");
    assert_eq!(
        staged(&app, &models),
        Some(set(&models, json!(["gpt-5", "o3"])))
    );

    // Change markers survive leaving and re-entering the section.
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Project settings");
    assert_eq!(editor(&app).draft.config.len(), 3);
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("*"), "{frame}");

    // Removing an unsaved addition cancels it and keeps the cursor in range;
    // removing an inherited-only member is refused with an explanation.
    focus(&mut app, "agents.flags.my-agent");
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, "agents.flags.my-agent").is_none());
    assert!(!editor(&app)
        .settings_rows()
        .iter()
        .any(|r| r.key == "agents.flags.my-agent"));
    assert!(editor(&app).settings_cursor < editor(&app).settings_rows().len());
    focus(&mut app, "agents.flags.codex");
    bare(&mut app, KeyCode::Char('u'));
    assert!(
        staged(&app, "agents.flags.codex").is_none(),
        "cancels the override"
    );
    bare(&mut app, KeyCode::Char('u'));
    assert!(editor(&app)
        .notice
        .as_ref()
        .unwrap()
        .contains("inherited from global"));
    assert!(editor(&app)
        .settings_rows()
        .iter()
        .any(|r| r.key == "agents.flags.codex"));
    assert_eq!(
        editor(&app).draft.config,
        vec![set(&models, json!(["gpt-5", "o3"]))]
    );

    // Nothing was written by any of it.
    assert_eq!(config_bytes(&app, billing), before);
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn list_entries_are_edited_one_string_at_a_time_without_splitting() {
    let s = case!("list_entries_are_edited_one_string_at_a_time_without_splitting");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    let stored = "Plan first, then implement";
    let hard = "Use \"quotes\", commas, C:\\work and ünïcode\nthen a second line";

    // Append: one input is one entry, with escapes for the line break and
    // backslash. Only the project's own array is extended.
    focus(&mut app, GUIDANCE);
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("Ctrl+N: add instruction"), "{frame}");
    assert!(frame.contains("u: remove override (inherit)"), "{frame}");
    ctrl(&mut app, 'n');
    assert!(matches!(
        input(&app),
        Some((TextTarget::ListEntry { index: None, .. }, _))
    ));
    type_text(&mut app, &escape_entry(hard));
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, hard])))
    );
    assert_eq!(selected_key(&app), format!("{GUIDANCE}.1"));
    // A literal null is text, not an unset.
    ctrl(&mut app, 'n');
    type_text(&mut app, "null");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, hard, "null"])))
    );
    // A blank instruction is refused by the schema's rule; the input stays.
    ctrl(&mut app, 'n');
    type_text(&mut app, "   ");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, "   ");
    assert!(editor(&app).notice.is_some());
    bare(&mut app, KeyCode::Esc);

    // Rows follow the staged array; the stored entry is unchanged.
    let rows = editor(&app).settings_rows();
    let entries: Vec<_> = rows
        .iter()
        .filter(|r| r.shape == ConfigRowKind::ListEntry)
        .collect();
    assert_eq!(entries.len(), 3);
    assert!(!entries[0].changed && entries[1].changed && entries[2].changed);

    // Reopening an entry preloads it losslessly; an unchanged commit and an
    // edit both address the draft entry by its project-local position.
    focus(&mut app, &format!("{GUIDANCE}.1"));
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, escape_entry(hard));
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, hard, "null"])))
    );
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::End);
    type_text(&mut app, "!");
    bare(&mut app, KeyCode::Enter);
    let edited = format!("{hard}!");
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, edited, "null"])))
    );

    // Removing a middle entry, then editing the next one, uses the new
    // positions.
    focus(&mut app, &format!("{GUIDANCE}.1"));
    bare(&mut app, KeyCode::Char('u'));
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, "null"])))
    );
    focus(&mut app, &format!("{GUIDANCE}.1"));
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, "null");
    clear_input(&mut app);
    type_text(&mut app, "last, with a comma");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(set(GUIDANCE, json!([stored, "last, with a comma"])))
    );

    // Removing the added entry restores the stored list: no change remains.
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, GUIDANCE).is_none());
    // Removing the last stored entry leaves an explicit empty list, which
    // is distinct from removing the override.
    focus(&mut app, &format!("{GUIDANCE}.0"));
    bare(&mut app, KeyCode::Char('u'));
    assert_eq!(staged(&app, GUIDANCE), Some(set(GUIDANCE, json!([]))));
    assert!(draw(&mut app, 140, 44).contains("empty list *"));
    focus(&mut app, GUIDANCE);
    bare(&mut app, KeyCode::Char('u'));
    assert_eq!(
        staged(&app, GUIDANCE),
        Some(CandidateConfigChange::Unset {
            key: GUIDANCE.into()
        })
    );
    assert!(draw(&mut app, 140, 44).contains("(inherit) *"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn restricted_object_and_setup_dependent_rows_explain_themselves() {
    let s = case!("restricted_object_and_setup_dependent_rows_explain_themselves");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    let file = open_with_rows(&mut app, billing);

    // Process/startup: no set, but the stored override can be removed.
    focus(&mut app, "tui.backend");
    let keys = editor(&app).settings_keys();
    assert!(
        !keys.contains("Enter/e") && !keys.contains("Ctrl+N"),
        "{keys}"
    );
    assert!(keys.contains("u: inherit"), "{keys}");
    bare(&mut app, KeyCode::Enter);
    assert!(input(&app).is_none());
    assert!(editor(&app)
        .notice
        .as_ref()
        .unwrap()
        .contains("running backend"));
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("running backend"), "{frame}");
    bare(&mut app, KeyCode::Char('u'));
    assert_eq!(
        staged(&app, "tui.backend"),
        Some(CandidateConfigChange::Unset {
            key: "tui.backend".into()
        })
    );

    // Object rows name the exact file and never promise Ctrl+N.
    focus(&mut app, "runtime.builtin.imageSource");
    let keys = editor(&app).settings_keys();
    assert!(!keys.contains("Ctrl+N") && !keys.contains("u:"), "{keys}");
    ctrl(&mut app, 'n');
    assert!(input(&app).is_none());
    assert!(editor(&app).notice.as_ref().unwrap().contains(&file));
    let frame = draw(&mut app, 200, 50);
    assert!(frame.contains("config.json"), "{frame}");

    // Changing the setup source marks context-dependent help pending and
    // keeps the staged settings.
    focus(&mut app, "skills.setupDir");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "skills");
    bare(&mut app, KeyCode::Enter);
    let frame = draw(&mut app, 160, 48);
    assert!(!frame.contains("Pending validation"), "{frame}");
    app.projects
        .editor
        .as_mut()
        .unwrap()
        .draft
        .metadata
        .setup_source = SetupSource::Project;
    assert!(editor(&app).settings_pending());
    let frame = draw(&mut app, 160, 48);
    assert!(frame.contains("Pending validation"), "{frame}");
    assert!(frame.contains("pending"), "{frame}");
    assert!(staged(&app, "skills.setupDir").is_some());
    // Back on the overview, opening settings asks Layer 2 to refresh them.
    bare(&mut app, KeyCode::Esc);
    let want = editor(&app)
        .sections()
        .iter()
        .position(|s| s.title() == "Project settings")
        .unwrap();
    let editor_mut = app.projects.editor.as_mut().unwrap();
    editor_mut.overview_cursor = want;
    let action = editor_mut.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        action,
        crate::frontend::tui::dialogs::project_editor::EditorAction::Preview
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn a_settings_resolution_error_is_shown_with_recovery_not_an_empty_catalogue() {
    let s = case!("a_settings_resolution_error_is_shown_with_recovery_not_an_empty_catalogue");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    let mut base = baseline(&app, billing);
    base.config = vec![];
    // No context: opening the section must not ask for a refresh.
    base.settings_context = None;
    base.settings_error = Some(ProjectSettingsError {
        message: "global config is not valid JSON".into(),
        recovery: "Fix ~/.awman/config.json, then reopen the editor.".into(),
    });
    app.projects.editor = Some(ProjectEditor::new(base));
    let sections: Vec<_> = editor(&app).sections().iter().map(|s| s.title()).collect();
    assert!(sections.contains(&"Project settings"), "{sections:?}");
    assert!(sections.contains(&"Project details"));
    let overview = draw(&mut app, 120, 40);
    assert!(overview.contains("could not be loaded"), "{overview}");
    open_section(&mut app, "Project settings");
    for (width, height) in [(140, 44), (60, 20)] {
        let frame = draw(&mut app, width, height);
        assert!(
            frame.contains("not valid JSON"),
            "{width}x{height}\n{frame}"
        );
        assert!(frame.contains("Fix ~/.awman"), "{width}x{height}\n{frame}");
    }
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn narrow_terminals_show_derived_rows_and_keep_the_cursor_in_bounds() {
    let s = case!("narrow_terminals_show_derived_rows_and_keep_the_cursor_in_bounds");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "zz-last");
    bare(&mut app, KeyCode::Enter);
    let long = "x".repeat(300);
    type_text(&mut app, &long);
    bare(&mut app, KeyCode::Enter);
    // The fallback list shows the added row; truncation is display-only.
    let frame = draw(&mut app, 60, 14);
    assert!(frame.contains("agents.flags.zz-last"), "{frame}");
    assert_eq!(
        staged(&app, "agents.flags.zz-last"),
        Some(set("agents.flags.zz-last", json!([long])))
    );
    bare(&mut app, KeyCode::End);
    let last = editor(&app).settings_rows().len() - 1;
    assert_eq!(editor(&app).settings_cursor, last);
    focus(&mut app, "agents.flags.zz-last");
    bare(&mut app, KeyCode::Delete);
    let rows = editor(&app).settings_rows().len();
    assert!(editor(&app).settings_cursor < rows);
    bare(&mut app, KeyCode::PageDown);
    assert_eq!(editor(&app).settings_cursor, rows - 1);
    draw(&mut app, 60, 14);
    draw(&mut app, 30, 8);
    drop(app);
    drop(backend);
    s.finish();
}

/// The whole journey through the command-owned instance: both maps start
/// absent in every layer; members and a guidance entry are added, previewed
/// and saved once, and the editor reopens on the exact stored values.
#[tokio::test]
async fn owner_adds_map_members_and_guidance_then_reopens_the_exact_values() {
    let s = case!("owner_adds_map_members_and_guidance_then_reopens_the_exact_values");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project settings");
    let rows = editor(&app).settings_rows();
    assert!(
        rows.iter()
            .any(|r| r.key == FLAGS && matches!(r.shape, ConfigRowKind::MapHeader { .. })),
        "the command lists an empty agents.flags header: {:?}",
        rows.iter().map(|r| &r.key).collect::<Vec<_>>()
    );
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "my-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, r#"["--dir", "a,b"]"#);
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, "agents.flags.my-agent");
    bare(&mut app, KeyCode::Enter);
    clear_input(&mut app);
    type_text(&mut app, r#"["--dir", "changed,argument"]"#);
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "cancelled");
    bare(&mut app, KeyCode::Esc);
    ctrl(&mut app, 'n');
    type_text(&mut app, "temporary");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--temporary");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, "agents.flags.temporary");
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, "agents.flags.temporary").is_none());
    focus(&mut app, MODELS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "my-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "gpt-5, o3");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, GUIDANCE);
    ctrl(&mut app, 'n');
    type_text(&mut app, "Initial instruction");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, &format!("{GUIDANCE}.0"));
    bare(&mut app, KeyCode::Enter);
    clear_input(&mut app);
    type_text(&mut app, "Plan first, then implement");
    bare(&mut app, KeyCode::Enter);
    assert!(editor(&app).notice.is_none(), "{:?}", editor(&app).notice);
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(editor(&app).save_offered(), "{:?}", editor(&app).issues);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.projects.editor.is_none());
    let saved: Value = serde_json::from_str(&config_bytes(&app, billing)).unwrap();
    assert_eq!(
        saved["agents"]["flags"]["my-agent"],
        json!(["--dir", "changed,argument"])
    );
    assert_eq!(
        saved["workflows"]["dynamic"]["agentsToModels"]["my-agent"],
        json!(["gpt-5", "o3"])
    );
    assert_eq!(
        saved["workflows"]["dynamic"]["guidance"],
        json!(["Plan first, then implement"])
    );
    // Reopen: the stored values come back typed, and reopening an input is
    // lossless.
    open_editor(&mut app, billing);
    open_section(&mut app, "Project settings");
    focus(&mut app, "agents.flags.my-agent");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, r#"["--dir","changed,argument"]"#);
    bare(&mut app, KeyCode::Esc);
    focus(&mut app, &format!("{GUIDANCE}.0"));
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, "Plan first, then implement");
    bare(&mut app, KeyCode::Enter);
    assert!(
        editor(&app).draft.config.is_empty(),
        "an unchanged entry stages nothing"
    );
    drop(app);
    drop(backend);
    s.finish();
}

// ── Global/repo config dialog ────────────────────────────────────────────

fn show_row(
    field: &str,
    shape: ConfigRowKind,
    typed: ConfigScopeValues,
    meta: ConfigRowMeta,
) -> ConfigShowRow {
    let cell = |v: &Option<Value>| {
        v.as_ref()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    ConfigShowRow {
        project: String::new(),
        project_writable: false,
        field: field.into(),
        global: cell(&typed.global),
        repo: cell(&typed.repo),
        effective: cell(&typed.effective),
        read_only: !meta.capabilities.set,
        global_writable: meta.capabilities.set,
        repo_writable: meta.capabilities.set,
        value_hint: None,
        shape,
        typed,
        meta,
    }
}

/// A config dialog with guidance in both scopes (different lengths) and an
/// empty flags map.
fn config_dialog() -> ConfigShowState {
    let global = json!(["global one", "global, two"]);
    let repo = json!(["repo \"quoted\"\nmultiline"]);
    let header = ConfigScopeValues {
        global: Some(global.clone()),
        repo: Some(repo.clone()),
        effective: Some(json!([
            "global one",
            "global, two",
            "repo \"quoted\"\nmultiline"
        ])),
        ..Default::default()
    };
    let entry_meta = |n| ConfigRowMeta {
        list_index: Some(n),
        ..collection(GUIDANCE, "instruction", caps(true, true, true))
    };
    let rows = vec![
        show_row(
            FLAGS,
            ConfigRowKind::MapHeader {
                child_prefix: format!("{FLAGS}."),
            },
            Default::default(),
            collection(FLAGS, "flags", caps(false, true, false)),
        ),
        show_row(
            GUIDANCE,
            ConfigRowKind::ListHeader {
                child_prefix: format!("{GUIDANCE}."),
            },
            header.clone(),
            collection(GUIDANCE, "instruction", caps(false, true, true)),
        ),
        show_row(
            &format!("{GUIDANCE}.0"),
            ConfigRowKind::ListEntry,
            header.list_entry(0),
            entry_meta(0),
        ),
        show_row(
            &format!("{GUIDANCE}.1"),
            ConfigRowKind::ListEntry,
            header.list_entry(1),
            entry_meta(1),
        ),
    ];
    ConfigShowState {
        rows,
        selected: 0,
        editing: false,
        edit_column: 0,
        editor: crate::frontend::tui::text_edit::TextEdit::new(false),
        new_entry: None,
        error: None,
        context_pending: false,
        key_hints: None,
        inspector: Default::default(),
    }
}

/// Open the dialog as a command dialog whose responses land in `rx`.
fn open_dialog(app: &mut App, state: ConfigShowState) -> std::sync::mpsc::Receiver<DialogResponse> {
    let (tx, rx) = std::sync::mpsc::channel();
    let active = app.active_tab;
    app.tabs[active].dialog_response_tx = Some(tx);
    app.active_dialog = Some(Dialog::ConfigShow(state));
    app.command_dialog_active = true;
    rx
}

fn dialog(app: &App) -> &ConfigShowState {
    match &app.active_dialog {
        Some(Dialog::ConfigShow(state)) => state,
        _ => panic!("config dialog is not open"),
    }
}

fn select_row(app: &mut App, index: usize) {
    if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
        state.selected = index;
    }
}

fn edit_sent(
    rx: &std::sync::mpsc::Receiver<DialogResponse>,
) -> crate::data::config::show::ConfigEditRequest {
    match rx.try_recv() {
        Ok(DialogResponse::ConfigEdit(edit)) => edit,
        other => panic!("expected a config edit, got {other:?}"),
    }
}

fn list_items_of(edit: &crate::data::config::show::ConfigEditRequest) -> Vec<String> {
    match &edit.value {
        ConfigEditValue::List(list) => list.items.clone(),
        other => panic!("expected a typed list, got {other:?}"),
    }
}

#[tokio::test]
async fn missing_typed_value_never_seeds_from_display_text() {
    let s = case!("missing_typed_value_never_seeds_from_display_text");
    let (mut app, backend) = fixture(&s);
    let mut row = show_row(
        "agents.yolo.disallowedTools",
        ConfigRowKind::Scalar,
        Default::default(),
        Default::default(),
    );
    row.global = "one, two".into();
    row.read_only = false;
    row.global_writable = true;
    let mut state = config_dialog();
    state.rows = vec![row];
    let _rx = open_dialog(&mut app, state);
    bare(&mut app, KeyCode::Enter);
    assert!(dialog(&app).editing);
    assert_eq!(dialog(&app).editor.text, "");
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn config_dialog_list_entries_are_scope_local_and_typed() {
    let s = case!("config_dialog_list_entries_are_scope_local_and_typed");
    let (mut app, backend) = fixture(&s);

    // Append in the repo scope: only the repo array grows, by one verbatim
    // entry (commas kept), at the list key.
    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 1);
    bare(&mut app, KeyCode::Right);
    let frame = draw(&mut app, 160, 44);
    assert!(frame.contains("Ctrl+N"), "{frame}");
    assert!(frame.contains("=remove repo override"), "{frame}");
    ctrl(&mut app, 'n');
    assert_eq!(dialog(&app).new_entry, Some(NewMapEntryPhase::ListEntry));
    type_text(&mut app, "a, b, and c");
    bare(&mut app, KeyCode::Enter);
    let edit = edit_sent(&rx);
    assert_eq!((edit.field.as_str(), edit.global), (GUIDANCE, false));
    assert_eq!(
        list_items_of(&edit),
        vec![
            "repo \"quoted\"\nmultiline".to_string(),
            "a, b, and c".into()
        ]
    );

    // Edit global entry 1: preloaded verbatim, replaced at its global index.
    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 3);
    bare(&mut app, KeyCode::Enter);
    assert_eq!(dialog(&app).editor.text, "global, two");
    bare(&mut app, KeyCode::End);
    type_text(&mut app, ", three");
    bare(&mut app, KeyCode::Enter);
    let edit = edit_sent(&rx);
    assert!(edit.global);
    assert_eq!(
        list_items_of(&edit),
        vec!["global one", "global, two, three"]
    );

    // The repo multi-line entry reopens escaped and round-trips unchanged.
    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 2);
    bare(&mut app, KeyCode::Right);
    bare(&mut app, KeyCode::Enter);
    assert_eq!(dialog(&app).editor.text, "repo \"quoted\"\\nmultiline");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        list_items_of(&edit_sent(&rx)),
        vec!["repo \"quoted\"\nmultiline"]
    );

    // The repo scope has no entry 1: it cannot be removed through another
    // scope; d removes the global one; u on the header unsets the list key.
    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 3);
    bare(&mut app, KeyCode::Right);
    bare(&mut app, KeyCode::Char('d'));
    assert!(rx.try_recv().is_err());
    assert!(app.active_dialog.is_some());
    bare(&mut app, KeyCode::Left);
    bare(&mut app, KeyCode::Char('d'));
    let edit = edit_sent(&rx);
    assert_eq!(list_items_of(&edit), vec!["global one"]);
    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 1);
    bare(&mut app, KeyCode::Char('u'));
    let edit = edit_sent(&rx);
    assert_eq!(
        (edit.field.as_str(), &edit.value),
        (GUIDANCE, &ConfigEditValue::Unset)
    );

    // A rejected append reopens the same entry input with its text.
    let mut state = config_dialog();
    let rejected = ConfigShowRejectedEdit::of(
        &crate::data::config::show::ConfigEditRequest::list(
            GUIDANCE,
            ConfigListEdit {
                items: vec!["x".into()],
                pending: Some(ConfigPendingEntry {
                    op: ConfigListOp::Append,
                    index: 2,
                    input: "line\nbreak, kept".into(),
                }),
            },
            false,
        ),
        "too many instructions",
    );
    crate::frontend::tui::dialogs::reopen_rejected_config_edit(&mut state, rejected);
    assert_eq!(state.new_entry, Some(NewMapEntryPhase::ListEntry));
    assert_eq!(state.edit_column, 1);
    assert_eq!(state.editor.text, "line\\nbreak, kept");
    assert_eq!(state.error.as_deref(), Some("too many instructions"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn config_dialog_map_members_use_schema_names_and_typed_values() {
    let s = case!("config_dialog_map_members_use_schema_names_and_typed_values");
    let (mut app, backend) = fixture(&s);
    let rx = open_dialog(&mut app, config_dialog());
    ctrl(&mut app, 'n');
    assert_eq!(dialog(&app).new_entry, Some(NewMapEntryPhase::Key));
    type_text(&mut app, "Upper");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(dialog(&app).new_entry, Some(NewMapEntryPhase::Key));
    assert!(dialog(&app)
        .error
        .as_ref()
        .unwrap()
        .contains("invalid name"));
    for _ in 0..5 {
        bare(&mut app, KeyCode::Backspace);
    }
    // A custom agent that is not installed is a valid schema name.
    type_text(&mut app, "not-installed-7");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        dialog(&app).new_entry,
        Some(NewMapEntryPhase::Value {
            key: "not-installed-7".into()
        })
    );
    let frame = draw(&mut app, 160, 44);
    assert!(frame.contains("JSON array"), "{frame}");
    type_text(&mut app, r#"["--opt", "a,b"]"#);
    bare(&mut app, KeyCode::Enter);
    let edit = edit_sent(&rx);
    assert_eq!(edit.field, "agents.flags.not-installed-7");
    assert_eq!(list_items_of(&edit), vec!["--opt", "a,b"]);
    // Esc cancels the add without sending anything.
    let rx = open_dialog(&mut app, config_dialog());
    ctrl(&mut app, 'n');
    type_text(&mut app, "x");
    bare(&mut app, KeyCode::Esc);
    assert!(dialog(&app).new_entry.is_none() && !dialog(&app).editing);
    assert!(rx.try_recv().is_err());
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn long_collection_inputs_keep_the_cursor_visible_and_submit_exact_text() {
    let s = case!("long_collection_inputs_keep_the_cursor_visible_and_submit_exact_text");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "new-agent");
    bare(&mut app, KeyCode::Enter);
    let token = format!("{}TAIL", "日本語".repeat(80));
    let value = json!([token]);
    type_text(&mut app, &value.to_string());
    for (w, h) in [(80, 24), (140, 44), (30, 8)] {
        let frame = draw(&mut app, w, h);
        assert!(frame.contains("TAIL"), "{w}x{h}: {frame}");
    }
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, "agents.flags.new-agent"),
        Some(set("agents.flags.new-agent", value))
    );

    let rx = open_dialog(&mut app, config_dialog());
    select_row(&mut app, 1);
    ctrl(&mut app, 'n');
    let entry = format!("{}TAIL", "日本語".repeat(80));
    type_text(&mut app, &entry);
    let frame = draw(&mut app, 80, 24);
    assert!(frame.contains("TAIL|"), "{frame}");
    bare(&mut app, KeyCode::Home);
    let frame = draw(&mut app, 80, 24);
    // Wide glyphs occupy an additional buffer cell in the rendered frame.
    assert!(frame.contains("|日"), "{frame}");
    bare(&mut app, KeyCode::End);
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        list_items_of(&edit_sent(&rx)),
        vec!["global one".to_string(), "global, two".into(), entry]
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn inspector_pages_full_help_without_moving_settings_or_project_selection() {
    let s = case!("inspector_pages_full_help_without_moving_settings_or_project_selection");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    let help = format!("{} FINAL_HELP", "Long path and setup help. ".repeat(50));
    let target = "runtime.builtin.imageSource";
    let object = &mut app
        .projects
        .editor
        .as_mut()
        .unwrap()
        .baseline
        .config
        .iter_mut()
        .find(|row| row.key == target)
        .unwrap()
        .meta;
    object.help = Some(help.clone());
    object.file_target.as_mut().unwrap().path =
        format!("/authorized/{}/config.json", "long folder name ".repeat(20));
    focus(&mut app, target);
    let selected_project = app.projects.projection.selected;
    let active = app.active_tab;
    for (w, h) in [(80, 24), (60, 20)] {
        let mut frames = draw(&mut app, w, h);
        for _ in 0..100 {
            press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
            frames.push_str(&draw(&mut app, w, h));
        }
        assert!(
            frames.contains("FINAL_HELP"),
            "{w}x{h}: inspector end inaccessible"
        );
        assert!(frames.contains("config.json"));
        assert_eq!(selected_key(&app), target);
        assert_eq!(app.active_tab, active);
        assert_eq!(app.projects.projection.selected, selected_project);
        for _ in 0..100 {
            press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
        }
    }
    focus(&mut app, GUIDANCE);
    ctrl(&mut app, 'n');
    let frame = draw(&mut app, 60, 20);
    assert!(frame.contains("line break"), "{frame}");
    bare(&mut app, KeyCode::Esc);

    let mut state = config_dialog();
    state.rows[1].meta.help = Some(help);
    let _rx = open_dialog(&mut app, state);
    select_row(&mut app, 1);
    let mut frames = draw(&mut app, 80, 24);
    for _ in 0..100 {
        press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
        frames.push_str(&draw(&mut app, 80, 24));
    }
    assert!(frames.contains("FINAL_HELP"));
    assert_eq!(dialog(&app).selected, 1);
    assert!(!dialog(&app).editing);
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn settings_refresh_preserves_key_focus_and_clamps_a_removed_selection() {
    let s = case!("settings_refresh_preserves_key_focus_and_clamps_a_removed_selection");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "draft-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--keep");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, "skills.setupDir");
    let editor = app.projects.editor.as_mut().unwrap();
    let mut base = editor.baseline.clone();
    base.config.retain(|row| row.key != "agents.flags.codex");
    let view = crate::data::project::ProjectSettingsView {
        context: base.settings_context.clone().unwrap(),
        entries: base.config.clone(),
        error: None,
    };
    editor.previewed(crate::data::project::ProjectEditorPreview {
        ok: true,
        baseline_revision: base.revision.clone(),
        issues: vec![],
        metadata_changes: vec![],
        config_changes: vec![],
        affected_bindings: vec![],
        settings: Some(view),
    });
    assert_eq!(editor.selected_setting().unwrap().key, "skills.setupDir");
    editor.baseline_refreshed(base.clone());
    assert_eq!(editor.selected_setting().unwrap().key, "skills.setupDir");
    base.config.retain(|row| row.key != "skills.setupDir");
    editor.refused(vec![], Some(base));
    assert!(editor.settings_cursor < editor.settings_rows().len());
    assert!(editor
        .draft
        .config
        .iter()
        .any(|change| change.key() == "agents.flags.draft-agent"));
    draw(&mut app, 80, 24);
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn map_override_inheritance_coalesces_member_edits_and_preserves_other_settings() {
    let s = case!("map_override_inheritance_coalesces_member_edits_and_preserves_other_settings");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project settings");
    for (name, value) in [("first", "--first"), ("second", "--second")] {
        focus(&mut app, FLAGS);
        ctrl(&mut app, 'n');
        type_text(&mut app, name);
        bare(&mut app, KeyCode::Enter);
        type_text(&mut app, value);
        bare(&mut app, KeyCode::Enter);
    }
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(editor(&app).save_offered());
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    open_editor(&mut app, billing);
    open_section(&mut app, "Project settings");
    let before = config_bytes(&app, billing);
    focus(&mut app, GUIDANCE);
    ctrl(&mut app, 'n');
    type_text(&mut app, "keep this, unchanged by map removal");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "temporary");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--temporary");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, FLAGS);
    assert!(editor(&app).settings_keys().contains("remove override"));
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, "agents.flags.temporary").is_none());
    assert!(matches!(
        staged(&app, FLAGS),
        Some(CandidateConfigChange::Unset { .. })
    ));
    assert!(staged(&app, GUIDANCE).is_some());
    assert!(editor(&app)
        .settings_rows()
        .iter()
        .find(|row| row.key == "agents.flags.first")
        .unwrap()
        .draft
        .is_none());
    assert_eq!(
        config_bytes(&app, billing),
        before,
        "all changes are still staged"
    );

    // An original member can be recreated after removal, then cancelled.
    focus(&mut app, "agents.flags.first");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--first");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(
        staged(&app, "agents.flags.first"),
        Some(set("agents.flags.first", json!(["--first"])))
    );
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, "agents.flags.first").is_none());
    assert!(staged(&app, FLAGS).is_some());

    // Restoring the complete original map clears all corresponding changes.
    for (name, value) in [("first", "--first"), ("second", "--second")] {
        focus(&mut app, &format!("agents.flags.{name}"));
        bare(&mut app, KeyCode::Enter);
        type_text(&mut app, value);
        bare(&mut app, KeyCode::Enter);
    }
    assert!(!editor(&app)
        .draft
        .config
        .iter()
        .any(|change| change.key().starts_with(FLAGS)));
    assert!(staged(&app, GUIDANCE).is_some());
    focus(&mut app, FLAGS);
    bare(&mut app, KeyCode::Char('u'));
    bare(&mut app, KeyCode::Esc);
    open_section(&mut app, "Review and save");
    settled(&mut app);
    assert!(editor(&app).save_offered(), "{:?}", editor(&app).issues);
    assert_eq!(
        config_bytes(&app, billing),
        before,
        "preview writes nothing"
    );
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    let stored: Value = serde_json::from_str(&config_bytes(&app, billing)).unwrap();
    assert!(stored["agents"].get("flags").is_none());
    assert_eq!(
        stored["workflows"]["dynamic"]["guidance"],
        json!(["keep this, unchanged by map removal"])
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn narrow_validation_errors_show_the_correction_and_keep_the_input_and_draft() {
    let s = case!("narrow_validation_errors_show_the_correction_and_keep_the_input_and_draft");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "keep-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--keep");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, MODELS);
    ctrl(&mut app, 'n');
    type_text(&mut app, &"a".repeat(63));
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "[1]");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(input(&app).unwrap().1, "[1]");
    let frame = draw(&mut app, 60, 20);
    assert!(
        frame.contains("JSON") && frame.contains("strings"),
        "{frame}"
    );
    assert!(frame.contains("[1]"), "{frame}");
    assert!(frame.contains("[Esc] cancel"), "{frame}");
    bare(&mut app, KeyCode::Esc);
    assert!(input(&app).is_none());
    assert_eq!(
        staged(&app, "agents.flags.keep-agent"),
        Some(set("agents.flags.keep-agent", json!(["--keep"])))
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn removing_the_only_new_list_entry_keeps_empty_until_header_inherit() {
    let s = case!("removing_the_only_new_list_entry_keeps_empty_until_header_inherit");
    let (mut app, backend) = fixture(&s);
    let (_, billing) = two_projects(&mut app, &s);
    open_with_rows(&mut app, billing);
    let base = &mut app.projects.editor.as_mut().unwrap().baseline;
    base.config
        .retain(|row| !matches!(row.shape, ConfigRowKind::ListEntry));
    let header = base
        .config
        .iter_mut()
        .find(|row| row.key == GUIDANCE)
        .unwrap();
    header.project_value = None;
    header.meta.capabilities.remove_override = false;
    header.effective_value = Some(json!(["inherited instruction"]));
    focus(&mut app, FLAGS);
    ctrl(&mut app, 'n');
    type_text(&mut app, "kept-agent");
    bare(&mut app, KeyCode::Enter);
    type_text(&mut app, "--keep");
    bare(&mut app, KeyCode::Enter);
    focus(&mut app, GUIDANCE);
    ctrl(&mut app, 'n');
    type_text(&mut app, "null");
    bare(&mut app, KeyCode::Enter);
    assert_eq!(staged(&app, GUIDANCE), Some(set(GUIDANCE, json!(["null"]))));
    bare(&mut app, KeyCode::Delete);
    assert_eq!(staged(&app, GUIDANCE), Some(set(GUIDANCE, json!([]))));
    focus(&mut app, GUIDANCE);
    let frame = draw(&mut app, 140, 44);
    assert!(frame.contains("empty list"), "{frame}");
    assert_eq!(
        editor(&app).selected_setting().unwrap().effective,
        Some(json!(["inherited instruction"]))
    );
    bare(&mut app, KeyCode::Char('u'));
    assert!(staged(&app, GUIDANCE).is_none());
    assert!(staged(&app, "agents.flags.kept-agent").is_some());
    drop(app);
    drop(backend);
    s.finish();
}
