//! Pure-presentation helpers for the CLI frontend.
//!
//! Color/hyperlink decisions, exit-code maps for typed outcome variants,
//! and any other terminal-styling logic that does NOT depend on Layer 2
//! semantics belongs here.

use std::io::IsTerminal;

/// `true` when stdin is connected to a TTY. Drives the CLI frontend's
/// safe-default fallback for interactive prompts when stdin is piped.
pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

/// Write one line to stderr, dropping it when stderr cannot take it (its disk
/// is full, its reader is gone). `eprintln!` panics there instead. `awman
/// daemon start` runs through this frontend, so the lines it can print go
/// through here: a lost line must not end the daemon or replace its exit code.
pub(super) fn stderr_line(line: impl std::fmt::Display) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}
