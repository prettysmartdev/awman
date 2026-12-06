//! `WorkflowFrontend` impl for the CLI.
//!
//! The CLI asks on a terminal and answers from the CLI headless profile
//! otherwise. The Workflow Control Board, the step-complete question, the
//! countdown's keys and the resume questions are Layer 2's
//! (`command::prompts`): the CLI prints their labels under each choice's
//! `WorkflowChoice::key` (unavailable choices with their reasons) and
//! decodes an answer exactly as the TUI and a relayed CLI do.

use std::time::Duration;

use crate::command::error::CommandError;
use crate::command::prompts;
use crate::data::dialog::{
    workflow_choice_for_key, DialogResponse, WorkflowChoiceOption, WorkflowControlBoardState,
};
use crate::data::prompt::Prompt;
use crate::data::workflow_definition::WorkflowStep;
use crate::data::workflow_state::{PhaseKind, WorkflowState};
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, NextAction, ParallelGroupDecision, ResumeMismatch, StepOutput,
    WorkflowOutcome, WorkflowStepProgressInfo, WorkflowStepStatus, YoloTickOutcome,
};
use crate::engine::workflow::frontend::WorkflowFrontend;

use crate::frontend::cli::command_frontend::CliFrontend;

impl CliFrontend {
    /// The countdown line: the long-standing "yolo: auto-advancing" wording for
    /// the silence and retry countdowns, the agent-report wording otherwise.
    fn countdown_text(&self, secs: u64) -> String {
        use crate::engine::workflow::actions::CountdownKind;
        match self.countdown_kind {
            CountdownKind::StuckStep | CountdownKind::FailureRetry => {
                format!(" yolo: auto-advancing in {secs}s ")
            }
            kind => format!(
                " {} ",
                crate::frontend::program_status_text::countdown_label(kind, secs)
            ),
        }
    }
}

impl WorkflowFrontend for CliFrontend {
    fn set_container_source(
        &mut self,
        source: Option<crate::engine::workflow::frontend::ContainerSource>,
    ) {
        if let Some(recorder) = &self.worker_events {
            recorder.container_source(source);
        }
    }
    fn report_pull_request_created(&mut self, url: &str) {
        if let Some(recorder) = &self.worker_events {
            recorder.writer.record_pull_request(url);
        }
    }
    fn report_workflow_state(&mut self, state: &WorkflowState) {
        if let Some(recorder) = &self.worker_events {
            recorder.state(state);
        }
    }
    fn show_workflow_control_board(
        &mut self,
        _state: &WorkflowState,
        available: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.workflow_next_action(available));
        }

        // If stdio is currently bound to a container PTY (e.g. the dialog
        // was triggered by the container becoming stuck), release it before
        // printing the menu so the user's keystrokes reach the prompt
        // instead of being forwarded into the container. The container is
        // left running; we rebind below if the user keeps it running.
        let was_bound = self.unbind_container_stdio();
        let (action, lines_printed) = match read_board_action(available) {
            Ok(read) => read,
            Err(error) => {
                // A failed read must not leave a running container's PTY
                // unbound. Ctrl-C (`Aborted`) stops the command, which tears
                // the container down, so there is nothing to rebind to.
                if was_bound && rebinds_after(&error) {
                    self.rebind_container_stdio();
                }
                return Err(error.into());
            }
        };

        // If the user chose to keep the still-running container, erase the
        // menu we printed and rebind stdio. For any other action, the engine
        // will cancel the container or transition to a new step, so leaving
        // stdio unbound is correct.
        if was_bound && resumes_container(&action) {
            erase_lines_above(lines_printed);
            self.rebind_container_stdio();
        }

        Ok(action)
    }

    /// The engine's follow-up about a running parallel group. Its wording,
    /// choices and dismissal answer are all `prompt`'s.
    fn ask_parallel_group(
        &mut self,
        prompt: &Prompt<ParallelGroupDecision>,
    ) -> Result<ParallelGroupDecision, EngineError> {
        Ok(self.pick_from_prompt(prompt)?)
    }

    fn yolo_countdown_started(
        &mut self,
        _step_name: &str,
        kind: crate::engine::workflow::actions::CountdownKind,
    ) {
        self.countdown_kind = kind;
    }

    fn yolo_countdown_tick(
        &mut self,
        _step_name: &str,
        remaining: Duration,
        _total: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        use crate::engine::workflow::timing::YOLO_SINK_THROTTLE_INTERVAL;
        use std::io::Write as _;

        if remaining.is_zero() {
            if self.raw_mode_guard.is_some() {
                // Clear the overlay line before advancing.
                if let Ok((_, rows)) = crossterm::terminal::size() {
                    let mut out = std::io::stdout().lock();
                    let _ = write!(out, "\x1b7\x1b[{};1H\x1b[2K\x1b8", rows);
                    let _ = out.flush();
                } else {
                    // Terminal size unavailable in raw mode: fall back to
                    // stderr with explicit \r\n so the message lands on its
                    // own line.
                    let mut err = std::io::stderr().lock();
                    let _ = write!(err, "\r\n  yolo: auto-advancing to next step...\r\n");
                    let _ = err.flush();
                }
            } else {
                eprintln!("\r\x1b[2K  yolo: auto-advancing to next step...");
            }
            return Ok(YoloTickOutcome::Continue);
        }

        let should_emit = self
            .last_sink_message_time
            .map(|t| t.elapsed() >= YOLO_SINK_THROTTLE_INTERVAL)
            .unwrap_or(true);

        if self.raw_mode_guard.is_some() {
            // Raw mode: ANSI overlay on the last terminal line.
            if should_emit {
                let secs = remaining.as_secs();
                let msg = self.countdown_text(secs);
                if let Ok((_, rows)) = crossterm::terminal::size() {
                    let mut out = std::io::stdout().lock();
                    let _ = write!(
                        out,
                        "\x1b7\x1b[{};1H\x1b[2K\x1b[7m{}\x1b[0m\x1b8",
                        rows, msg
                    );
                    let _ = out.flush();
                } else {
                    // No terminal size — can't position the overlay safely.
                    // Fall back to stderr with explicit \r\n (the cooked-mode
                    // newline isn't enough in raw mode).
                    let mut err = std::io::stderr().lock();
                    let _ = write!(err, "\r\n{}\r\n", msg);
                    let _ = err.flush();
                }
                self.last_sink_message_time = Some(std::time::Instant::now());
            }
            // In raw mode, stdin goes to the container; no interactive input.
            return Ok(YoloTickOutcome::Continue);
        }

        let keys = prompts::yolo_countdown();
        if should_emit {
            let hints: Vec<String> = keys
                .choices
                .iter()
                .map(|c| format!("[{}] {}", c.key, c.label))
                .collect();
            eprint!(
                "\r\x1b[2K  {}  {}",
                self.countdown_text(remaining.as_secs()),
                hints.join("  ")
            );
            let _ = std::io::stderr().flush();
            self.last_sink_message_time = Some(std::time::Instant::now());
        }

        if self.non_interactive {
            return Ok(self.headless.yolo_tick());
        }

        // The countdown keeps running while it listens: a key pressed since
        // the last tick, read through the same key source as every prompt
        // (Ctrl-C included), with nothing left reading stdin afterwards.
        let pressed = super::helpers::pending_key()?;
        Ok(pressed
            .and_then(|key| keys.answer_for_key(key))
            .or(keys.default_on_dismiss)
            .unwrap_or(YoloTickOutcome::Continue))
    }

    fn yolo_countdown_finished(&mut self, _step_name: &str) {
        self.last_sink_message_time = None;
    }

    fn report_agent_status(
        &mut self,
        _step_name: &str,
        status: Option<&crate::data::program_status::EffectiveStatus>,
    ) {
        if self.is_json_mode() {
            return;
        }
        use crate::data::message::{MessageLevel, UserMessage, UserMessageSink as _};
        if let Some(text) = self.status_gate.line_for(status) {
            let level = match status.map(|s| s.state) {
                Some(crate::data::program_status::ProgramState::Error) => MessageLevel::Error,
                Some(crate::data::program_status::ProgramState::Blocked) => MessageLevel::Warning,
                _ => MessageLevel::Info,
            };
            self.messages.write_message(UserMessage { level, text });
        }
    }

    fn report_step_status(&mut self, _step: &WorkflowStep, status: WorkflowStepStatus) {
        match status {
            WorkflowStepStatus::Succeeded
            | WorkflowStepStatus::Failed { .. }
            | WorkflowStepStatus::Cancelled => {
                // Signal the interactive stdin reader thread to exit before
                // dropping the raw mode guard. Without this, the thread
                // would block in `poll(2)` until the next keystroke and
                // race the next step's reader thread for `/dev/stdin`.
                if let Some(flag) = self.stdin_reader_shutdown.take() {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                // Join the reader thread so the host stdin lock is fully
                // released. Worktree finalize prompts and the workflow
                // summary that follow would otherwise wait up to one poll
                // cycle (~200ms) for the lock — and any keystrokes typed
                // in that window would be sent into the now-dead container
                // channel rather than `read_line`.
                if let Some(handle) = self.stdin_reader_handle.take() {
                    let _ = handle.join();
                }
                // Drop the raw mode guard before any status output is printed,
                // restoring cooked mode for the next step or workflow summary.
                self.raw_mode_guard.take();
                // The container's stdin channel is now stale; clear it so a
                // later workflow-control-board call doesn't try to rebind
                // stdio to a dead container.
                self.container_stdin_tx = None;
            }
            _ => {}
        }
    }

    fn report_step_output(&mut self, _step: &WorkflowStep, _output: StepOutput) {}

    fn confirm_resume(&mut self, mismatch: &ResumeMismatch) -> Result<bool, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.confirm_resume());
        }
        Ok(self.pick_from_prompt(&prompts::confirm_resume(mismatch))?)
    }

    /// A CLI on a TTY can ask; `--headless` cannot, and falls to the
    /// engine's unattended retry path instead.
    fn supports_interactive_recovery(&self) -> bool {
        !self.non_interactive
    }

    fn report_workflow_completed(&mut self, outcome: &WorkflowOutcome) {
        if let Some(recorder) = &self.worker_events {
            recorder.completed(outcome);
        }
        let msg = match outcome {
            WorkflowOutcome::Completed => "workflow completed successfully.",
            WorkflowOutcome::CompletedTeardownFailed => "workflow completed but teardown failed.",
            WorkflowOutcome::Paused => "workflow paused.",
            WorkflowOutcome::Aborted => "workflow aborted.",
            WorkflowOutcome::Cancelled => "workflow cancelled.",
            WorkflowOutcome::Failed {
                last_step,
                exit_code,
            } => {
                eprintln!(
                    "awman: workflow failed at step '{}' (exit {}).",
                    last_step, exit_code
                );
                return;
            }
        };
        eprintln!("awman: {}", msg);
    }

    fn report_workflow_progress(&mut self, steps: &[WorkflowStepProgressInfo]) {
        if steps.is_empty() {
            return;
        }
        let name_w = steps.iter().map(|s| s.name.len()).max().unwrap_or(4).max(4);
        let agent_w = steps
            .iter()
            .map(|s| s.agent.len())
            .max()
            .unwrap_or(5)
            .max(5);
        let model_w = steps
            .iter()
            .map(|s| s.model.as_deref().unwrap_or("default").len())
            .max()
            .unwrap_or(5)
            .max(5);

        let div = format!(
            "  {bar}  {bar2}  {bar3}  {bar4}",
            bar = "─".repeat(2),
            bar2 = "─".repeat(name_w),
            bar3 = "─".repeat(agent_w),
            bar4 = "─".repeat(model_w),
        );
        eprintln!();
        eprintln!(
            "  {:>2}  {:<name_w$}  {:<agent_w$}  {:<model_w$}  Status",
            "#",
            "Step",
            "Agent",
            "Model",
            name_w = name_w,
            agent_w = agent_w,
            model_w = model_w,
        );
        eprintln!("{}", div);
        for (i, step) in steps.iter().enumerate() {
            let model_str = step.model.as_deref().unwrap_or("default");
            let status_str = match &step.status {
                WorkflowStepStatus::Pending => "· Pending".to_string(),
                WorkflowStepStatus::Running => "▶ Running".to_string(),
                WorkflowStepStatus::Succeeded => "✓ Done".to_string(),
                WorkflowStepStatus::Failed { exit_code } => format!("✗ Failed ({})", exit_code),
                WorkflowStepStatus::Cancelled => "○ Cancelled".to_string(),
                WorkflowStepStatus::Skipped => "⊘ Skipped".to_string(),
            };
            eprintln!(
                "  {:>2}  {:<name_w$}  {:<agent_w$}  {:<model_w$}  {}",
                i + 1,
                step.name,
                step.agent,
                model_str,
                status_str,
                name_w = name_w,
                agent_w = agent_w,
                model_w = model_w,
            );
        }
        eprintln!("{}", div);
        eprintln!();
    }

    fn on_phase_step_started(&mut self, kind: PhaseKind, description: &str) {
        eprintln!("awman: {}: {description}", kind.label());
    }

    fn on_phase_step_output(&mut self, _kind: PhaseKind, line: &str) {
        eprintln!("  {line}");
    }

    fn on_phase_step_completed(&mut self, kind: PhaseKind, description: &str) {
        eprintln!("awman: {}: {description} [ok]", kind.label());
    }

    fn on_phase_step_failed(
        &mut self,
        kind: PhaseKind,
        description: &str,
        exit_code: i32,
        stderr: &str,
    ) {
        eprintln!(
            "awman: {}: {description} [failed exit={exit_code}]",
            kind.label()
        );
        if !stderr.is_empty() {
            for line in stderr.lines() {
                eprintln!("  {line}");
            }
        }
    }

    /// Deliberately silent (F-15, decision Q6: delete the banner entirely).
    ///
    /// The trait method survives because the TUI uses it to refill its
    /// container slot when an interactive step takes over the terminal; the
    /// CLI has no slot to refill and prints nothing. The INTERACTIVE-mode box
    /// art that used to live here is gone from every frontend.
    fn report_step_interactive_launch(
        &mut self,
        _step: &WorkflowStep,
        _agent: &str,
        _model: Option<&str>,
    ) {
    }
}

/// The lines printed above the board's choices: its title and step, the
/// failure that opened it, and the focused agent's report.
///
/// Kept separate from the printing so the board's copy — in particular the
/// failure banner (WI-0115 §1) — can be asserted on without a TTY. The caller
/// erases exactly `len()` lines when it rewinds the menu, so every returned
/// string must be one printed line.
fn control_board_heading(board: &WorkflowControlBoardState) -> Vec<String> {
    let mut lines = vec![format!("awman: {}: {}", board.title, board.step_name)];
    lines.extend(board.failure_lines.iter().map(|line| format!("  {line}")));
    lines.extend(board.status_line.iter().map(|line| format!("  {line}")));
    lines
}

/// Ask the step-complete question (when the engine offers a simple advance)
/// and, unless it settled the action, the Workflow Control Board. The action
/// and how many lines were printed.
fn read_board_action(available: &AvailableActions) -> Result<(NextAction, usize), CommandError> {
    let step_name = available.focused_step_label().to_string();
    let mut lines_printed = 0;
    if let Some(advance) = &available.simple_advance {
        let confirm = prompts::workflow_step_confirm(
            advance.completed_step.clone(),
            advance.next_step.clone(),
        );
        eprintln!("awman: {}", confirm.question);
        let (response, lines) = read_workflow_choice(&confirm.choices, &confirm.dismiss_label)?;
        lines_printed += lines + 1;
        if let Some(action) = prompts::step_confirm_action(&response, available) {
            return Ok((action, lines_printed));
        }
    }
    let board = prompts::workflow_control_board(
        &step_name,
        available,
        available
            .reported_status
            .as_ref()
            .map(crate::frontend::program_status_text::status_line),
    );
    let heading = control_board_heading(&board);
    for line in &heading {
        eprintln!("{line}");
    }
    let (response, lines) = read_workflow_choice(&board.choices, &board.dismiss_label)?;
    lines_printed += heading.len() + lines;
    Ok((prompts::board_action(response, available), lines_printed))
}

/// Whether `action` keeps the still-running container, so the CLI rebinds
/// its PTY: Dismiss, Continue (which injects a prompt), and a retry of a
/// failed step, which the engine also waits on in the same container.
fn resumes_container(action: &NextAction) -> bool {
    matches!(
        action,
        NextAction::Dismiss
            | NextAction::ContinueInCurrentContainer { .. }
            | NextAction::RetryFailedStep { .. }
    )
}

/// Whether a failed board read leaves the container running, so its PTY is
/// rebound before the error returns. An interrupt stops the command.
fn rebinds_after(error: &CommandError) -> bool {
    !matches!(error, CommandError::Aborted)
}

/// Show a workflow question's choices under their Layer 2 keys and read
/// one. Unavailable choices are listed with their reasons and cannot be
/// typed. Returns the answer as the dialog response the TUI would send
/// (`Workflow` or `Dismissed`) and the number of lines printed. Shared with
/// the relayed CLI.
pub(super) fn read_workflow_choice(
    choices: &[WorkflowChoiceOption],
    dismiss_label: &str,
) -> Result<(DialogResponse, usize), CommandError> {
    use super::helpers::{read_key_choice, KeyAnswer};
    let mut lines = 0;
    for option in choices.iter().filter(|option| !option.available) {
        match &option.unavailable_reason {
            Some(reason) => eprintln!("  ({} unavailable: {reason})", option.label),
            None => eprintln!("  ({} unavailable)", option.label),
        }
        lines += 1;
    }
    let keys: Vec<(char, String)> = choices
        .iter()
        .filter(|option| option.available)
        .map(|option| (option.choice.key(), option.label.clone()))
        .collect();
    // The keys, the Esc line and the answer line.
    lines += keys.len() + 2;
    let response = match read_key_choice(&keys, dismiss_label, true)? {
        KeyAnswer::Key(key) => workflow_choice_for_key(choices, key)
            .map(DialogResponse::Workflow)
            .unwrap_or(DialogResponse::Dismissed),
        KeyAnswer::Dismissed | KeyAnswer::Eof => DialogResponse::Dismissed,
    };
    Ok((response, lines))
}

/// Erase `n` lines above the current cursor position (stderr).
///
/// Used by the workflow control board to undo its menu output when the
/// user chooses to resume the still-running container — the menu is wiped
/// so the user returns to the agent's last screen state. Writes the
/// CSI sequence `ESC[<n>F` (cursor up `n` lines, column 1) followed by
/// `ESC[J` (clear from cursor to end of screen). No-op for `n == 0`.
fn erase_lines_above(n: usize) {
    if n == 0 {
        return;
    }
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\x1b[{n}F\x1b[J");
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retry waits on the same container, as Dismiss and Continue do, so
    /// the CLI rebinds its PTY; actions that end or replace it do not.
    #[test]
    fn a_retried_step_rebinds_the_container_like_dismiss() {
        assert!(resumes_container(&NextAction::RetryFailedStep {
            step_name: "build".into()
        }));
        assert!(resumes_container(&NextAction::Dismiss));
        assert!(resumes_container(&NextAction::ContinueInCurrentContainer {
            prompt: "go on".into()
        }));
        assert!(!resumes_container(&NextAction::Abort));
    }

    /// A board read that fails for any reason but Ctrl-C leaves the
    /// container running, so its PTY is rebound before the error returns.
    #[test]
    fn a_failed_board_read_rebinds_unless_interrupted() {
        assert!(!rebinds_after(&CommandError::Aborted));
        assert!(rebinds_after(&CommandError::InteractiveInputUnavailable {
            prompt: "Workflow Control".into()
        }));
        assert!(rebinds_after(&CommandError::Other("stdin closed".into())));
    }
}
