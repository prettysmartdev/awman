//! Cursor state and the keys every sectioned editor handles the same way.
use crate::frontend::tui::text_edit::TextEdit;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;

/// Selection and viewport of one list. The list's length is passed in rather
/// than stored, because the rows are derived from the draft.
#[derive(Debug, Default)]
pub struct ListCursor {
    pub cursor: usize,
    /// Render-owned viewport; focus changes do not reset the list to its top.
    pub offset: Cell<usize>,
}

impl ListCursor {
    pub fn up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }
    pub fn down(&mut self, len: usize) {
        self.page_down(1, len);
    }
    pub fn home(&mut self) {
        self.cursor = 0;
    }
    pub fn end(&mut self, len: usize) {
        self.cursor = len.saturating_sub(1);
    }
    pub fn page_up(&mut self, rows: usize) {
        self.cursor = self.cursor.saturating_sub(rows);
    }
    pub fn page_down(&mut self, rows: usize, len: usize) {
        self.cursor = (self.cursor + rows).min(len.saturating_sub(1));
    }
    /// Pull the cursor back into a list that shrank.
    pub fn clamp(&mut self, len: usize) {
        self.cursor = self.selected(len);
    }
    /// The selected row of a list of `len` rows.
    pub fn selected(&self, len: usize) -> usize {
        self.cursor.min(len.saturating_sub(1))
    }
}

/// The user's answer to the discard confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardChoice {
    Discard,
    Keep,
}

/// The keys of the discard confirmation; `None` leaves it open.
pub fn discard_key(key: KeyEvent) -> Option<DiscardChoice> {
    match key.code {
        KeyCode::Char('d') | KeyCode::Char('D') => Some(DiscardChoice::Discard),
        KeyCode::Esc | KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Enter => {
            Some(DiscardChoice::Keep)
        }
        _ => None,
    }
}

/// Esc on the overview: returns `true` when the editor may close now, else
/// raises the discard confirmation.
pub fn close_or_confirm(dirty: bool, confirm: &mut bool) -> bool {
    if dirty {
        *confirm = true;
    }
    !dirty
}

/// Apply an editing key to a single-line input. Returns `true` when consumed;
/// Enter and Esc are the caller's.
pub fn single_line_key(edit: &mut TextEdit, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
            edit.insert_char(c)
        }
        KeyCode::Backspace => edit.backspace(),
        KeyCode::Delete => edit.delete(),
        KeyCode::Left => edit.move_left(),
        KeyCode::Right => edit.move_right(),
        KeyCode::Home => edit.move_home(),
        KeyCode::End => edit.move_end(),
        _ => return false,
    }
    true
}

/// PageUp/PageDown on a scrolled text screen.
pub fn scroll_page(scroll: &mut u16, down: bool) {
    *scroll = if down {
        scroll.saturating_add(5)
    } else {
        scroll.saturating_sub(5)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn cursor_stays_inside_the_list() {
        let mut list = ListCursor::default();
        list.up();
        assert_eq!(list.cursor, 0);
        list.page_down(5, 3);
        assert_eq!(list.cursor, 2);
        list.down(3);
        assert_eq!(list.cursor, 2);
        list.page_up(5);
        assert_eq!(list.cursor, 0);
        list.end(3);
        list.clamp(2);
        assert_eq!(list.cursor, 1);
        list.home();
        assert_eq!(list.cursor, 0);
        list.end(0);
        assert_eq!((list.cursor, list.selected(0)), (0, 0));
    }

    #[test]
    fn discard_needs_an_explicit_key() {
        let mut confirm = false;
        assert!(close_or_confirm(false, &mut confirm));
        assert!(!confirm);
        assert!(!close_or_confirm(true, &mut confirm));
        assert!(confirm);
        assert_eq!(
            discard_key(key(KeyCode::Char('d'))),
            Some(DiscardChoice::Discard)
        );
        assert_eq!(discard_key(key(KeyCode::Enter)), Some(DiscardChoice::Keep));
        assert_eq!(discard_key(key(KeyCode::Char('x'))), None);
    }

    #[test]
    fn single_line_input_leaves_commit_and_control_keys_to_the_caller() {
        let mut edit = TextEdit::new(false);
        assert!(single_line_key(&mut edit, key(KeyCode::Char('a'))));
        assert!(!single_line_key(&mut edit, key(KeyCode::Enter)));
        assert!(!single_line_key(
            &mut edit,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL)
        ));
        assert_eq!(edit.text, "a");
    }
}
