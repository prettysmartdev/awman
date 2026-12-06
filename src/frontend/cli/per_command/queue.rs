//! CLI queue listing and manual picker.
use std::io::Write;

use crossterm::event::KeyCode;
use crossterm::{cursor, execute, terminal};

use crate::command::daemon_api::worker_pull::QueueRow;
use crate::command::error::CommandError;

fn age(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86400)
    }
}

/// What a key press did to the picker.
#[derive(Debug, PartialEq, Eq)]
enum PickerOutcome {
    Continue,
    /// Index into the *visible* (filtered) rows.
    Picked(usize),
    Cancelled,
}

/// Picker state: filter text, whether `/` opened the filter prompt, and the
/// selected row of the visible list.
#[derive(Debug, Default)]
struct PickerState {
    filter: String,
    filtering: bool,
    selected: usize,
}

impl PickerState {
    fn handle(&mut self, code: KeyCode, rows: &[QueueRow]) -> PickerOutcome {
        let visible = filtered(rows, &self.filter).len();
        match code {
            KeyCode::Esc if self.filtering => {
                self.filtering = false;
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Esc => return PickerOutcome::Cancelled,
            KeyCode::Enter if self.filtering => self.filtering = false,
            KeyCode::Enter if visible > 0 => {
                return PickerOutcome::Picked(self.selected.min(visible - 1));
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down if visible > 0 => self.selected = (self.selected + 1).min(visible - 1),
            KeyCode::Char('/') if !self.filtering => self.filtering = true,
            KeyCode::Char(ch) if self.filtering => {
                self.filter.push(ch);
                self.selected = 0;
            }
            KeyCode::Backspace if self.filtering => {
                self.filter.pop();
                self.selected = 0;
            }
            _ => {}
        }
        PickerOutcome::Continue
    }
}

/// Arrow-key picker. `/` opens the filter prompt; Enter closes the prompt or
/// picks; Esc closes the prompt, then cancels (`None`). Keys come from the
/// CLI's one key source, so Ctrl-C cancels the invocation and is `Aborted`.
pub(crate) fn picker(rows: &[QueueRow]) -> Result<Option<QueueRow>, CommandError> {
    if rows.is_empty() {
        return Err(CommandError::Other(
            "there are no eligible work items to pick".into(),
        ));
    }
    let mut state = PickerState::default();
    draw(rows, &state);
    let read = super::helpers::read_keys(|key| match state.handle(key.code, rows) {
        PickerOutcome::Continue => {
            draw(rows, &state);
            None
        }
        PickerOutcome::Cancelled => Some(None),
        PickerOutcome::Picked(index) => Some(Some(filtered(rows, &state.filter)[index].clone())),
    })
    .map_err(|e| CommandError::Other(format!("could not enter picker mode: {e}")))?;
    read.ok_or(CommandError::Aborted)
}

/// Redraw the picker. Raw mode does not translate a bare line feed into CR
/// LF, so lines end in both.
fn draw(rows: &[QueueRow], state: &PickerState) {
    let mut out = std::io::stdout();
    let _ = execute!(
        out,
        terminal::Clear(terminal::ClearType::All),
        cursor::MoveTo(0, 0)
    );
    let _ = write!(
        out,
        "{}",
        picker_snapshot(rows, state).replace('\n', "\r\n")
    );
    let _ = out.flush();
}

fn filtered<'a>(rows: &'a [QueueRow], filter: &str) -> Vec<&'a QueueRow> {
    rows.iter()
        .filter(|row| {
            filter.is_empty()
                || format!("{} {} {}", row.id, row.title, row.server)
                    .to_lowercase()
                    .contains(&filter.to_lowercase())
        })
        .collect()
}

fn picker_snapshot(rows: &[QueueRow], state: &PickerState) -> String {
    let visible = filtered(rows, &state.filter);
    let mut lines = vec![
        "Pick a work item  \u{2191}/\u{2193} move \u{b7} / filter \u{b7} Enter pick \u{b7} Esc cancel"
            .to_string(),
        format!(
            "Filter: {}{}",
            state.filter,
            if state.filtering { "_" } else { "" }
        ),
    ];
    if visible.is_empty() {
        lines.push("  No matching work items.".to_string());
    }
    for (i, row) in visible.iter().enumerate() {
        lines.push(format!(
            "{} {}  {}  [{}]  priority {}  {}{}",
            if i == state.selected { ">" } else { " " },
            row.id,
            row.title,
            row.server,
            row.priority,
            age(row.age_ms),
            if row.for_you { "  \u{b7} for you" } else { "" }
        ));
    }
    lines.join("\n")
}
