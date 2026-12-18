//! A prefilled, UTF-8 aware single-line buffer shared by CLI text prompts
//! and the checkout editor. Values leave this buffer verbatim.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

#[derive(Debug)]
pub(crate) struct LineEdit {
    pub text: String,
    cursor: usize,
}

impl LineEdit {
    pub fn new(value: &str) -> Self {
        Self {
            text: value.into(),
            cursor: value.len(),
        }
    }

    fn left(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn right(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }

    pub fn handle(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.text.len(),
                KeyCode::Char('u') => {
                    self.text.drain(..self.cursor);
                    self.cursor = 0;
                }
                KeyCode::Char('k') => {
                    self.text.truncate(self.cursor);
                }
                KeyCode::Char('w') => {
                    let end = self.cursor;
                    while self.cursor > 0 && self.text[..self.cursor].ends_with(char::is_whitespace)
                    {
                        self.cursor = self.left();
                    }
                    while self.cursor > 0
                        && !self.text[..self.cursor].ends_with(char::is_whitespace)
                    {
                        self.cursor = self.left();
                    }
                    self.text.drain(self.cursor..end);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Left => self.cursor = self.left(),
            KeyCode::Right => self.cursor = self.right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                let previous = self.left();
                self.text.drain(previous..self.cursor);
                self.cursor = previous;
            }
            KeyCode::Delete => {
                self.text.drain(self.cursor..self.right());
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) && !ch.is_control() => {
                self.text.insert(self.cursor, ch);
                self.cursor += ch.len_utf8();
            }
            _ => {}
        }
    }

    /// Horizontal viewport containing the insertion point. The original
    /// buffer is untouched, including spaces and non-ASCII characters.
    pub fn viewport(&self, width: usize) -> (String, usize) {
        let width = width.max(1);
        let mut start = 0;
        while UnicodeWidthStr::width(&self.text[start..self.cursor]) >= width {
            let Some(ch) = self.text[start..self.cursor].chars().next() else {
                break;
            };
            start += ch.len_utf8();
        }
        let column = UnicodeWidthStr::width(&self.text[start..self.cursor]);
        let mut shown = String::new();
        for ch in self.text[start..].chars() {
            let mut candidate = shown.clone();
            candidate.push(ch);
            if UnicodeWidthStr::width(candidate.as_str()) > width {
                break;
            }
            shown.push(ch);
        }
        (shown, column)
    }
}
