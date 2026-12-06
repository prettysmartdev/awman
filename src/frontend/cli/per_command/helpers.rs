//! Shared helpers for CLI per-command frontend impls.
//!
//! Each reads from stdin and nothing more. None of them tests whether stdin
//! is a terminal and none of them invents an answer when it is not: that is
//! the pattern F-50 step 1 removes. Whether this run can ask a human at all
//! is `CliFrontend::non_interactive` — one resolved flag, computed once from
//! Layer 2's `ResolvedFlags::is_headless` — and *what to answer* when
//! it cannot is the CLI profile in `src/command/headless.rs`. An `ask_*` body
//! consults those two before reaching for anything here.
//!
//! Every helper returns `None` when stdin ends without an answer (EOF or a
//! read error), so a caller that has no headless answer to fall back on can
//! raise `CommandError::InteractiveInputUnavailable` rather than proceed on a
//! value nobody supplied.

use crate::data::step_status::StepStatus;

/// The token a terminal prompt answers to: the invocation's own for a local
/// run, one dialog's while a relayed dialog is drawn. The terminal is one per
/// process, so the slot is too; guards nest and restore what they replaced.
static INPUT_INTERRUPT: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>> =
    std::sync::Mutex::new(None);

fn swap_input_interrupt(
    token: Option<tokio_util::sync::CancellationToken>,
) -> Option<tokio_util::sync::CancellationToken> {
    let mut slot = INPUT_INTERRUPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::replace(&mut *slot, token)
}

fn input_interrupt() -> Option<tokio_util::sync::CancellationToken> {
    INPUT_INTERRUPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Make terminal prompts interruptible by `token` while the guard lives: a
/// prompt reads keys in raw mode, Ctrl-C cancels `token` and the prompt
/// returns `Interrupted`, and a `token` cancelled elsewhere ends the prompt.
/// The CLI holds one for the whole invocation; a relayed dialog nests its own.
pub(crate) struct InputInterruptGuard(Option<tokio_util::sync::CancellationToken>);

impl InputInterruptGuard {
    pub(crate) fn new(token: &tokio_util::sync::CancellationToken) -> Self {
        Self(swap_input_interrupt(Some(token.clone())))
    }
}

impl Drop for InputInterruptGuard {
    fn drop(&mut self) {
        swap_input_interrupt(self.0.take());
    }
}

/// Scope the input renderers to one relayed dialog. Polling terminal input
/// lets Dispatch interrupt a prompt while it continues reading frames.
pub(crate) type RelayInputGuard = InputInterruptGuard;

fn relay_interrupted() -> bool {
    input_interrupt().is_some_and(|token| token.is_cancelled())
}

fn interrupt_relay() {
    if let Some(token) = input_interrupt() {
        token.cancel();
    }
}

/// Whether prompts read through the interruptible raw-mode editor: a token is
/// in scope and stdin is a terminal. Piped stdin is read line by line.
fn interruptible_input() -> Option<tokio_util::sync::CancellationToken> {
    use std::io::IsTerminal;
    input_interrupt().filter(|_| std::io::stdin().is_terminal())
}

pub(crate) fn read_input_line(buf: &mut String) -> std::io::Result<usize> {
    use crossterm::event;
    let Some(token) = interruptible_input() else {
        return std::io::stdin().read_line(buf);
    };
    let _raw = RawModeGuard::enable()?;
    edit_line(
        &mut |timeout| {
            if !event::poll(timeout)? {
                return Ok(None);
            }
            Ok(Some(event::read()?))
        },
        &token,
        buf,
        &mut |text| {
            eprint!("{text}");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        },
    )
}

/// The raw-mode line editor behind [`read_input_line`]. `next_event` polls
/// for one terminal event within the timeout; `echo` draws typed text.
/// Ctrl-C cancels `token` and Esc gives up, both as `Interrupted`; a `token`
/// cancelled elsewhere ends the read the same way. Ctrl-D is end of input.
fn edit_line(
    next_event: &mut dyn FnMut(
        std::time::Duration,
    ) -> std::io::Result<Option<crossterm::event::Event>>,
    token: &tokio_util::sync::CancellationToken,
    buf: &mut String,
    echo: &mut dyn FnMut(&str),
) -> std::io::Result<usize> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    loop {
        if token.is_cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let Some(Event::Key(key)) = next_event(std::time::Duration::from_millis(25))? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter => {
                echo("\r\n");
                buf.push('\n');
                return Ok(buf.len());
            }
            KeyCode::Esc => return Err(std::io::ErrorKind::Interrupted.into()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                token.cancel();
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(0),
            KeyCode::Backspace if !buf.is_empty() => {
                buf.pop();
                echo("\x08 \x08");
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                buf.push(ch);
                echo(ch.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
    }
}

/// Read one line from stdin, or `None` at EOF / on a read error.
fn read_raw_line() -> Option<String> {
    let mut buf = String::new();
    match read_input_line(&mut buf) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(buf),
    }
}

/// Prompt with `[Y/n]` or `[y/N]` and read the answer.
///
/// `default_yes` is the answer an empty line accepts — the one shown in
/// upper case in the suffix. It is not a headless default: stdin ending
/// without an answer is `None`.
pub fn yes_no(prompt: &str, default_yes: bool) -> Option<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    eprintln!("awman: {prompt} {suffix}");
    let buf = read_raw_line()?;
    Some(match buf.trim() {
        "y" | "Y" => true,
        "n" | "N" => false,
        _ => default_yes,
    })
}

/// Ask a yes/no question that has no default at all, re-asking until the
/// answer is `y` or `n`. `None` at EOF / on a read error.
///
/// The form for a question nobody may answer on the user's behalf: the squad
/// interview's confirmations have no `HeadlessDefaults` row, and the TUI's
/// `DialogRequest::YesNo` has no Enter-default either, so neither frontend
/// invents one (F-19).
pub fn yes_no_required(prompt: &str) -> Option<bool> {
    loop {
        eprintln!("awman: {prompt} [y/n]");
        match read_raw_line()?.trim() {
            "y" | "Y" => return Some(true),
            "n" | "N" => return Some(false),
            _ => eprintln!("awman: please answer y or n."),
        }
    }
}

/// Read a single line from stdin and return the trimmed content, or `None`
/// at EOF / on a read error.
pub fn read_line(prompt: &str) -> Option<String> {
    eprintln!("awman: {prompt}");
    Some(read_raw_line()?.trim().to_string())
}

/// Read lines from stdin until a blank line or EOF (Ctrl+D), joined with
/// newlines. `None` only when stdin could not be read at all.
pub fn read_multiline(prompt: &str) -> Option<String> {
    use std::io::BufRead as _;
    eprintln!("awman: {prompt}");
    eprintln!("awman: (enter a blank line or press Ctrl+D when done)");
    let mut lines: Vec<String> = Vec::new();
    let mut read_anything = false;
    if interruptible_input().is_some() {
        while let Some(line) = read_raw_line() {
            read_anything = true;
            let line = line.strip_suffix('\n').unwrap_or(&line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() {
                break;
            }
            lines.push(line.to_string());
        }
    } else {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) if line.is_empty() => {
                    read_anything = true;
                    break;
                }
                Ok(line) => {
                    read_anything = true;
                    lines.push(line);
                }
                Err(_) => break,
            }
        }
    }
    read_anything.then(|| lines.join("\n"))
}

/// Present a numbered menu and return the 1-based index chosen.
///
/// `default` is what an empty or unparseable line accepts — the value shown
/// in the `Choice [n]:` hint. `None` at EOF / on a read error.
pub fn pick_numbered(prompt: &str, options: &[&str], default: usize) -> Option<usize> {
    eprintln!("awman: {prompt}");
    for (i, opt) in options.iter().enumerate() {
        eprintln!("  [{}] {opt}", i + 1);
    }
    eprint!("Choice [{}]: ", default);
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let buf = read_raw_line()?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return Some(default);
    }
    Some(trimmed.parse::<usize>().unwrap_or(default))
}

/// Puts the terminal in raw mode and restores it on drop, so an error or a
/// panic while a secret is being typed cannot leave the echo off.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Read one line from the terminal without echoing it. Esc and Ctrl-C
/// cancel; an empty line is `None` too. The text is held in a
/// [`SecretString`](crate::engine::auth::credential::SecretString) the moment
/// it is complete and is never printed or logged. Errors when the terminal
/// cannot enter raw mode (stdin is not a TTY).
pub fn read_secret_line(
    prompt: &str,
) -> std::io::Result<Option<crate::engine::auth::credential::SecretString>> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

    eprint!("awman: {prompt} (input hidden): ");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut typed = crate::engine::auth::credential::SecretString::input_buffer();
    let cancelled = {
        let _raw = RawModeGuard::enable()?;
        loop {
            if relay_interrupted() {
                break true;
            }
            if !event::poll(std::time::Duration::from_millis(25))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Enter => break false,
                KeyCode::Esc => break true,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    interrupt_relay();
                    break true;
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    typed.push_char(c)
                }
                KeyCode::Backspace => {
                    typed.pop_char();
                }
                _ => {}
            }
        }
    };
    eprintln!();
    // Wrapping first means every path below drops (and so overwrites) it.
    let secret = typed;
    Ok((!cancelled && !secret.expose().is_empty()).then_some(secret))
}

pub fn step_status_label(status: &StepStatus) -> String {
    status.label()
}

/// Raw keyed summary input allows SIGINT to become the command's exit 130.
pub fn read_prerequisite_report(
    prompt: &crate::data::prompt::Prompt<bool>,
) -> Result<bool, crate::command::error::CommandError> {
    use crossterm::event::{self, Event, KeyCode, KeyModifiers};
    for choice in &prompt.choices {
        if choice.key == '\n' {
            eprintln!("  {}", choice.label);
        } else {
            eprintln!("  [{}] {}", choice.key, choice.label);
        }
    }
    if prompt.choice_for_key('\n').is_some() {
        eprintln!("  [Esc] Cancel");
    }
    let _raw = RawModeGuard::enable().map_err(|_| crate::command::error::CommandError::Aborted)?;
    loop {
        if let Event::Key(key) =
            event::read().map_err(|_| crate::command::error::CommandError::Aborted)?
        {
            match key.code {
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err(crate::command::error::CommandError::Aborted)
                }
                KeyCode::Enter => {
                    return Ok(prompt
                        .answer_for_key('\n')
                        .unwrap_or_else(|| prompt.default_on_dismiss.unwrap_or(false)))
                }
                KeyCode::Esc => return Ok(prompt.default_on_dismiss.unwrap_or(false)),
                KeyCode::Char(ch) => {
                    if let Some(answer) = prompt.answer_for_key(ch) {
                        return Ok(answer);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::edit_line;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use tokio_util::sync::CancellationToken;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    /// Feed `events` one poll at a time, then report no input forever.
    fn scripted(
        events: Vec<Event>,
    ) -> impl FnMut(std::time::Duration) -> std::io::Result<Option<Event>> {
        let mut events = events.into_iter();
        move |_| Ok(events.next())
    }

    #[test]
    fn ctrl_c_at_a_prompt_cancels_the_invocation_and_interrupts_the_read() {
        let token = CancellationToken::new();
        let mut buf = String::new();
        let result = edit_line(
            &mut scripted(vec![
                key(KeyCode::Char('r'), KeyModifiers::NONE),
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                key(KeyCode::Enter, KeyModifiers::NONE),
            ]),
            &token,
            &mut buf,
            &mut |_| {},
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::Interrupted,
            "Ctrl-C must not fall through to a default answer"
        );
        assert!(
            token.is_cancelled(),
            "Ctrl-C is the invocation's first stage"
        );
    }

    #[test]
    fn an_interrupt_from_elsewhere_ends_a_waiting_prompt() {
        let token = CancellationToken::new();
        let waiting = token.clone();
        let mut polls = 0;
        let mut buf = String::new();
        let result = edit_line(
            &mut |_| {
                polls += 1;
                if polls == 3 {
                    // The signal listener's first stage, mid-prompt.
                    waiting.cancel();
                }
                Ok(None)
            },
            &token,
            &mut buf,
            &mut |_| {},
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn enter_returns_the_typed_line_and_ctrl_d_is_end_of_input() {
        let token = CancellationToken::new();
        let mut buf = String::new();
        let mut echoed = String::new();
        let read = edit_line(
            &mut scripted(vec![
                key(KeyCode::Char('c'), KeyModifiers::NONE),
                key(KeyCode::Char('x'), KeyModifiers::NONE),
                key(KeyCode::Backspace, KeyModifiers::NONE),
                key(KeyCode::Enter, KeyModifiers::NONE),
            ]),
            &token,
            &mut buf,
            &mut |text| echoed.push_str(text),
        )
        .unwrap();
        assert_eq!((read, buf.as_str()), (2, "c\n"));
        assert!(echoed.starts_with("cx"));
        let mut buf = String::new();
        let read = edit_line(
            &mut scripted(vec![key(KeyCode::Char('d'), KeyModifiers::CONTROL)]),
            &token,
            &mut buf,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(read, 0);
        assert!(!token.is_cancelled());
    }
}
