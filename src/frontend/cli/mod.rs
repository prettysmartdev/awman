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
mod interrupt;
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
        output::stderr_line(line);
    }
    let engines = ctx.engines.clone();
    let code = run_command(matches, ctx).await;
    for notice in engines.take_runtime_notices() {
        output::stderr_line(notice);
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
    // Ctrl-C is the CLI's to read: a listener of its own advances the
    // two-stage interrupt while the command runs (even while it blocks on a
    // prompt), and every terminal prompt answers to the same token.
    let interrupt = frontend.interrupt.clone();
    let listener = interrupt.listen();
    let _prompts = per_command::helpers::InputInterruptGuard::new(&interrupt.cancel_token());
    let dispatch = Dispatch::new(frontend, ctx.session, ctx.engines)
        .with_cancellation(interrupt.cancel_token());
    let completion = dispatch.run_relayed(&path_strs, argv).await;
    listener.abort();
    match completion {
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

/// Present a typed startup failure through the same renderer as dispatch,
/// including JSON output for API-daemon startup commands invoked by the CLI.
pub fn render_startup_error(matches: ArgMatches, error: CommandError) -> ExitCode {
    render_error_for_mode(&error, CliFrontend::new(matches).is_json_mode())
}

fn render_error_for_mode(error: &CommandError, json: bool) -> ExitCode {
    if json {
        println!(
            "{}",
            error_json(&format_error(error), error.code(), error.details().as_ref())
        );
        ExitCode::from(error_exit_code(error))
    } else {
        render_error(error)
    }
}

/// Structured reports are additive; ordinary errors retain their existing envelope.
pub(crate) fn error_json(
    message: &str,
    code: &str,
    details: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut body = serde_json::json!({"error": message});
    if let Some(details) = details {
        body["code"] = code.into();
        body["details"] = details.clone();
    }
    body
}

/// Present Layer 2's configuration-only repair (`config set|unset
/// runtime.kind`, run before any session or engine exists) exactly as the
/// dispatched `config` command would: the `wrote …` lines or `--json`
/// outcome on stdout, warnings on stderr, the usual error rendering.
pub fn render_config_repair(
    matches: ArgMatches,
    result: Result<crate::command::startup::RuntimeKindRepairOutcome, CommandError>,
) -> ExitCode {
    let json = CliFrontend::new(matches).is_json_mode();
    match result {
        Ok(repaired) => {
            for warning in &repaired.warnings {
                eprintln!("warning: {warning}");
            }
            render_outcome(&CommandOutcome::Config(repaired.outcome), json)
        }
        Err(error) => render_error_for_mode(&error, json),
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
    output::stderr_line(format_error(err));
    if let Some(observed) =
        crate::frontend::host_settings::observations(err.code(), err.details().as_ref())
    {
        output::stderr_line(observed);
    }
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

#[cfg(test)]
mod host_settings_error_contracts {
    #[test]
    fn local_and_relay_structured_errors_share_the_additive_json_envelope() {
        let details = serde_json::json!({"agent":"codex", "root":".codex", "observations_complete":false, "observed_bytes":6000, "observed_entries":3});
        let error =
            crate::command::error::CommandError::Relayed(crate::command::error::RelayedError {
                code: "host_settings_budget_exceeded".into(),
                exit_code: 2,
                message: "copy refused".into(),
                details: Some(details.clone()),
            });
        let local = super::error_json(
            &super::format_error(&error),
            error.code(),
            error.details().as_ref(),
        );
        let wire = crate::command::instance::relay::command_result_wire(&Err(error));
        let remote = wire.error.unwrap();
        let relayed = super::error_json(
            &super::format_error_text(&remote.code, &remote.message),
            &remote.code,
            remote.details.as_ref(),
        );
        assert_eq!(local, relayed);
        assert_eq!(local["details"], details);
        assert_eq!(local["code"], "host_settings_budget_exceeded");
        let observed =
            crate::frontend::host_settings::observations(&remote.code, remote.details.as_ref())
                .unwrap();
        assert!(observed.contains("partial; lower bounds"));
        assert!(observed.contains("at least 5.9 KiB in 3 entries"));
        let mut complete = details.clone();
        complete["observations_complete"] = true.into();
        let observed =
            crate::frontend::host_settings::observations(&remote.code, Some(&complete)).unwrap();
        assert!(observed.contains("Observed (complete)"));
        assert!(!observed.contains("at least"));
        assert_eq!(
            super::error_json("other failure", "other", None),
            serde_json::json!({"error":"other failure"})
        );
    }
}
