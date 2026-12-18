//! The CLI's one input path: every prompt reads the person's keys or lines
//! through here.
//!
//! None of these helpers tests whether stdin is a terminal to invent an
//! answer, and none answers on the user's behalf: whether this run can ask a
//! human at all is `CliFrontend::non_interactive` (Layer 2's
//! `ResolvedFlags::is_headless`), and what to answer when it cannot is the CLI
//! profile in `src/command/headless.rs`. An `ask_*` body consults those two
//! before reaching for anything here.
//!
//! On a terminal, input is read key by key in raw mode with the invocation's
//! cancellation token in scope ([`InputInterruptGuard`]): Ctrl-C cancels the
//! token (the first stage of `frontend::cli::interrupt`) and the question is
//! aborted with `CommandError::Aborted`, never answered with its default; a
//! token cancelled elsewhere ends the read the same way. Esc dismisses the
//! question, which means the prompt's dismissal answer. Ctrl-D (or a closed
//! stdin) is end of input. Piped stdin is read line by line.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio_util::sync::CancellationToken;

use crate::command::error::CommandError;
use crate::data::prompt::Prompt;
use crate::data::step_status::StepStatus;

/// What one read of the person's input produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Input {
    /// A submitted line, without its line ending.
    Line(String),
    /// Esc: the person dismissed the question.
    Dismissed,
    /// Input ended: Ctrl-D, a closed stdin, or a read error.
    Eof,
    /// Ctrl-C, or the invocation was cancelled before or during the read.
    Interrupted,
}

impl Input {
    /// The submitted line; `None` for a dismissal or the end of input;
    /// `Aborted` for an interrupt.
    fn answer(self) -> Result<Option<String>, CommandError> {
        match self {
            Self::Line(line) => Ok(Some(line)),
            Self::Dismissed | Self::Eof => Ok(None),
            Self::Interrupted => Err(CommandError::Aborted),
        }
    }
}

// ─── The interrupt in scope ────────────────────────────────────────────────

/// The token a terminal prompt answers to: the invocation's own for a local
/// run, one dialog's while a relayed dialog is drawn. The terminal is one per
/// process, so the slot is too; guards nest and restore what they replaced.
static INPUT_INTERRUPT: std::sync::Mutex<Option<CancellationToken>> = std::sync::Mutex::new(None);

fn swap_input_interrupt(token: Option<CancellationToken>) -> Option<CancellationToken> {
    let mut slot = INPUT_INTERRUPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::replace(&mut *slot, token)
}

/// The token in scope for this read.
fn input_interrupt() -> Option<CancellationToken> {
    #[cfg(test)]
    if let Some(token) = script::token() {
        return Some(token);
    }
    INPUT_INTERRUPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Make terminal prompts interruptible by `token` while the guard lives. The
/// CLI holds one for the whole invocation; a relayed dialog nests its own.
pub(crate) struct InputInterruptGuard(Option<CancellationToken>);

impl InputInterruptGuard {
    pub(crate) fn new(token: &CancellationToken) -> Self {
        Self(swap_input_interrupt(Some(token.clone())))
    }
}

impl Drop for InputInterruptGuard {
    fn drop(&mut self) {
        swap_input_interrupt(self.0.take());
    }
}

// ─── The key source ────────────────────────────────────────────────────────

/// Where raw-mode prompts read keys from: the terminal, or a test's script.
trait KeySource {
    /// One terminal event within `timeout`, or `None` when there was none.
    fn next_event(&mut self, timeout: Duration) -> std::io::Result<Option<Event>>;
}

/// The terminal in raw mode, restored when dropped, so an error or a panic
/// mid-prompt cannot leave the echo off.
struct Terminal;

impl Terminal {
    fn open() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl KeySource for Terminal {
    fn next_event(&mut self, timeout: Duration) -> std::io::Result<Option<Event>> {
        if !crossterm::event::poll(timeout)? {
            return Ok(None);
        }
        crossterm::event::read().map(Some)
    }
}

/// Open the key source: the terminal in raw mode, or a test's script.
fn open_keys() -> std::io::Result<Box<dyn KeySource>> {
    #[cfg(test)]
    if script::active() {
        return Ok(Box::new(script::Scripted));
    }
    Ok(Box::new(Terminal::open()?))
}

/// Whether prompts read keys (a token is in scope and stdin is a terminal)
/// rather than lines from a pipe.
fn reads_keys() -> bool {
    use std::io::IsTerminal;
    #[cfg(test)]
    if script::active() {
        return true;
    }
    input_interrupt().is_some() && std::io::stdin().is_terminal()
}

/// One step of a key loop.
enum Next {
    Key(KeyEvent),
    /// Nothing was pressed within the timeout.
    Idle,
    /// Ctrl-C (which cancels `token`), or `token` was cancelled elsewhere.
    Interrupted,
}

/// The one place a key is read. Every raw-mode prompt loops over this, so
/// Ctrl-C means the same everywhere: it cancels the invocation's token and
/// the question is interrupted.
fn next_key(
    keys: &mut dyn KeySource,
    token: &CancellationToken,
    timeout: Duration,
) -> std::io::Result<Next> {
    if token.is_cancelled() {
        return Ok(Next::Interrupted);
    }
    let Some(Event::Key(key)) = keys.next_event(timeout)? else {
        return Ok(Next::Idle);
    };
    if key.kind == KeyEventKind::Release {
        return Ok(Next::Idle);
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        token.cancel();
        return Ok(Next::Interrupted);
    }
    // In raw mode Enter arrives as CR, but a line feed (a typed Ctrl-J, or a
    // script writing `answer\n` to a pseudo-terminal) arrives as Ctrl-J.
    // Both end the line, as in readline.
    if key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(Next::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    }
    Ok(Next::Key(key))
}

/// How often a waiting key loop rechecks the token.
const KEY_POLL: Duration = Duration::from_millis(25);

/// Run `on_key` over keys until it settles on an answer. `None` when the
/// question was interrupted. Every raw-mode prompt and picker reads here.
pub(crate) fn read_keys<T>(
    mut on_key: impl FnMut(KeyEvent) -> Option<T>,
) -> std::io::Result<Option<T>> {
    let token = input_interrupt().unwrap_or_default();
    let mut keys = open_keys()?;
    loop {
        match next_key(keys.as_mut(), &token, KEY_POLL)? {
            Next::Interrupted => return Ok(None),
            Next::Idle => {}
            Next::Key(key) => {
                if let Some(answer) = on_key(key) {
                    return Ok(Some(answer));
                }
            }
        }
    }
}

/// Esc dismisses progress. A closed dialog or Ctrl-C interrupts the read.
pub(crate) fn wait_for_progress(finished: impl Fn() -> bool) -> Result<(), CommandError> {
    let token = input_interrupt().unwrap_or_default();
    let mut keys = open_keys().map_err(|_| CommandError::Aborted)?;
    while !finished() {
        match next_key(keys.as_mut(), &token, KEY_POLL) {
            Ok(Next::Key(KeyEvent {
                code: KeyCode::Esc, ..
            })) => break,
            Ok(Next::Interrupted) | Err(_) => return Err(CommandError::Aborted),
            _ => {}
        }
    }
    Ok(())
}

fn is_ctrl(key: &KeyEvent, ch: char) -> bool {
    key.code == KeyCode::Char(ch) && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn echo(text: &str) {
    eprint!("{text}");
    let _ = std::io::Write::flush(&mut std::io::stderr());
}

/// The raw-mode line editor: Enter submits, Esc dismisses, Ctrl-D is end of
/// input, Backspace erases.
fn edit_line() -> Input {
    let mut buf = String::new();
    let read = read_keys(|key| match key.code {
        KeyCode::Enter => {
            echo("\r\n");
            Some(Input::Line(std::mem::take(&mut buf)))
        }
        KeyCode::Esc => {
            echo("\r\n");
            Some(Input::Dismissed)
        }
        _ if is_ctrl(&key, 'd') => {
            echo("\r\n");
            Some(Input::Eof)
        }
        KeyCode::Backspace => {
            if buf.pop().is_some() {
                echo("\x08 \x08");
            }
            None
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            buf.push(ch);
            echo(ch.encode_utf8(&mut [0; 4]));
            None
        }
        _ => None,
    });
    match read {
        Ok(Some(input)) => input,
        Ok(None) => {
            echo("\r\n");
            Input::Interrupted
        }
        Err(_) => Input::Eof,
    }
}

/// Read one line of input: keys on a terminal, a line from a pipe.
fn next_line() -> Input {
    let token = input_interrupt();
    if token.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Input::Interrupted;
    }
    if reads_keys() {
        return edit_line();
    }
    let mut buf = String::new();
    let input = match std::io::stdin().read_line(&mut buf) {
        Ok(0) => Input::Eof,
        Ok(_) => Input::Line(buf.trim_end_matches(['\r', '\n']).to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Input::Interrupted,
        Err(_) => Input::Eof,
    };
    if token.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Input::Interrupted;
    }
    input
}

// ─── Prompts ───────────────────────────────────────────────────────────────

/// Read one line and return it trimmed; `None` when dismissed or at the end
/// of input; `Aborted` on Ctrl-C.
pub fn read_line(prompt: &str) -> Result<Option<String>, CommandError> {
    eprintln!("awman: {prompt}");
    Ok(next_line().answer()?.map(|line| line.trim().to_string()))
}

/// Ask a yes/no question that has no default at all, re-asking until the
/// answer is `y` or `n`. `None` when dismissed or at the end of input.
///
/// The form for a question nobody may answer on the user's behalf: the squad
/// interview's confirmations have no `HeadlessDefaults` row, and the TUI's
/// `DialogRequest::YesNo` has no Enter-default either, so neither frontend
/// invents one (F-19).
pub fn yes_no_required(prompt: &str) -> Result<Option<bool>, CommandError> {
    loop {
        eprintln!("awman: {prompt} [y/n]");
        let Some(line) = next_line().answer()? else {
            return Ok(None);
        };
        match line.trim() {
            "y" | "Y" => return Ok(Some(true)),
            "n" | "N" => return Ok(Some(false)),
            _ => eprintln!("awman: please answer y or n."),
        }
    }
}

/// Read lines until a blank line or the end of input (Ctrl-D), joined with
/// newlines. `None` when dismissed (Esc) or when nothing could be read at
/// all; `Aborted` on Ctrl-C, never the lines typed so far.
pub fn read_multiline(prompt: &str) -> Result<Option<String>, CommandError> {
    eprintln!("awman: {prompt}");
    eprintln!("awman: (enter a blank line or press Ctrl+D when done)");
    let mut lines: Vec<String> = Vec::new();
    let mut read_anything = false;
    loop {
        match next_line() {
            Input::Line(line) if line.is_empty() => {
                read_anything = true;
                break;
            }
            Input::Line(line) => {
                read_anything = true;
                lines.push(line);
            }
            Input::Eof => break,
            Input::Dismissed => return Ok(None),
            Input::Interrupted => return Err(CommandError::Aborted),
        }
    }
    Ok(read_anything.then(|| lines.join("\n")))
}

/// Present a numbered list and return the 0-based index of the row picked.
///
/// For a relayed list whose rows are data (a `ListPicker`), not keyed
/// choices. There is no default row: an empty line or Esc is a dismissal
/// (`None`, as is the end of input), and anything that is not a listed
/// number is asked again, so neither an empty line nor a typo ever picks a
/// row. Ctrl-C is `Aborted`.
pub fn pick_numbered(prompt: &str, options: &[&str]) -> Result<Option<usize>, CommandError> {
    eprintln!("awman: {prompt}");
    for (i, opt) in options.iter().enumerate() {
        eprintln!("  [{}] {opt}", i + 1);
    }
    eprintln!("  [Esc] Dismiss");
    loop {
        eprint!("choice [1-{}]: ", options.len());
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let Some(line) = next_line().answer()? else {
            return Ok(None);
        };
        let typed = line.trim();
        if typed.is_empty() {
            return Ok(None);
        }
        if let Some(index) = typed
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|index| *index < options.len())
        {
            return Ok(Some(index));
        }
        eprintln!("awman: answer a number from 1 to {}.", options.len());
    }
}

/// The answer to a keyed question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyAnswer {
    /// One of the question's keys.
    Key(char),
    /// Esc, or an empty line when the question has a dismissal answer.
    Dismissed,
    /// The input ended before an answer.
    Eof,
}

/// Show `keys` (a Layer 2 prompt's choices) and read one of them: the key
/// itself or its 1-based position. An empty line takes the `'\n'` choice
/// when there is one and dismisses when `empty_dismisses` (the dismissal
/// answers the question rather than aborting it); anything else is asked
/// again, so a typo never answers. Esc is always listed under the name
/// Layer 2 gave it (`dismiss_label`). Every keyed question the CLI is asked,
/// local or relayed, reads here.
pub(crate) fn read_key_choice(
    keys: &[(char, String)],
    dismiss_label: &str,
    empty_dismisses: bool,
) -> Result<KeyAnswer, CommandError> {
    for (key, label) in keys {
        match key {
            '\n' => eprintln!("  [Enter] {label}"),
            key => eprintln!("  [{key}] {label}"),
        }
    }
    eprintln!("  [Esc] {dismiss_label}");
    let typable: Vec<String> = keys
        .iter()
        .filter(|(key, _)| *key != '\n')
        .map(|(key, _)| key.to_string())
        .collect();
    loop {
        eprint!("choice [{}]: ", typable.join("/"));
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let line = match next_line() {
            Input::Line(line) => line,
            Input::Dismissed => return Ok(KeyAnswer::Dismissed),
            Input::Eof => return Ok(KeyAnswer::Eof),
            Input::Interrupted => return Err(CommandError::Aborted),
        };
        let typed = line.trim();
        if typed.is_empty() {
            if keys.iter().any(|(key, _)| *key == '\n') {
                return Ok(KeyAnswer::Key('\n'));
            }
            if empty_dismisses {
                return Ok(KeyAnswer::Dismissed);
            }
            continue;
        }
        let mut chars = typed.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            if keys.iter().any(|(key, _)| *key == ch) {
                return Ok(KeyAnswer::Key(ch));
            }
        }
        if let Some((key, _)) = typed
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| keys.get(i))
        {
            return Ok(KeyAnswer::Key(*key));
        }
        eprintln!("awman: answer one of {}.", typable.join(", "));
    }
}

/// Whether a relayed question's dismissal answers one of its choices: Layer
/// 2 names the dismissal after its `default_on_dismiss` choice
/// (`prompts::dismiss_label`), so a label that is one of `keys` is an answer
/// and any other (`prompts::ABORT_LABEL`) aborts.
pub(crate) fn dismissal_answers(keys: &[(char, String)], dismiss_label: &str) -> bool {
    keys.iter().any(|(_, label)| label == dismiss_label)
}

/// A keyed question answered by a single key press, without Enter: a
/// choice's key (Enter for a `'\n'` choice), or Esc / Ctrl-D for the
/// dismissal answer (`Aborted` when there is none). Ctrl-C is `Aborted`.
pub(crate) fn press_key<D: Clone + PartialEq>(prompt: &Prompt<D>) -> Result<D, CommandError> {
    for choice in &prompt.choices {
        match choice.key {
            '\n' => eprintln!("  [Enter] {}", choice.label),
            key => eprintln!("  [{key}] {}", choice.label),
        }
    }
    eprintln!("  [Esc] {}", crate::command::prompts::dismiss_label(prompt));
    let read = read_keys(|key| match key.code {
        KeyCode::Esc => Some(None),
        _ if is_ctrl(&key, 'd') => Some(None),
        KeyCode::Enter => prompt.answer_for_key('\n').map(Some),
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            prompt.answer_for_key(ch).map(Some)
        }
        _ => None,
    })
    .map_err(|_| CommandError::InteractiveInputUnavailable {
        prompt: prompt.title.clone(),
    })?;
    match read {
        None => Err(CommandError::Aborted),
        Some(Some(answer)) => Ok(answer),
        Some(None) => prompt
            .default_on_dismiss
            .clone()
            .ok_or(CommandError::Aborted),
    }
}

/// The key pressed since the last call, if any, without waiting: for a
/// countdown that keeps running while it listens. Ctrl-C is `Aborted`.
pub(crate) fn pending_key() -> Result<Option<char>, CommandError> {
    let token = input_interrupt().unwrap_or_default();
    let Ok(mut keys) = open_keys() else {
        return Ok(None);
    };
    loop {
        match next_key(keys.as_mut(), &token, Duration::ZERO) {
            Ok(Next::Interrupted) => return Err(CommandError::Aborted),
            Ok(Next::Key(KeyEvent {
                code: KeyCode::Char(ch),
                modifiers,
                ..
            })) if !modifiers.contains(KeyModifiers::CONTROL) => return Ok(Some(ch)),
            Ok(Next::Key(_)) => {}
            Ok(Next::Idle) | Err(_) => return Ok(None),
        }
    }
}

/// Read one line from the terminal without echoing it. Esc and an empty line
/// are `None`; Ctrl-C is `Aborted`. The text is held in a
/// [`SecretString`](crate::engine::auth::credential::SecretString) the moment
/// it is typed and is never printed or logged. `None` too when the terminal
/// cannot enter raw mode (stdin is not a TTY).
pub fn read_secret_line(
    prompt: &str,
) -> Result<Option<crate::engine::auth::credential::SecretString>, CommandError> {
    eprint!("awman: {prompt} (input hidden): ");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut typed = crate::engine::auth::credential::SecretString::input_buffer();
    let read = read_keys(|key| match key.code {
        KeyCode::Enter => Some(true),
        KeyCode::Esc => Some(false),
        KeyCode::Backspace => {
            typed.pop_char();
            None
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            typed.push_char(c);
            None
        }
        _ => None,
    });
    eprintln!();
    // Every path below drops (and so overwrites) the buffer.
    let secret = typed;
    match read {
        Ok(None) => Err(CommandError::Aborted),
        Ok(Some(true)) if !secret.expose().is_empty() => Ok(Some(secret)),
        Ok(Some(_)) | Err(_) => Ok(None),
    }
}

pub fn step_status_label(status: &StepStatus) -> String {
    status.label()
}

/// A test's keys in place of the terminal, on this thread only, with a
/// token of its own in scope.
#[cfg(test)]
pub(crate) mod script {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    thread_local! {
        static SCRIPT: RefCell<Option<(VecDeque<Event>, CancellationToken)>> =
            const { RefCell::new(None) };
    }

    pub(super) fn active() -> bool {
        SCRIPT.with(|script| script.borrow().is_some())
    }

    pub(super) fn token() -> Option<CancellationToken> {
        SCRIPT.with(|script| script.borrow().as_ref().map(|(_, token)| token.clone()))
    }

    /// Feeds the installed script one event per poll; an exhausted script is
    /// the end of input.
    pub(super) struct Scripted;

    impl KeySource for Scripted {
        fn next_event(&mut self, _: Duration) -> std::io::Result<Option<Event>> {
            SCRIPT.with(|script| {
                let mut script = script.borrow_mut();
                let (events, _) = script.as_mut().expect("a key script is installed");
                events
                    .pop_front()
                    .map(Some)
                    .ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
            })
        }
    }

    /// The installed script; removed when dropped.
    pub(crate) struct ScriptedKeys(CancellationToken);

    impl ScriptedKeys {
        pub(crate) fn install(events: impl IntoIterator<Item = Event>) -> Self {
            let token = CancellationToken::new();
            SCRIPT.with(|script| {
                *script.borrow_mut() = Some((events.into_iter().collect(), token.clone()))
            });
            Self(token)
        }

        /// The invocation token prompts answer to while the script is in.
        pub(crate) fn token(&self) -> &CancellationToken {
            &self.0
        }
    }

    impl Drop for ScriptedKeys {
        fn drop(&mut self) {
            SCRIPT.with(|script| *script.borrow_mut() = None);
        }
    }

    pub(crate) fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub(crate) fn ctrl(ch: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }

    /// `text` typed, then Enter.
    pub(crate) fn line(text: &str) -> Vec<Event> {
        text.chars()
            .map(|ch| key(KeyCode::Char(ch)))
            .chain([key(KeyCode::Enter)])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::script::{ctrl, key, line, ScriptedKeys};
    use super::*;

    #[test]
    fn ctrl_c_at_a_prompt_cancels_the_invocation_and_interrupts_the_read() {
        let keys = ScriptedKeys::install([key(KeyCode::Char('r')), ctrl('c'), key(KeyCode::Enter)]);
        assert_eq!(next_line(), Input::Interrupted, "never a default answer");
        assert!(keys.token().is_cancelled(), "Ctrl-C is the first stage");
        assert!(matches!(read_line("q?"), Err(CommandError::Aborted)));
    }

    #[test]
    fn an_interrupt_from_elsewhere_ends_a_waiting_prompt() {
        let keys = ScriptedKeys::install([]);
        keys.token().cancel();
        assert_eq!(next_line(), Input::Interrupted);
    }

    #[test]
    fn enter_submits_esc_dismisses_and_ctrl_d_ends_input() {
        let keys = ScriptedKeys::install([
            key(KeyCode::Char('c')),
            key(KeyCode::Char('x')),
            key(KeyCode::Backspace),
            key(KeyCode::Enter),
            key(KeyCode::Esc),
            ctrl('d'),
        ]);
        assert_eq!(next_line(), Input::Line("c".into()));
        assert_eq!(next_line(), Input::Dismissed);
        assert_eq!(next_line(), Input::Eof);
        assert!(!keys.token().is_cancelled());
    }

    #[test]
    fn a_line_feed_ends_the_line_like_enter() {
        // `answer\n` written to a pseudo-terminal in raw mode arrives as
        // Ctrl-J, not Enter.
        let _keys = ScriptedKeys::install([key(KeyCode::Char('y')), ctrl('j')]);
        assert_eq!(next_line(), Input::Line("y".into()));
    }

    #[test]
    fn ctrl_c_aborts_yes_no_multiline_and_secret_questions() {
        let _keys = ScriptedKeys::install([ctrl('c')]);
        assert!(matches!(yes_no_required("ok?"), Err(CommandError::Aborted)));
        let _keys = ScriptedKeys::install(line("first line").into_iter().chain([ctrl('c')]));
        assert!(
            matches!(read_multiline("summary?"), Err(CommandError::Aborted)),
            "an interrupted summary is not the lines typed so far"
        );
        let _keys = ScriptedKeys::install([key(KeyCode::Char('s')), ctrl('c')]);
        assert!(matches!(
            read_secret_line("token"),
            Err(CommandError::Aborted)
        ));
        let _keys = ScriptedKeys::install([ctrl('c')]);
        assert!(matches!(
            read_key_choice(&[('y', "Yes".into())], "No", true),
            Err(CommandError::Aborted)
        ));
    }

    #[test]
    fn a_keyed_question_reasks_on_a_typo_and_an_empty_line_dismisses() {
        let keys = [('c', "Commit".to_string()), ('a', "Abort".to_string())];
        let _script = ScriptedKeys::install(line("x").into_iter().chain(line("2")));
        assert_eq!(
            read_key_choice(&keys, "Abort", true).unwrap(),
            KeyAnswer::Key('a')
        );
        let _script = ScriptedKeys::install(line(""));
        assert_eq!(
            read_key_choice(&keys, "Abort", true).unwrap(),
            KeyAnswer::Dismissed
        );
        let _script = ScriptedKeys::install(line("").into_iter().chain(line("c")));
        assert_eq!(
            read_key_choice(&keys, "Cancel", false).unwrap(),
            KeyAnswer::Key('c'),
            "no dismissal answer: an empty line asks again"
        );
    }
}
