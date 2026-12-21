//! The fatal startup modal: shown by a bare TUI launch when startup failed
//! before any session or runtime exists (config names a removed runtime).
//!
//! It reuses the `FatalError` dialog's presentation and keys — Enter, Esc,
//! `q` and Ctrl-C acknowledge and exit with the failure's code — but owns no
//! `App`, engine, daemon or backend: there is nothing to fall back to, and
//! nothing is constructed merely to display the message.

use std::io;
use std::process::ExitCode;
use std::sync::atomic::Ordering;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};

use crate::command::startup::RuntimeStartupFailure;

/// The modal's content: a title and the failure's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatalStartupModal {
    title: String,
    body: String,
}

impl FatalStartupModal {
    pub fn new(failure: &RuntimeStartupFailure) -> Self {
        // Startup's message already includes the formatted source chain.
        // Appending the source repeats the repair instructions and can push
        // the acknowledgement off the screen.
        let body = failure.error.to_string();
        Self {
            title: failure.title().to_string(),
            body,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    /// Draw the modal centred on an otherwise empty frame. The body is
    /// wrapped to the frame first so the modal is sized to the whole message
    /// and its `[Enter] quit` line is never cut off.
    pub fn render(&self, frame: &mut Frame) {
        let width = usize::from(frame.area().width.saturating_sub(12)).clamp(20, 76);
        let body = wrap(&self.body, width);
        super::render::render_fatal_startup(&self.title, &body, frame);
    }

    /// Whether `key` acknowledges the modal (and so exits awman).
    pub fn acknowledges(key: &KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => true,
            KeyCode::Char('c') => key.modifiers.contains(KeyModifiers::CONTROL),
            _ => false,
        }
    }
}

/// Present `failure` as a fatal modal until it is acknowledged, then exit
/// with its code. If the terminal cannot be taken, the message is printed to
/// stderr instead, with the same code.
pub fn run_fatal_startup(failure: RuntimeStartupFailure) -> ExitCode {
    let code = ExitCode::from(failure.error.exit_code());
    let modal = FatalStartupModal::new(&failure);
    if let Err(error) = present(&modal) {
        eprintln!("awman: {}", modal.body());
        tracing::debug!("fatal startup modal unavailable: {error}");
    }
    code
}

fn present(modal: &FatalStartupModal) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(error);
    }
    super::TUI_ACTIVE.store(true, Ordering::Relaxed);
    let result = (|| {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        loop {
            terminal.draw(|frame| modal.render(frame))?;
            if let Event::Key(key) = event::read()? {
                if FatalStartupModal::acknowledges(&key) {
                    return Ok(());
                }
            }
        }
    })();
    super::TUI_ACTIVE.store(false, Ordering::Relaxed);
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
    let _ = disable_raw_mode();
    result
}

/// Greedy word wrap at `width` columns, keeping existing line breaks.
fn wrap(text: &str, width: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let needed = unicode_width::UnicodeWidthStr::width(line.as_str())
                + usize::from(!line.is_empty())
                + unicode_width::UnicodeWidthStr::width(word);
            if !line.is_empty() && needed > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::error::CommandError;
    use crate::data::config::fields::KeyError;
    use crate::data::error::DataError;
    use ratatui::backend::TestBackend;

    fn removed() -> RuntimeStartupFailure {
        let error = anyhow::Error::new(DataError::RetiredRuntime {
            file: Some("/home/u/.awman/config.json".into()),
            error: Box::new(KeyError::RetiredRuntime {
                path: "runtime.kind".into(),
                value: "sbx".into(),
                env_var: None,
            }),
        })
        .context("failed to open session");
        match crate::command::startup::StartupFailure::classify(error) {
            crate::command::startup::StartupFailure::RuntimeRemoved(failure) => failure,
            _ => panic!("production startup must classify the removal"),
        }
    }

    fn screen(modal: &FatalStartupModal, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| modal.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The removal modal shows its own title, the whole removal message and
    /// how to leave, at a common and a narrow terminal size.
    #[test]
    fn removed_runtime_modal_shows_the_whole_message_and_how_to_quit() {
        let failure = removed();
        assert_eq!(
            failure.error.exit_code(),
            2,
            "a config refusal is usage-class"
        );
        let modal = FatalStartupModal::new(&failure);
        assert_eq!(modal.title(), "Runtime Removed");
        assert_eq!(modal.body().matches("was removed in").count(), 1);
        assert!(
            modal.body().contains("/home/u/.awman/config.json"),
            "{}",
            modal.body()
        );
        for (width, height) in [(120, 30), (80, 24)] {
            let text = screen(&modal, width, height);
            // Join wrapped lines: drop the modal's side borders first.
            let flat = text
                .replace('│', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            for needle in [
                "Runtime Removed",
                "runtime.kind",
                "was removed in",
                "awman config set runtime.kind builtin --global",
                "docs/11-runtimes.md",
                "[Enter] quit",
            ] {
                assert!(
                    flat.contains(needle),
                    "{width}x{height} lacks {needle:?}:\n{text}"
                );
            }
        }
        let oversized = FatalStartupModal {
            title: modal.title.clone(),
            body: modal.body.repeat(8),
        };
        assert!(screen(&oversized, 80, 24).contains("[Enter] quit"));
    }

    /// Another startup failure keeps the generic runtime-configuration title.
    #[test]
    fn other_failures_keep_the_runtime_configuration_title() {
        let failure = RuntimeStartupFailure {
            error: CommandError::Other("unsupported".into()),
        };
        assert_eq!(failure.title(), "Invalid Runtime Configuration");
    }

    /// Enter, Esc, q and Ctrl-C acknowledge; nothing else does, and a key
    /// release never does.
    #[test]
    fn only_quit_keys_acknowledge() {
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        for key in [
            press(KeyCode::Enter, KeyModifiers::NONE),
            press(KeyCode::Esc, KeyModifiers::NONE),
            press(KeyCode::Char('q'), KeyModifiers::NONE),
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert!(FatalStartupModal::acknowledges(&key), "{key:?}");
        }
        for key in [
            press(KeyCode::Char('c'), KeyModifiers::NONE),
            press(KeyCode::Char('y'), KeyModifiers::NONE),
            press(KeyCode::Tab, KeyModifiers::NONE),
        ] {
            assert!(!FatalStartupModal::acknowledges(&key), "{key:?}");
        }
        let mut release = press(KeyCode::Enter, KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(!FatalStartupModal::acknowledges(&release));
    }

    #[test]
    fn wrap_keeps_words_whole_and_within_width() {
        let wrapped = wrap("aaa bbb ccc\nddd", 7);
        assert_eq!(wrapped, "aaa bbb\nccc\nddd");
    }
}
