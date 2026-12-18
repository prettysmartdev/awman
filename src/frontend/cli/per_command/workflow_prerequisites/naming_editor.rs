//! One terminal editor for local and relayed CLI requests. Layer 2 keeps
//! the draft and validates commits; this module only selects and edits text.
use std::io::Write;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::{cursor, execute, queue, style, terminal};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::command::error::CommandError;
use crate::data::naming_review::{
    NamingEdit, NamingEditorAction, NamingEditorCursor, NamingEditorRequest, NamingFieldKind,
};
use crate::frontend::cli::command_frontend::CliFrontend;
use crate::frontend::cli::per_command::helpers::{self, line_edit::LineEdit};
use crate::frontend::render_helpers::terminal_safe_line as safe;

/// The alternate screen survives Commit/reissue and closes on Done, review,
/// interrupt, error, or frontend drop. No banner chain between field edits.
pub(crate) struct Screen {
    terminal: bool,
    pub(crate) snapshot: Vec<String>,
}

impl Screen {
    fn open() -> std::io::Result<Self> {
        #[cfg(test)]
        if helpers::script::active() {
            return Ok(Self {
                terminal: false,
                snapshot: vec![],
            });
        }
        let screen = Self {
            terminal: true,
            snapshot: vec![],
        };
        execute!(
            std::io::stderr(),
            terminal::EnterAlternateScreen,
            cursor::Hide
        )?;
        Ok(screen)
    }

    fn draw(&mut self, request: &NamingEditorRequest, state: &mut State) -> std::io::Result<()> {
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let frame = state.frame(
            request,
            usize::from(width.max(1)),
            usize::from(height.max(1)),
        );
        self.snapshot = frame.lines;
        if !self.terminal {
            return Ok(());
        }
        let mut out = std::io::stderr();
        queue!(
            out,
            cursor::Hide,
            cursor::MoveTo(0, 0),
            terminal::Clear(terminal::ClearType::All)
        )?;
        for (y, line) in self.snapshot.iter().enumerate() {
            queue!(out, cursor::MoveTo(0, y as u16))?;
            if line.starts_with("> ") {
                queue!(
                    out,
                    style::SetAttribute(style::Attribute::Reverse),
                    style::Print(line),
                    style::SetAttribute(style::Attribute::Reset)
                )?;
            } else {
                queue!(out, style::Print(line))?;
            }
        }
        if let Some((x, y)) = frame.cursor {
            queue!(out, cursor::MoveTo(x as u16, y as u16), cursor::Show)?;
        }
        out.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.terminal {
            let _ = execute!(
                std::io::stderr(),
                cursor::Show,
                terminal::LeaveAlternateScreen
            );
        }
    }
}

pub(crate) fn edit(
    frontend: &mut CliFrontend,
    request: &NamingEditorRequest,
) -> Result<NamingEditorAction, CommandError> {
    if frontend.non_interactive || frontend.is_json_mode() || !helpers::terminal_input_available() {
        return Err(CommandError::InteractiveInputUnavailable {
            prompt: request.title.clone(),
        });
    }
    let result = (|| {
        if frontend.naming_editor.is_none() {
            frontend.naming_editor = Some(Screen::open().map_err(input_error)?);
        }
        let screen = frontend.naming_editor.as_mut().expect("opened above");
        let mut state = State::new(request);
        screen.draw(request, &mut state).map_err(input_error)?;
        helpers::read_keys_with_resize(|key| {
            if let Some(key) = key {
                if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Some(Err(CommandError::Aborted));
                }
                if let Some(action) = state.handle(request, key) {
                    return Some(Ok(action));
                }
            } else {
                state.follow_selection = !state.cursor.inspecting;
            }
            screen
                .draw(request, &mut state)
                .err()
                .map(|error| Err(input_error(error)))
        })
        .map_err(input_error)?
        .ok_or(CommandError::Aborted)?
    })();
    if !matches!(&result, Ok(NamingEditorAction::Commit { .. })) {
        frontend.naming_editor = None;
    }
    result
}

fn input_error(error: std::io::Error) -> CommandError {
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        return CommandError::Aborted;
    }
    CommandError::Other(format!("could not read naming editor: {error}"))
}

struct State {
    cursor: NamingEditorCursor,
    editing: Option<LineEdit>,
    page: usize,
    follow_selection: bool,
}

impl State {
    fn new(request: &NamingEditorRequest) -> Self {
        Self {
            cursor: request.cursor.clone(),
            editing: None,
            page: 1,
            follow_selection: !request.cursor.inspecting,
        }
    }

    fn handle(
        &mut self,
        request: &NamingEditorRequest,
        key: KeyEvent,
    ) -> Option<NamingEditorAction> {
        if let Some(editing) = &mut self.editing {
            match key.code {
                KeyCode::Esc => self.editing = None,
                KeyCode::Enter => {
                    let row = request.review.rows.get(self.cursor.row)?;
                    return Some(NamingEditorAction::Commit {
                        edit: NamingEdit {
                            row: row.id.clone(),
                            field: self.cursor.field,
                            value: editing.text.clone(),
                        },
                        cursor: self.cursor.clone(),
                    });
                }
                _ => editing.handle(key),
            }
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        let index =
            self.cursor.row * 2 + usize::from(self.cursor.field == NamingFieldKind::Worktree);
        let last = request
            .review
            .rows
            .len()
            .saturating_mul(2)
            .saturating_sub(1);
        let selected = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Some(index.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Some((index + 1).min(last)),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            KeyCode::PageUp => {
                self.cursor.scroll = self.cursor.scroll.saturating_sub(self.page);
                self.cursor.inspecting = true;
                None
            }
            KeyCode::PageDown => {
                self.cursor.scroll = self.cursor.scroll.saturating_add(self.page);
                self.cursor.inspecting = true;
                None
            }
            KeyCode::Esc | KeyCode::Char('d') => {
                return Some(NamingEditorAction::Done {
                    cursor: self.cursor.clone(),
                })
            }
            KeyCode::Enter => {
                if let Some(field) = request
                    .field_at(&self.cursor)
                    .filter(|field| field.editable)
                {
                    let value = if field.error.is_some() {
                        field.suggestion.as_deref().unwrap_or(&field.value)
                    } else {
                        &field.value
                    };
                    self.editing = Some(LineEdit::new(value));
                    self.cursor.inspecting = false;
                    self.follow_selection = true;
                }
                None
            }
            _ => None,
        };
        if let Some(index) = selected {
            self.cursor.inspecting = false;
            self.cursor.row = index / 2;
            self.cursor.field = if index % 2 == 0 {
                NamingFieldKind::Branch
            } else {
                NamingFieldKind::Worktree
            };
            self.follow_selection = true;
        }
        None
    }

    fn frame(&mut self, request: &NamingEditorRequest, width: usize, height: usize) -> Frame {
        let mut content = vec![];
        let mut anchor = 0;
        let mut end = 0;
        let mut heading = 0;
        for (index, row) in request.review.rows.iter().enumerate() {
            if self.cursor.row == index {
                heading = content.len();
            }
            append(
                &mut content,
                &format!(
                    "{}{}",
                    row.repository,
                    if row.is_primary && request.review.rows.len() > 1 {
                        " (primary)"
                    } else {
                        ""
                    }
                ),
                width,
            );
            for (kind, label, field) in [
                (NamingFieldKind::Branch, "branch", &row.branch),
                (NamingFieldKind::Worktree, "worktree leaf", &row.worktree),
            ] {
                let selected = self.cursor.row == index && self.cursor.field == kind;
                if selected {
                    anchor = content.len();
                }
                append(
                    &mut content,
                    &format!(
                        "{} {label}: {}{}",
                        if selected { ">" } else { " " },
                        if field.value.is_empty() {
                            "(empty)"
                        } else {
                            &field.value
                        },
                        if !field.editable {
                            " [read-only]"
                        } else if field.origin
                            == crate::data::naming_review::NamingFieldOrigin::Edited
                        {
                            " (edited)"
                        } else {
                            ""
                        }
                    ),
                    width,
                );
                for (label, value) in [
                    ("note", &field.note),
                    ("warning", &field.warning),
                    ("error", &field.error),
                    ("available", &field.suggestion),
                ] {
                    if let Some(value) = value {
                        append(&mut content, &format!("  {label}: {value}"), width);
                    }
                }
                if selected {
                    end = content.len();
                }
            }
            append(
                &mut content,
                &format!("  parent (read-only): {}", row.parent),
                width,
            );
            append(
                &mut content,
                &format!("  destination (read-only): {}", row.destination),
                width,
            );
            content.push(String::new());
        }
        // Keep a usable viewport even on small terminals. Every long value,
        // note and diagnostic is wrapped, inspectable with PgUp/PgDn.
        let mut title = vec![];
        append(&mut title, &request.title, width);
        title.truncate(2.min(height.saturating_sub(3)));
        let done = format!("d {}", request.done_label);
        let keys = if self.editing.is_some() {
            vec!["Enter save", "Esc discard", "Ctrl-C cancel"]
        } else {
            let edit = if request.field_at(&self.cursor).is_some_and(|f| f.editable) {
                "Enter edit"
            } else {
                "Read-only"
            };
            vec!["↑/↓ select", edit, &done, "Esc back", "Ctrl-C cancel"]
        };
        let mut hints = vec![];
        let mut line = String::new();
        for key in keys {
            if !line.is_empty() && line.width() + 3 + key.width() > width {
                hints.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push_str(" · ");
            }
            line.push_str(&clip(&safe(key), width));
        }
        hints.push(line);
        hints.truncate((height / 3).max(1));
        let edit_height = usize::from(self.editing.is_some());
        let room = height
            .saturating_sub(title.len() + hints.len() + edit_height + 1)
            .max(1);
        self.page = room.saturating_sub(1).max(1);
        let max_scroll = content.len().saturating_sub(room);
        self.cursor.scroll = self.cursor.scroll.min(max_scroll);
        if self.follow_selection {
            let start = if end - heading <= room {
                heading
            } else {
                anchor
            };
            self.cursor.scroll = self
                .cursor
                .scroll
                .max(end.saturating_sub(room))
                .min(start)
                .min(max_scroll);
            self.follow_selection = false;
        }
        let mut lines = title;
        lines.extend(content.iter().skip(self.cursor.scroll).take(room).cloned());
        let status = format!(
            "PgUp/PgDn · lines {}-{} / {}",
            self.cursor.scroll + 1,
            (self.cursor.scroll + room).min(content.len()),
            content.len()
        );
        if let Some(row) = request
            .review
            .rows
            .get(self.cursor.row)
            .filter(|_| self.editing.is_some())
        {
            lines.push(clip(
                &safe(&format!(
                    "Edit {:?} · {}",
                    self.cursor.field, row.repository
                )),
                width,
            ));
        } else {
            lines.push(clip(&status, width));
        }
        let cursor = self.editing.as_ref().map(|editing| {
            let (shown, x) = editing.viewport(width.saturating_sub(1));
            let y = lines.len();
            lines.push(safe(&shown));
            (x, y)
        });
        lines.extend(hints);
        lines.truncate(height);
        Frame {
            lines,
            cursor: cursor.filter(|(_, y)| *y < height),
        }
    }
}

struct Frame {
    lines: Vec<String>,
    cursor: Option<(usize, usize)>,
}

fn clip(text: &str, width: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|ch| {
            used += ch.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

fn append(lines: &mut Vec<String>, text: &str, width: usize) {
    let mut line = String::new();
    for ch in safe(text).chars() {
        if UnicodeWidthStr::width(line.as_str()) + ch.width().unwrap_or(0) > width
            && !line.is_empty()
        {
            lines.push(std::mem::take(&mut line));
        }
        line.push(ch);
    }
    lines.push(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> NamingEditorRequest {
        let dialogs: Vec<crate::data::dialog::DialogRequest> =
            serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/dialog-requests.json"
            )))
            .unwrap();
        dialogs
            .into_iter()
            .find_map(|dialog| match dialog {
                crate::data::dialog::DialogRequest::NamingEditor(request) => Some(request),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn narrow_editor_scrolls_every_repository_and_exposes_complete_long_fields() {
        let mut request = request();
        let mut row = request.review.rows[1].clone();
        row.repository = "last-repository".into();
        row.worktree.value = "long-unbroken-界-value-that-needs-several-lines".into();
        request.review.rows.extend(std::iter::repeat_n(row, 12));
        let mut state = State {
            cursor: request.cursor.clone(),
            editing: None,
            page: 1,
            follow_selection: false,
        };
        let frame = state.frame(&request, 20, 12);
        assert_eq!(
            state.cursor.scroll, request.cursor.scroll,
            "restores the opaque scroll position"
        );
        assert!(frame.lines.len() <= 12);
        let event = |code| KeyEvent::new(code, KeyModifiers::NONE);
        state.handle(&request, event(KeyCode::End));
        let frame = state.frame(&request, 20, 12);
        assert_eq!(state.cursor.row, request.review.rows.len() - 1);
        assert_eq!(state.cursor.field, NamingFieldKind::Worktree);
        assert!(state.cursor.scroll > 3);
        assert!(frame
            .lines
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= 20));
        // Inspect all wrapped content without moving off the selected field.
        let old_scroll = state.cursor.scroll;
        state.handle(&request, event(KeyCode::PageDown));
        state.frame(&request, 20, 12);
        assert!(state.cursor.scroll > old_scroll);
        let mut content = vec![];
        append(
            &mut content,
            &request.review.rows.last().unwrap().worktree.value,
            20,
        );
        assert_eq!(
            content.concat(),
            request.review.rows.last().unwrap().worktree.value
        );
        state.handle(&request, event(KeyCode::Enter));
        let frame = state.frame(&request, 20, 12);
        assert!(
            frame.cursor.is_some(),
            "editing has a visible movable cursor"
        );
        assert!(frame
            .lines
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= 20));
        assert!(
            matches!(state.handle(&request, event(KeyCode::Enter)), Some(NamingEditorAction::Commit { edit, .. }) if edit.value == request.review.rows.last().unwrap().worktree.value)
        );
    }

    #[test]
    fn terminal_control_sequences_are_display_data_and_never_executed() {
        let mut lines = vec![];
        append(&mut lines, "branch\x1b[2J\rhidden", 80);
        assert!(!lines.concat().contains('\x1b'));
        assert!(!lines.concat().contains('\r'));
    }

    #[test]
    fn reopening_restores_a_paged_inspection_viewport() {
        let mut request = request();
        request.cursor = NamingEditorCursor::default();
        let mut state = State::new(&request);
        state.frame(&request, 30, 12);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        state.handle(&request, key(KeyCode::PageDown));
        state.frame(&request, 30, 12);
        let Some(NamingEditorAction::Done { cursor }) = state.handle(&request, key(KeyCode::Esc))
        else {
            panic!("Esc returns the viewport to the review");
        };
        assert!(cursor.inspecting && cursor.scroll > 0);
        request.cursor = cursor.clone();
        let mut reopened = State::new(&request);
        reopened.frame(&request, 30, 12);
        assert_eq!(reopened.cursor, cursor);
        reopened.handle(&request, key(KeyCode::Home));
        reopened.frame(&request, 30, 12);
        assert!(!reopened.cursor.inspecting);
        assert!(
            reopened.cursor.scroll < cursor.scroll,
            "navigation reveals the selected field"
        );
    }
}
