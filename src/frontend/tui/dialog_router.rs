//! Dialog request/response routing: dismissal, submit (Enter), and text/
//! cursor editing for the currently active dialog, including the
//! ConfigShow dialog's inline-edit and add-mapping flows.

use super::app::App;
use crate::command::commands::squad::commands::SquadConfirmDecision;
use crate::command::dispatch::FrontendAction;

use super::dialogs::{self, workflow_choice_for_key, Dialog, DialogResponse, WorkflowChoice};
use super::key_handler;

/// Dismiss the active dialog, sending Dismissed to the command thread if needed.
pub(super) fn dismiss_dialog(app: &mut App) {
    // A confirmation carries what walking away from it means
    // (`Prompt::default_on_dismiss`), so Esc is answered out of the prompt
    // rather than assumed to be "no" here (WI 0114 F-19/F-55).
    if let Some(Dialog::SquadActionConfirm {
        action,
        name,
        prompt,
    }) = &app.active_dialog
    {
        let (action, name, decision) = (*action, name.clone(), prompt.default_on_dismiss);
        app.active_dialog = None;
        apply_squad_confirm(app, action, &name, decision);
        return;
    }
    if app.command_dialog_active {
        app.send_dialog_response(DialogResponse::Dismissed);
    }
    app.active_dialog = None;
    app.command_dialog_active = false;
}

/// Handle Enter key in a dialog context.
pub(super) fn handle_dialog_submit(app: &mut App) {
    let is_command = app.command_dialog_active;

    match &app.active_dialog {
        Some(Dialog::HostSettings(state)) if is_command => {
            if let Some(response) = state.submit() {
                app.send_dialog_response(response);
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        Some(Dialog::Keyed(state)) if is_command && state.keys.len() == 1 => {
            let ch = state.keys[0].0;
            app.send_dialog_response(DialogResponse::Char(ch));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }
        Some(Dialog::QuitConfirm) => {}
        Some(Dialog::CloseTabConfirm) => {}
        Some(Dialog::FatalError { .. }) => {
            app.active_dialog = None;
            app.should_quit = true;
        }
        // No command thread is waiting on a Notice: Enter just closes it.
        Some(Dialog::Notice { .. }) => {
            app.active_dialog = None;
        }

        Some(Dialog::TextInput { editor, .. }) if is_command => {
            let text = editor.text.clone();
            app.send_dialog_response(DialogResponse::Text(text));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }
        Some(Dialog::TextInput { editor, .. }) => {
            let path = editor.text.clone();
            app.active_dialog = None;
            key_handler::handle_new_tab_path(app, &path);
        }

        Some(Dialog::SecretInput { .. }) if is_command => {
            if let Some(Dialog::SecretInput { buffer, .. }) = &mut app.active_dialog {
                let secret = buffer.take();
                app.send_dialog_response(DialogResponse::Secret(secret));
            }
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        Some(Dialog::MultilineInput { editor, .. }) if is_command => {
            let text = editor.text.clone();
            app.send_dialog_response(DialogResponse::Text(text));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        Some(Dialog::ListPicker { selected, .. }) if is_command => {
            let idx = *selected;
            app.send_dialog_response(DialogResponse::Index(idx));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        Some(Dialog::ConfigShow(_)) if is_command => {
            config_show_submit(app);
        }

        Some(Dialog::NamingEditor(_)) if is_command => naming_editor_submit(app),

        Some(Dialog::WorkflowStepConfirm(_)) if is_command => {
            app.send_dialog_response(DialogResponse::Workflow(WorkflowChoice::LaunchNext));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        Some(Dialog::Review(state)) if is_command && state.accepts('\n') => {
            app.send_dialog_response(DialogResponse::Char('\n'));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        // A single-key Custom dialog is an acknowledgement, not a choice —
        // Enter accepts its one action. Multi-key Custom dialogs are real
        // choices and keep requiring the letter, so Enter cannot pick one of
        // several options by accident.
        Some(Dialog::Custom { keys, .. }) if is_command && keys.len() == 1 => {
            let ch = keys[0].0;
            app.send_dialog_response(DialogResponse::Char(ch));
            app.active_dialog = None;
            app.command_dialog_active = false;
        }

        // Enter on a run-history row opens that run's detail over the table,
        // so a reason or error too long for its column can be read in full.
        Some(Dialog::SquadTaskHistory(_)) => open_squad_run_detail(app),

        _ => {}
    }
}

/// Open the detail modal for the run-history row that is selected. A no-op
/// when the history is empty or a run's detail is already open.
fn open_squad_run_detail(app: &mut App) {
    let request = if let Some(Dialog::SquadTaskHistory(state)) = &mut app.active_dialog {
        if state.run_detail.is_some() {
            return;
        }
        state.runs.get(state.selected).map(|run| {
            state.run_detail = Some(dialogs::SquadRunDetailState {
                run: run.clone(),
                scroll: 0,
                max_scroll: std::cell::Cell::new(0),
                workflow: dialogs::RunWorkflowLoad::Loading,
                hscroll: 0,
                max_hscroll: std::cell::Cell::new(0),
            });
            (state.name.clone(), run.id.clone())
        })
    } else {
        None
    };
    if let Some((task, run)) = request {
        if let Some(squad) = app.active_tab_mut().squad.as_mut() {
            // Drop any cached result so a stale error (or another run's graph)
            // is never shown for the detail that is opening; the poller
            // fetches it afresh.
            if let Ok(mut snapshot) = squad.snapshot.lock() {
                snapshot.run_workflow = None;
            }
            if let Ok(mut request) = squad.run_workflow_request.lock() {
                *request = Some((task, run));
                squad.poll_wake.notify_one();
            }
        }
    }
}

/// Handle Enter in the ConfigShow dialog: advance the add-mapping flow, save
/// the active inline edit, or begin editing the selected row.
fn config_show_submit(app: &mut App) {
    use crate::command::commands::config::{ConfigEditRequest, ConfigRowKind};
    use crate::data::config::fields::{self, MapMemberName, ParsedEdit};
    use crate::data::config::show::{ConfigEditValue, ConfigListEdit};
    use crate::frontend::tui::dialogs::config_edit;
    use crate::frontend::tui::text_edit::TextEdit;
    use dialogs::NewMapEntryPhase;

    let mut toast: Option<String> = None;
    let mut response: Option<ConfigEditRequest> = None;
    let mut begin_edit = false;

    if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
        let global = state.global_column();
        // A failed check keeps the input and shows why (WI 0166).
        let refuse = |state: &mut dialogs::ConfigShowState, message: String| {
            state.error = Some(message);
        };
        match state.new_entry.clone() {
            // Phase 1 of Ctrl+N: the member name, checked by the config
            // schema's map-name and collision rules (not an agent list).
            Some(NewMapEntryPhase::Key) => {
                let name = state.editor.text.trim().to_string();
                let header = state.selected_header().map(|(index, row)| {
                    let path = row
                        .meta
                        .collection
                        .clone()
                        .unwrap_or_else(|| row.field.trim_end_matches('.').to_string());
                    let prefix = row.shape.child_prefix().unwrap_or_default().to_string();
                    let existing: Vec<String> = state.rows[index + 1..]
                        .iter()
                        .take_while(|r| r.shape == ConfigRowKind::MapEntry)
                        .filter_map(|r| r.field.strip_prefix(prefix.as_str()).map(str::to_owned))
                        .collect();
                    (path, existing)
                });
                match header {
                    _ if name.is_empty() => refuse(
                        state,
                        "Type a name for the new entry, or press Esc to cancel".into(),
                    ),
                    None => refuse(state, "Select a map row first".into()),
                    Some((path, existing)) => {
                        match fields::check_map_member(&path, &name, &existing) {
                            Err(error) => refuse(
                                state,
                                format!(
                                    "{error}. Choose another name ({}), or press Esc",
                                    config_edit::member_name_format()
                                ),
                            ),
                            Ok(MapMemberName::Existing { key }) => {
                                // Already present: edit it instead of replacing it.
                                if let Some(idx) = state.rows.iter().position(|r| r.field == key) {
                                    state.selected = idx;
                                    state.new_entry = None;
                                    state.editing = false;
                                    state.error = None;
                                    begin_edit = true;
                                    toast = Some(format!(
                                        "'{name}' already exists \u{2014} editing its value"
                                    ));
                                }
                            }
                            Ok(MapMemberName::New { .. }) => {
                                state.new_entry = Some(NewMapEntryPhase::Value { key: name });
                                state.editor = TextEdit::new(false);
                                state.error = None;
                            }
                        }
                    }
                }
            }
            // Phase 2 of Ctrl+N: the value, typed so item boundaries survive.
            Some(NewMapEntryPhase::Value { key }) => {
                let text = state.editor.text.clone();
                let field = state
                    .selected_header()
                    .and_then(|(_, row)| row.shape.child_prefix().map(|p| format!("{p}{key}")))
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    refuse(state, "Enter a value, or press Esc to cancel".into());
                } else {
                    match config_edit::parse_value(&field, &text) {
                        Ok(ParsedEdit::Set(serde_json::Value::Array(items))) => {
                            let items: Vec<String> = items
                                .into_iter()
                                .filter_map(|item| item.as_str().map(str::to_owned))
                                .collect();
                            response = state.selected_header().and_then(|(_, row)| {
                                ConfigEditRequest::new_member(
                                    &row.shape,
                                    &key,
                                    ConfigEditValue::List(ConfigListEdit::whole(items)),
                                    global,
                                )
                            });
                        }
                        Ok(ParsedEdit::Set(_)) => {
                            response = state.selected_header().and_then(|(_, row)| {
                                ConfigEditRequest::new_member(&row.shape, &key, text.trim(), global)
                            });
                        }
                        Ok(ParsedEdit::Unset) => refuse(
                            state,
                            "`null` would leave nothing to add; to store the text null, type [\"null\"]"
                                .into(),
                        ),
                        Err(error) => refuse(state, format!("{error}. Correct it, or press Esc")),
                    }
                }
            }
            // Append one entry to the selected scope's own list. Only that
            // scope's typed array is used: never the merged list.
            Some(NewMapEntryPhase::ListEntry) => {
                let entry = config_edit::unescape_entry(&state.editor.text);
                match list_scope_edit(state, |current| ConfigListEdit::append(current, &entry)) {
                    Ok((list, edit)) => match config_edit::check_list(&list, &edit.items) {
                        Ok(()) => response = Some(ConfigEditRequest::list(list, edit, global)),
                        Err(error) => {
                            refuse(state, format!("{error}. Correct the entry, or press Esc"))
                        }
                    },
                    Err(error) => refuse(state, error),
                }
            }
            None if state.editing => {
                let row = state.rows[state.selected].clone();
                if row.shape == ConfigRowKind::ListEntry {
                    let entry = config_edit::unescape_entry(&state.editor.text);
                    let index = row.meta.list_index.unwrap_or_default();
                    match list_scope_edit(state, |current| {
                        ConfigListEdit::replace(current, index, &entry)
                    }) {
                        Ok((list, edit)) => match config_edit::check_list(&list, &edit.items) {
                            Ok(()) => response = Some(ConfigEditRequest::list(list, edit, global)),
                            Err(error) => {
                                refuse(state, format!("{error}. Correct the entry, or press Esc"))
                            }
                        },
                        Err(error) => refuse(state, error),
                    }
                } else {
                    // A string list is sent typed (a JSON array keeps commas
                    // inside items); other values go as text, parsed by the
                    // command exactly like `config set`. Trimmed: stray
                    // whitespace would fail validation for numbers.
                    let text = state.editor.text.clone();
                    let string_list = fields::resolve(&row.field)
                        .is_ok_and(|r| r.key.kind == fields::ValueKind::StringList);
                    response =
                        match string_list.then(|| config_edit::parse_value(&row.field, &text)) {
                            Some(Ok(ParsedEdit::Set(serde_json::Value::Array(items)))) => {
                                Some(ConfigEditRequest::list(
                                    row.field.clone(),
                                    ConfigListEdit::whole(
                                        items
                                            .into_iter()
                                            .filter_map(|item| item.as_str().map(str::to_owned))
                                            .collect(),
                                    ),
                                    global,
                                ))
                            }
                            Some(Ok(ParsedEdit::Unset)) => {
                                Some(ConfigEditRequest::unset(row.field.clone(), global))
                            }
                            Some(Err(error)) => {
                                refuse(state, format!("{error}. Correct it, or press Esc"));
                                None
                            }
                            _ => Some(ConfigEditRequest::to_field(
                                row.field.clone(),
                                text.trim(),
                                global,
                            )),
                        };
                }
            }
            None => begin_edit = true,
        }
    }

    if begin_edit {
        config_show_begin_edit(app);
    }
    if let Some(text) = toast {
        app.status_bar.text = text;
    }
    if let Some(edit) = response {
        send_config_edit(app, edit);
    }
}

/// Send one edit; the command writes it and re-presents the table.
fn send_config_edit(app: &mut App, edit: crate::command::commands::config::ConfigEditRequest) {
    app.send_dialog_response(DialogResponse::ConfigEdit(edit));
    app.active_dialog = None;
    app.command_dialog_active = false;
}

/// Build a list edit of the selected list in the selected scope from that
/// scope's own typed array (the header row's). Refuses when the typed array
/// is missing while the scope displays entries: never rebuild a list from
/// display text.
fn list_scope_edit(
    state: &dialogs::ConfigShowState,
    build: impl FnOnce(
        Option<&serde_json::Value>,
    ) -> Result<
        crate::data::config::show::ConfigListEdit,
        crate::data::config::show::ListEditError,
    >,
) -> Result<(String, crate::data::config::show::ConfigListEdit), String> {
    let Some((_, header)) = state.selected_header() else {
        return Err("Select a list row first".into());
    };
    let list = header
        .meta
        .collection
        .clone()
        .unwrap_or_else(|| header.field.clone());
    let current = state.typed_in_scope(header);
    if current.is_none() && !state.display_in_scope(header).is_empty() {
        return Err(format!(
            "{list} has no editable values in this view; reopen the config dialog"
        ));
    }
    build(current)
        .map(|edit| (list, edit))
        .map_err(|error| error.to_string())
}

/// `d` on a list entry: remove it from the selected scope's own list. The
/// last entry leaves an explicit empty list (`u` on the header inherits).
fn config_show_remove_entry(app: &mut App) {
    use crate::command::commands::config::ConfigEditRequest;
    use crate::data::config::show::ConfigListEdit;
    let mut response = None;
    if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
        if !state.entry_remove_allowed() {
            app.status_bar.text = "This entry cannot be removed from this scope".into();
            return;
        }
        let index = state.rows[state.selected]
            .meta
            .list_index
            .unwrap_or_default();
        match list_scope_edit(state, |current| ConfigListEdit::remove(current, index)) {
            Ok((list, edit)) => {
                response = Some(ConfigEditRequest::list(list, edit, state.global_column()))
            }
            Err(error) => state.error = Some(error),
        }
    }
    if let Some(edit) = response {
        send_config_edit(app, edit);
    }
}

/// `u` on a list header or map member: remove the selected scope's override
/// (the list key or member key) so the value is inherited again.
fn config_show_unset(app: &mut App) {
    use crate::command::commands::config::ConfigEditRequest;
    let mut response = None;
    if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
        if !state.unset_allowed() {
            app.status_bar.text = "Nothing to remove in this scope".into();
            return;
        }
        let row = &state.rows[state.selected];
        let field = row
            .meta
            .collection
            .clone()
            .filter(|_| row.shape.is_header());
        response = Some(ConfigEditRequest::unset(
            field.unwrap_or_else(|| row.field.clone()),
            state.global_column(),
        ));
    }
    if let Some(edit) = response {
        send_config_edit(app, edit);
    }
}

/// Begin inline editing of the selected ConfigShow row (Enter or `e` in
/// browse mode). Snaps the edit column to a writable scope for scope-
/// restricted fields, and refuses read-only rows with a status-bar hint.
/// A collection header starts an add instead; a list entry opens that
/// scope's own entry, escaped so it fits one line without loss.
fn config_show_begin_edit(app: &mut App) {
    use crate::command::commands::config::ConfigRowKind;
    use crate::frontend::tui::dialogs::config_edit;
    let mut toast: Option<String> = None;

    if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
        if state.editing || state.new_entry.is_some() {
            return;
        }
        let Some(row) = state.rows.get(state.selected).cloned() else {
            return;
        };
        if row.shape.is_header() {
            if state.add_allowed() {
                state.new_entry = Some(match row.shape {
                    ConfigRowKind::ListHeader { .. } => dialogs::NewMapEntryPhase::ListEntry,
                    _ => dialogs::NewMapEntryPhase::Key,
                });
                state.editing = true;
                state.error = None;
                state.editor = crate::frontend::tui::text_edit::TextEdit::new(false);
            } else {
                toast = Some(
                    config_edit::meta_lines(&row.meta, false)
                        .into_iter()
                        .next()
                        .or(row.value_hint.clone())
                        .unwrap_or_else(|| "This field is read-only".to_string()),
                );
            }
        } else if row.shape == ConfigRowKind::ListEntry {
            let value = state.typed_in_scope(&row).and_then(|v| v.as_str());
            if !row.meta.capabilities.set {
                toast = Some("This entry is read-only".to_string());
            } else if let Some(text) = value {
                state.error = None;
                state.editing = true;
                state.editor = crate::frontend::tui::text_edit::TextEdit::new(false);
                state.editor.set_text(&config_edit::escape_entry(text));
            } else {
                toast = Some(format!(
                    "This scope has no entry {} \u{2014} Ctrl+N adds one",
                    row.meta.list_index.unwrap_or_default()
                ));
            }
        } else if row.read_only || row.shape == ConfigRowKind::ObjectHeader {
            toast = Some(
                config_edit::meta_lines(&row.meta, false)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "This field is read-only".to_string()),
            );
        } else {
            // Snap to a writable column so a repo-only field is never
            // written into the global config (and vice versa).
            let column = match (state.edit_column, row.global_writable, row.repo_writable) {
                (0, true, _) | (1, true, false) => Some(0),
                (1, _, true) | (0, false, true) => Some(1),
                _ => None,
            };
            match column {
                None => toast = Some("This field is read-only".to_string()),
                Some(column) => {
                    let field = &row.field;
                    if column != state.edit_column {
                        toast = Some(if column == 1 {
                            format!("'{field}' is repo-only — editing the Repo value")
                        } else {
                            format!("'{field}' is global-only — editing the Global value")
                        });
                    }
                    state.edit_column = column;
                    state.error = None;
                    // Display cells may join lists or mask secrets; only the
                    // typed projection is safe to use as an editing source.
                    let initial = config_edit::seed_text(field, state.typed_in_scope(&row));
                    state.editing = true;
                    state.editor = crate::frontend::tui::text_edit::TextEdit::new(false);
                    state.editor.set_text(&initial);
                }
            }
        }
    }

    if let Some(text) = toast {
        app.status_bar.text = text;
    }
}

pub(super) enum CursorDir {
    Left,
    Right,
    Home,
    End,
}

pub(super) fn handle_dialog_cursor(app: &mut App, dir: CursorDir) {
    match &mut app.active_dialog {
        Some(Dialog::NamingEditor(state)) if !state.awaiting => match state.editor.as_mut() {
            Some(editor) => match dir {
                CursorDir::Left => editor.move_left(),
                CursorDir::Right => editor.move_right(),
                CursorDir::Home => editor.move_home(),
                CursorDir::End => editor.move_end(),
            },
            // Browsing: Home/End jump to the first/last field.
            None => match dir {
                CursorDir::Home => state.move_selection(i32::MIN),
                CursorDir::End => state.move_selection(i32::MAX),
                CursorDir::Left | CursorDir::Right => {}
            },
        },
        Some(Dialog::TextInput { editor, .. }) | Some(Dialog::MultilineInput { editor, .. }) => {
            match dir {
                CursorDir::Left => editor.move_left(),
                CursorDir::Right => editor.move_right(),
                CursorDir::Home => editor.move_home(),
                CursorDir::End => editor.move_end(),
            }
        }
        Some(Dialog::ConfigShow(state)) => {
            if state.editing {
                match dir {
                    CursorDir::Left => state.editor.move_left(),
                    CursorDir::Right => state.editor.move_right(),
                    CursorDir::Home => state.editor.move_home(),
                    CursorDir::End => state.editor.move_end(),
                }
            } else {
                state.inspector.offset.set(0);
                match dir {
                    CursorDir::Left | CursorDir::Home => state.edit_column = 0,
                    CursorDir::Right | CursorDir::End => state.edit_column = 1,
                }
            }
        }
        _ => {}
    }
}

pub(super) fn handle_dialog_backspace(app: &mut App) {
    match &mut app.active_dialog {
        Some(Dialog::NamingEditor(state)) if !state.awaiting => {
            if let Some(editor) = state.editor.as_mut() {
                editor.backspace();
            }
        }
        Some(Dialog::SecretInput { buffer, .. }) => buffer.backspace(),
        Some(Dialog::TextInput { editor, .. }) | Some(Dialog::MultilineInput { editor, .. }) => {
            editor.backspace();
        }
        Some(Dialog::ConfigShow(state)) if state.editing => {
            state.editor.backspace();
        }
        _ => {}
    }
}

pub(super) fn handle_dialog_delete(app: &mut App) {
    match &mut app.active_dialog {
        Some(Dialog::NamingEditor(state)) if !state.awaiting => {
            if let Some(editor) = state.editor.as_mut() {
                editor.delete();
            }
        }
        Some(Dialog::TextInput { editor, .. }) | Some(Dialog::MultilineInput { editor, .. }) => {
            editor.delete();
        }
        Some(Dialog::ConfigShow(state)) if state.editing => {
            state.editor.delete();
        }
        _ => {}
    }
}

/// Handle arrow-key / page-key scrolling in list-based dialogs. `direction`
/// is a signed step count (e.g. -1 for one row up, +10 for a page down).
pub(super) fn handle_dialog_scroll(app: &mut App, direction: i32) {
    let step = direction.unsigned_abs() as usize;
    match &mut app.active_dialog {
        Some(Dialog::MultilineInput { editor, .. }) => editor.move_vertical(direction),
        // The selection moves (the renderer scrolls to keep it on screen);
        // it is frozen while a field is being edited.
        Some(Dialog::NamingEditor(state)) => {
            if state.editor.is_none() && !state.awaiting {
                if step > 1 {
                    // Inspect wrapped paths and diagnostics without changing fields.
                    state.inspecting = true;
                    let rows = state.page_rows.get();
                    let current = state.scroll.get();
                    state.scroll.set(if direction < 0 {
                        current.saturating_sub(rows)
                    } else {
                        current.saturating_add(rows)
                    });
                } else {
                    state.move_selection(direction);
                }
            }
        }
        Some(Dialog::Review(state)) | Some(Dialog::Keyed(state)) => {
            if direction < 0 {
                state.scroll = state.scroll.saturating_sub(step);
            } else {
                state.scroll = (state.scroll + step).min(state.max_scroll.get());
            }
        }
        Some(Dialog::ListPicker {
            items, selected, ..
        }) => {
            let len = items.len();
            if len == 0 {
                return;
            }
            if direction < 0 {
                *selected = selected.saturating_sub(step);
            } else {
                *selected = (*selected + step).min(len - 1);
            }
        }
        Some(Dialog::HostSettings(state)) => {
            if step > 1 {
                state.page(direction);
            } else {
                state.move_selection(direction);
            }
        }
        Some(Dialog::SquadTaskHistory(state)) => {
            // With a run's detail open the keys scroll its text; otherwise
            // they move the table's selection, which never leaves the table.
            if let Some(detail) = state.run_detail.as_mut() {
                if direction < 0 {
                    detail.scroll = detail.scroll.saturating_sub(step);
                } else {
                    detail.scroll = (detail.scroll + step).min(detail.max_scroll.get());
                }
            } else if direction < 0 {
                state.selected = state.selected.saturating_sub(step);
            } else {
                state.selected = (state.selected + step).min(state.runs.len().saturating_sub(1));
            }
        }
        Some(Dialog::ConfigShow(state)) => {
            // Row navigation is frozen mid-edit: the editor holds the value
            // of the row the edit started on.
            if state.editing || state.new_entry.is_some() {
                return;
            }
            state.inspector.offset.set(0);
            let len = state.rows.len();
            if len == 0 {
                return;
            }
            if direction < 0 {
                state.selected = state.selected.saturating_sub(step);
            } else {
                state.selected = (state.selected + step).min(len - 1);
            }
        }
        _ => {}
    }
}

/// Handle a character key press in a dialog.
pub(super) fn handle_dialog_char(app: &mut App, c: char) {
    let is_command = app.command_dialog_active;

    match app.active_dialog.as_ref() {
        // ── Always UI-originated ─────────────────────────────────────
        Some(Dialog::QuitConfirm) => {
            // Only Ctrl-C (handled via Action::CloseTabOrQuit) or Esc
            // (handled via Action::DismissDialog) are valid here. Ignore
            // all regular char keys.
        }
        Some(Dialog::CloseTabConfirm) => {
            // Only Ctrl-C, Ctrl-T, or Esc are valid. Ignore regular chars.
        }
        Some(Dialog::WorkflowCancelConfirm) => match c {
            'y' | 'Y' => {
                // Tell the engine to abort via the dialog response channel.
                app.send_dialog_response(DialogResponse::Workflow(WorkflowChoice::Abort));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
            'n' | 'N' => {
                // Just dismiss — the engine keeps running.
                app.active_dialog = None;
            }
            _ => {}
        },
        // `y` accepts the config change and/or daemon start described by the
        // dialog; `n`/`Esc` leaves both untouched and opens no tab.
        Some(Dialog::SquadStartConfirm { .. }) => match c {
            'y' | 'Y' => {
                app.active_dialog = None;
                app.build_and_install_squad_tab();
            }
            'n' | 'N' => {
                app.active_dialog = None;
                app.status_bar.text = "squad tab was not opened.".to_string();
            }
            _ => {}
        },
        // WI 0102: `y` confirms removal by dispatching `squad remove <name>`
        // through the ordinary Layer-2 path; `n`/`Esc` dismisses. This dialog
        // decides nothing itself — it only collects the confirmation.
        Some(Dialog::SquadRemoveConfirm { name }) => {
            let name = name.clone();
            match c {
                'y' | 'Y' => {
                    app.active_dialog = None;
                    // This dialog IS the confirmation; the action carries the
                    // catalogue's "assume yes" flag so Layer 2 does not ask
                    // again.
                    let parsed = app.catalogue.action_input(
                        crate::command::dispatch::FrontendAction::RemoveSquadTask,
                        Some(&name),
                    );
                    app.spawn_command(parsed);
                }
                'n' | 'N' => {
                    app.active_dialog = None;
                }
                _ => {}
            }
        }

        // Which key means what is the prompt's; the frontend only maps the
        // press (case-insensitively, as it always has) and applies the answer.
        Some(Dialog::SquadActionConfirm {
            action,
            name,
            prompt,
        }) => {
            let answer = prompt.answer_for_key(c.to_ascii_lowercase());
            let (action, name) = (*action, name.clone());
            if let Some(decision) = answer {
                app.active_dialog = None;
                apply_squad_confirm(app, action, &name, Some(decision));
            }
        }

        // ── Command-originated dialogs ───────────────────────────────
        Some(Dialog::YesNo { .. }) if is_command => match c {
            'y' => {
                app.send_dialog_response(DialogResponse::Yes);
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
            'n' => {
                app.send_dialog_response(DialogResponse::No);
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
            _ => {}
        },
        // A character answers the prompt's choice keyed to it; any other
        // character is ignored.
        Some(Dialog::MountScope(ref state)) => {
            if let Some(decision) = state.prompt.answer_for_key(c) {
                app.send_dialog_response(DialogResponse::MountScope(decision));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        // A gated choice (approve) is ignored until the whole review has
        // been on screen; the others (decline) are always accepted.
        Some(Dialog::HostSettings(state)) => {
            if let Some(response) = state.answer(c) {
                app.send_dialog_response(response);
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        Some(Dialog::Keyed(state)) => {
            if state.accepts(c) {
                app.send_dialog_response(DialogResponse::Char(c));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        Some(Dialog::Review(ref state)) => {
            if c == 's'
                && matches!(
                    &state.body,
                    crate::data::dialog::ReviewBody::Prerequisites(_)
                )
            {
                if let Some(Dialog::Review(state)) = app.active_dialog.as_mut() {
                    state.satisfied_expanded = !state.satisfied_expanded;
                    state.scroll = 0;
                }
            } else if state.accepts(c) {
                app.send_dialog_response(DialogResponse::Char(c));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        Some(Dialog::Custom { ref keys, .. }) => {
            if keys.iter().any(|(ch, _)| *ch == c) {
                app.send_dialog_response(DialogResponse::Char(c));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }

        // A character answers the choice Layer 2 keys to it, when the board
        // offers that choice; any other character is ignored.
        Some(Dialog::WorkflowControlBoard(ref state)) => {
            if let Some(choice) = workflow_choice_for_key(&state.choices, c) {
                app.send_dialog_response(DialogResponse::Workflow(choice));
                app.active_dialog = None;
                app.command_dialog_active = false;
            }
        }
        // The countdown is modal: the agent beneath it takes no input while
        // it is up. A character is swallowed and the dialog stays; only Esc,
        // Ctrl-W and the navigation carve-outs act on it.
        Some(Dialog::WorkflowYoloCountdown { .. }) => {}

        Some(Dialog::WorkflowStepConfirm(_)) => {
            // Only Ctrl+W is handled as a char here — it escalates to the full WCB.
            // Enter and Esc are handled by SubmitCommand and DismissDialog actions.
        }

        // ── Text input in dialogs ────────────────────────────────────
        Some(Dialog::SecretInput { .. }) => {
            if let Some(Dialog::SecretInput { buffer, .. }) = &mut app.active_dialog {
                buffer.insert_char(c);
            }
        }
        Some(Dialog::TextInput { .. }) | Some(Dialog::MultilineInput { .. }) => {
            if let Some(Dialog::TextInput { editor, .. })
            | Some(Dialog::MultilineInput { editor, .. }) = &mut app.active_dialog
            {
                editor.insert_char(c);
            }
        }

        Some(Dialog::NamingEditor(_)) => naming_editor_char(app, c),
        Some(Dialog::ConfigShow(state)) if state.editing => {
            if let Some(Dialog::ConfigShow(state)) = &mut app.active_dialog {
                state.editor.insert_char(c);
            }
        }
        Some(Dialog::ConfigShow(_)) => {
            // Browse mode: `e` edits the selected row (same as Enter), `d`
            // removes a list entry and `u` removes the selected scope's
            // override of a list or map member; other keys are ignored.
            match c {
                'e' => config_show_begin_edit(app),
                'd' => config_show_remove_entry(app),
                'u' => config_show_unset(app),
                _ => {}
            }
        }

        // WI 0106 Part 5: the detail modal's action tooltip — attach/pause/
        // resume/remove, scoped to the specific task the modal is showing
        // (`state.name`), never the list's current selection (which may have
        // moved since the modal was opened). Esc still dismisses.
        Some(Dialog::SquadTaskDetail(state)) => {
            let name = state.name.clone();
            match c {
                // The history replaces this modal rather than stacking over
                // it, and Esc there comes straight back here.
                'h' => {
                    key_handler::open_squad_history(app, &name, true);
                }
                'a' => {
                    app.active_dialog = None;
                    crate::frontend::tui::squad_attach::start_squad_attach(app, &name);
                }
                'p' => {
                    key_handler::squad_task_action(app, FrontendAction::PauseSquadTask, name);
                }
                'r' => {
                    app.active_dialog = None;
                    key_handler::squad_task_action(app, FrontendAction::ResumeSquadTask, name);
                }
                // Evaluate this task on the next tick regardless of its
                // schedule — the modal's counterpart to `t` on the grid, and
                // scoped to the modal's task like every other key here.
                't' => {
                    key_handler::squad_task_action(app, FrontendAction::TriggerSquadTask, name);
                }
                // Stop this task's in-progress run — the modal's counterpart
                // to `c` on the grid.
                'c' => {
                    key_handler::squad_task_action(app, FrontendAction::CancelSquadRun, name);
                }
                // WI 0110: edit the task the modal is showing, not the list's
                // current selection — the same scoping the other four keys use.
                'e' => {
                    key_handler::squad_edit_by_name(app, &name);
                    app.active_dialog = None;
                }
                'd' => {
                    app.active_dialog = Some(Dialog::SquadRemoveConfirm { name });
                }
                _ => {}
            }
        }

        // ── Non-interactive / fallback dialogs ─────────────────────
        // The history modal is read-only: the arrow/page keys move through it
        // via `handle_dialog_scroll`, Enter opens a run's detail and Esc
        // leaves it. Per-task actions stay in
        // the detail modal, so no char key is silently overloaded here.
        Some(Dialog::QueuePanel(_)) | Some(Dialog::LeaseCloseConfirm(_)) => {}
        Some(Dialog::SquadTaskHistory(_))
        | Some(Dialog::Loading { .. })
        | Some(Dialog::ListPicker { .. })
        | Some(Dialog::YesNo { .. })
        | Some(Dialog::Notice { .. })
        | Some(Dialog::FatalError { .. }) => {}

        None => {}
    }
}

/// Act on a squad confirmation's answer. `Dispatch` sends the action Layer 2
/// resolves to a command; `Dismiss` — and a prompt with no dismissal default —
/// does nothing.
fn apply_squad_confirm(
    app: &mut App,
    action: FrontendAction,
    name: &str,
    decision: Option<SquadConfirmDecision>,
) {
    if decision == Some(SquadConfirmDecision::Dispatch) {
        key_handler::squad_dispatch(app, action, name);
    }
}

// ─── Branch/worktree name editor (WI 0172) ──────────────────────────────────
//
// Browsing: ↑/↓ (j/k, PgUp/PgDn, Home/End) move the selection over every
// repository's two fields; Enter edits the selected field when it is
// editable; `d` or Esc returns to the review (`Done`). Editing: the keys edit
// the prefilled text, Enter commits it verbatim and Esc discards it locally.
// The frontend never judges a value: Layer 2 validates the commit and
// re-issues the editor.

/// Enter in the name editor: start editing, or commit the edited field.
fn naming_editor_submit(app: &mut App) {
    let Some(Dialog::NamingEditor(state)) = &mut app.active_dialog else {
        return;
    };
    if state.awaiting {
        return;
    }
    if state.editor.is_none() {
        state.begin_edit();
        return;
    }
    if let Some(action) = state.commit() {
        state.editor = None;
        state.awaiting = true;
        app.send_dialog_response(DialogResponse::NamingEditor(action));
        // The modal stays drawn until Layer 2's next round replaces it; it
        // no longer answers anything, so Esc only closes it locally.
        app.command_dialog_active = false;
    }
}

/// `Done` at the current cursor: back to the (refreshed) review.
pub(super) fn naming_editor_done(app: &mut App) {
    let Some(Dialog::NamingEditor(state)) = &app.active_dialog else {
        return;
    };
    let action = crate::data::naming_review::NamingEditorAction::Done {
        cursor: state.cursor(),
    };
    if app.command_dialog_active {
        app.send_dialog_response(DialogResponse::NamingEditor(action));
    }
    app.active_dialog = None;
    app.command_dialog_active = false;
}

/// Esc in the name editor: discard the field edit in progress, or (while
/// browsing) return to the review. `false` when the editor is waiting for
/// Layer 2 and the ordinary local dismissal applies.
pub(super) fn naming_editor_escape(app: &mut App) -> bool {
    let Some(Dialog::NamingEditor(state)) = &mut app.active_dialog else {
        return false;
    };
    if state.awaiting {
        return false;
    }
    if state.editor.take().is_none() {
        naming_editor_done(app);
    }
    true
}

fn naming_editor_char(app: &mut App, c: char) {
    let Some(Dialog::NamingEditor(state)) = &mut app.active_dialog else {
        return;
    };
    if state.awaiting {
        return;
    }
    if let Some(editor) = state.editor.as_mut() {
        editor.insert_char(c);
        return;
    }
    match c {
        'j' => state.move_selection(1),
        'k' => state.move_selection(-1),
        'd' => naming_editor_done(app),
        _ => {}
    }
}
