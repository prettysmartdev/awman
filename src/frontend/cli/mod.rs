//! CLI frontend — argv-driven, stdout/stderr/stdin rendering.
//!
//! Per `aspec/architecture/2026-grand-architecture.md`.
//!
//! The entry point [`run`] is invoked by `main.rs` whenever clap parsing
//! succeeds with a subcommand. It builds a [`CliFrontend`] over the parsed
//! `clap::ArgMatches`, hands it to [`Dispatch`], and renders the resulting
//! [`CommandOutcome`] (or [`CommandError`]) to stdout/stderr.
//!
//! The CLI frontend contains NO business logic: every behavioral decision
//! lives in Layer 2.

use std::process::ExitCode;

use clap::ArgMatches;

use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::command::dispatch::{Dispatch, RuntimeContext};
use crate::command::error::{failure_codes, CommandError};
use crate::command::CommandOutcome;

mod command_frontend;
mod output;
mod parallel;
pub(crate) mod per_command;
mod user_message;

pub use command_frontend::{command_path_from_matches, CliFrontend};
pub use parallel::CliParallelFrontend;

/// Entry point for the CLI frontend.
///
/// Returns a process [`ExitCode`] reflecting the outcome of the dispatched
/// command.
///
/// `startup_messages` and `notices` come from Layer 2's startup and are
/// printed to stderr, one per line and in that order, before the command
/// runs. A builtin backend whose first open was deferred opens during the
/// command, so the notices it raises are printed after the command returns.
pub async fn run(
    matches: ArgMatches,
    ctx: RuntimeContext,
    startup_messages: Vec<String>,
    notices: Vec<String>,
) -> ExitCode {
    for line in startup_messages.iter().chain(&notices) {
        eprintln!("{line}");
    }
    let engines = ctx.engines.clone();
    let code = run_command(matches, ctx).await;
    for notice in engines.take_runtime_notices() {
        eprintln!("{notice}");
    }
    code
}

async fn run_command(matches: ArgMatches, ctx: RuntimeContext) -> ExitCode {
    let path = command_path_from_matches(&matches);
    if path.is_empty() {
        // `main.rs` should already have routed bare invocations to the TUI.
        eprintln!("awman: no subcommand supplied; run `awman --help` for usage.");
        return ExitCode::from(2);
    }
    let path_strs: Vec<&str> = path.iter().map(|s| s.as_str()).collect();

    // The runtime-tier guard and the squad gateway are catalogue-driven and
    // resolved by `Dispatch::run_command` (WI 0113 F-04). The CLI names no
    // squad subcommand of its own.
    let argv: Vec<String> = ctx
        .session
        .read()
        .await
        .env()
        .argv()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let frontend = CliFrontend::new(matches);
    let json = frontend.is_json_mode();
    let frontend = match frontend.with_argv(&argv) {
        Ok(frontend) => frontend,
        Err(error) => return render_error_for_mode(&error, json),
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let dispatch =
        Dispatch::new(frontend, ctx.session, ctx.engines).with_cancellation(cancel.clone());
    match cancel_on_interrupt(dispatch.run_relayed(&path_strs, argv), &cancel).await {
        Ok(crate::command::dispatch::CliCompletion::Local(result)) => match *result {
            Ok(outcome) => render_outcome(&outcome, json),
            Err(err) => render_error_for_mode(&err, json),
        },
        Ok(crate::command::dispatch::CliCompletion::Relayed(result)) => {
            CliFrontend::render_relay_result(result, json)
        }
        Err(error) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"error":format!("awman: {}",error.message)})
                );
            } else {
                eprintln!("awman: {}", error.message);
            }
            ExitCode::from(error.exit_code)
        }
    }
}

/// Run `work`, cancelling the command's token on Ctrl-C and then still
/// waiting for it: a command that owns an agent (an `init`, `ready` or
/// `project setup` audit, a prompted session) stops it and removes its
/// container before it returns. A relayed command's interrupt is forwarded
/// to the daemon by the relay itself.
///
/// A second Ctrl-C while the command is still stopping exits at once with
/// the interrupt status, as an unhandled SIGINT would, so a command that
/// does not watch its token can always be killed.
async fn cancel_on_interrupt<F: std::future::Future>(
    work: F,
    cancel: &tokio_util::sync::CancellationToken,
) -> F::Output {
    tokio::pin!(work);
    tokio::select! {
        output = &mut work => return output,
        Ok(()) = tokio::signal::ctrl_c() => cancel.cancel(),
    }
    tokio::select! {
        output = &mut work => output,
        Ok(()) = tokio::signal::ctrl_c() => {
            std::process::exit(crate::data::command_status::CANCELLED_EXIT_CODE)
        }
    }
}

/// Present a typed startup failure through the same renderer as dispatch,
/// including JSON output for API-daemon startup commands invoked by the CLI.
pub fn render_startup_error(matches: ArgMatches, error: CommandError) -> ExitCode {
    render_error_for_mode(&error, CliFrontend::new(matches).is_json_mode())
}

fn render_error_for_mode(error: &CommandError, json: bool) -> ExitCode {
    if json {
        println!("{}", serde_json::json!({ "error": format_error(error) }));
        ExitCode::from(error_exit_code(error))
    } else {
        render_error(error)
    }
}

/// True for the TTY form of a bare command that has a TUI form, which main.rs
/// opens in the TUI.
///
/// Which commands those are is the catalogue's fact
/// ([`CommandCatalogue::opens_tui_when_bare`]); this keeps only the two facts
/// about *this invocation* that a frontend is the right place to read — is
/// stdin a terminal, and did the user ask for headless output.
/// `--json` implies `--headless` through the catalogue's own `implies`
/// edge, which `CliFrontend::explicit_non_interactive` resolves, so this no
/// longer spells that rule out a second time.
pub fn is_bare_tui_invocation(matches: &ArgMatches) -> bool {
    let path = command_path_from_matches(matches);
    let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
    CommandCatalogue::get().opens_tui_when_bare(&path_refs)
        && output::stdin_is_tty()
        && !CliFrontend::explicit_non_interactive(matches, &path)
}

/// Format a successful [`CommandOutcome`] to user-facing stdout text.
/// Returns `None` when the outcome carries nothing additional to print
/// beyond what the engine already streamed via `report_*` to stderr.
///
/// The previous implementation fell back to `serde_json::to_string_pretty`
/// for every non-Empty variant, which surfaced raw JSON as the primary
/// user output for `chat`, `status`, `config`, etc. Per-variant rendering
/// now lives in [`per_command::render`].
pub(crate) fn format_outcome(outcome: &CommandOutcome, json: bool) -> Option<String> {
    per_command::render::render(outcome, json)
}

/// Format a [`CommandError`] to the user-visible stderr string: the
/// error's own text, which names every fix as an `awman` command, followed
/// by the CLI's own next step for its code, when it has one.
pub(crate) fn format_error(err: &CommandError) -> String {
    format_error_text(err.code(), &err.to_string())
}

/// [`format_error`] over an error's code and text, which is all a relayed
/// command's result carries.
pub(crate) fn format_error_text(code: &str, message: &str) -> String {
    match cli_hint(code) {
        Some(hint) => format!("awman: {message}\n  {hint}"),
        None => format!("awman: {message}"),
    }
}

/// The CLI's own next step for a failure code: where its help is.
fn cli_hint(code: &str) -> Option<&'static str> {
    match code {
        failure_codes::UNKNOWN_SUBCOMMAND => Some("try `awman --help` for the full command list"),
        _ => None,
    }
}

/// Render a successful [`CommandOutcome`] to stdout and return the
/// process exit code.
fn render_outcome(outcome: &CommandOutcome, json: bool) -> ExitCode {
    if let Some(s) = format_outcome(outcome, json) {
        println!("{s}");
    }
    ExitCode::from(outcome_exit_code(outcome))
}

/// Pure mapping from a successful [`CommandOutcome`] to a process exit code.
///
/// Some commands deliberately complete without short-circuiting on per-item
/// failures and report those failures inside the outcome instead — today,
/// `new skill --pull-all`, which must still refresh every reachable library
/// when one upstream is gone. Their aggregate status has to reach scripts and
/// CI as a non-zero exit code even though the command itself returned `Ok`.
fn outcome_exit_code(outcome: &CommandOutcome) -> u8 {
    u8::try_from(outcome.exit_code()).unwrap_or(1)
}

/// Render a [`CommandError`] to stderr and return the corresponding
/// process exit code.
fn render_error(err: &CommandError) -> ExitCode {
    eprintln!("{}", format_error(err));
    ExitCode::from(error_exit_code(err))
}

/// Pure mapping from a [`CommandError`] to a process exit code `u8`.
/// Factored out so the mapping is unit-testable without capturing stderr.
///
/// Mapping per `aspec/uxui/cli.md`:
///   2 — invalid usage / parse / flag conflict
///   3 — missing Docker / container backend
///   4 — missing referenced work item
///   130 — user aborted (Ctrl-C)
///   1 — every other failure
pub(crate) fn error_exit_code(err: &CommandError) -> u8 {
    err.exit_code()
}

#[cfg(test)]
mod wait_failure_tests;
