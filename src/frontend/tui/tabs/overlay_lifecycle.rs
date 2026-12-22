//! Container overlay teardown and command-completion polling: surfacing
//! output from fast-failing launches, closing the overlay (with the
//! post-exit summary bar), and reacting to container/command exit.

use super::*;

impl Tab {
    /// Push the container's terminal contents to the status log when the
    /// overlay never got a frame on screen (the agent exited within one
    /// event-loop tick of producing its first output). Without this, a
    /// fast-failing launch's error output is parsed into the vt100 grid and
    /// then discarded before the user ever sees it.
    fn surface_unseen_container_output(&mut self) {
        if self.container_rendered {
            return;
        }
        let Some(slot) = self.focused_slot() else {
            return;
        };
        let contents = slot.vt100_parser.screen().contents();
        let lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() {
            return;
        }
        if let Ok(mut log) = self.shared.status_log.lock() {
            log.push(crate::frontend::tui::user_message::StatusLogEntry {
                level: crate::data::message::MessageLevel::Warning,
                text: "Agent exited before its output could be displayed; captured output:"
                    .to_string(),
            });
            for line in lines {
                log.push(crate::frontend::tui::user_message::StatusLogEntry {
                    level: crate::data::message::MessageLevel::Info,
                    text: format!("  {line}"),
                });
            }
        }
    }

    /// Tear down the container overlay state. Called when a containerized
    /// command finishes (exit, error, or task drop). Captures
    /// `LastContainerSummary` from the focused slot's `ContainerInfo` so the
    /// post-exit summary bar can show averaged stats and the exit code. The
    /// slot itself is left in place — mid-workflow closes reuse its info for
    /// the next step's stats polling and title; `poll_command_completion`
    /// clears the slots when the whole command is over.
    pub(super) fn close_container_overlay(&mut self, exit_code: i32) {
        self.surface_unseen_container_output();
        if self.container_window_state != ContainerWindowState::Hidden {
            let focused = self
                .focused_slot()
                .and_then(|s| Some((s.container_info.as_ref()?, &s.launch.facts.subject)));
            if let Some((info, subject)) = focused {
                let elapsed = info.start_time.elapsed().as_secs();
                let (avg_cpu, avg_memory) = if info.stats_history.is_empty() {
                    ("n/a".to_string(), "n/a".to_string())
                } else {
                    let count = info.stats_history.len() as f64;
                    let cpu_avg: f64 =
                        info.stats_history.iter().map(|(c, _)| c).sum::<f64>() / count;
                    let mem_avg: f64 =
                        info.stats_history.iter().map(|(_, m)| m).sum::<f64>() / count;
                    (format!("{:.1}%", cpu_avg), format!("{:.0}MiB", mem_avg))
                };
                self.last_container_summary = Some(LastContainerSummary {
                    // The finished launch's own subject, worded as its live
                    // frame worded it.
                    agent_display_name: crate::frontend::tui::frame_presenter::subject_label(
                        subject,
                    )
                    .to_string(),
                    container_name: info.container_name.clone(),
                    avg_cpu,
                    avg_memory,
                    total_time: format_duration(elapsed),
                    exit_code,
                });
            }
        }
        self.container_window_state = ContainerWindowState::Hidden;
        self.container_inner_area = None;
        self.mouse_selection = None;
        self.container_scroll_offset = 0;
        for slot in &mut self.container_slots {
            slot.agent_alt_screen = false;
            slot.agent_alternate_scroll = false;
        }
        self.stuck = false;
        for slot in &mut self.container_slots {
            slot.stuck_rx = None;
            slot.set_program_status(None);
            slot.stuck = false;
        }
    }

    /// Check if the command task has completed; update execution phase.
    ///
    /// Closes the container overlay on completion so the user regains full
    /// keyboard control without having to manually cycle Ctrl+M.
    pub fn poll_command_completion(&mut self) {
        let mut completed = false;
        if let Some(ref rx) = self.command_result_rx {
            match rx.try_recv() {
                Ok(Ok(outcome)) => {
                    completed = true;
                    let cmd_name = self.execution_phase.command_name().to_string();
                    // One exit-code policy, and it is Layer 2's
                    // (`CommandOutcome::exit_code`, F-42). The TUI used to
                    // match two variants itself and report 0 for everything
                    // else, so a failed `exec workflow` read as "completed
                    // successfully" in the status log (F-22).
                    let exit_code = outcome.exit_code();
                    if let Ok(mut log) = self.shared.status_log.lock() {
                        if exit_code == 0 {
                            log.push(crate::frontend::tui::user_message::StatusLogEntry {
                                level: crate::data::message::MessageLevel::Success,
                                text: format!("Command '{}' completed successfully.", cmd_name),
                            });
                        } else {
                            log.push(crate::frontend::tui::user_message::StatusLogEntry {
                                level: crate::data::message::MessageLevel::Error,
                                text: format!(
                                    "Command '{}' finished: agent exited with code {}.",
                                    cmd_name, exit_code
                                ),
                            });
                        }
                    }
                    self.record_terminal_phase(ExecutionPhase::Done {
                        command: cmd_name,
                        exit_code,
                    });
                    self.close_container_overlay(exit_code);
                    // The command is over — drop every slot (and any dormant
                    // backbone) so the tab returns to the no-container state.
                    self.clear_container_slots();
                }
                Ok(Err(err)) => {
                    completed = true;
                    let cmd_name = self.execution_phase.command_name().to_string();
                    let err_msg = format!("{err}");
                    if let Ok(mut log) = self.shared.status_log.lock() {
                        log.push(crate::frontend::tui::user_message::StatusLogEntry {
                            level: crate::data::message::MessageLevel::Error,
                            text: format!("Command '{}' failed: {}", cmd_name, err_msg),
                        });
                    }
                    self.record_terminal_phase(ExecutionPhase::Error {
                        command: cmd_name,
                        message: err_msg,
                    });
                    self.close_container_overlay(-1);
                    self.clear_container_slots();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Still running — nothing to do.
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    completed = true;
                    // Command task dropped without sending a result — in
                    // practice this means the task panicked. The panic hook
                    // records the backtrace; point the user at it.
                    //
                    // Presentation only: the status-log line and this tab's
                    // own `execution_phase`, so the frame being drawn is
                    // right. The *session* is written by `Dispatch`'s
                    // `UnfinishedCommandGuard`, which runs as the panicking
                    // command unwinds (decision Q3, F-22).
                    let cmd_name = self.execution_phase.command_name().to_string();
                    let err_msg = match crate::frontend::tui::event_loop::panic_log() {
                        Some(log) => format!(
                            "command task ended unexpectedly (likely a panic — see {})",
                            log.path().display()
                        ),
                        None => "command task ended unexpectedly (likely a panic)".to_string(),
                    };
                    if let Ok(mut log) = self.shared.status_log.lock() {
                        log.push(crate::frontend::tui::user_message::StatusLogEntry {
                            level: crate::data::message::MessageLevel::Error,
                            text: format!("Command '{}' failed: {}", cmd_name, err_msg),
                        });
                    }
                    self.record_terminal_phase(ExecutionPhase::Error {
                        command: cmd_name,
                        message: err_msg,
                    });
                    self.close_container_overlay(-1);
                    self.clear_container_slots();
                }
            }
        }
        if completed {
            self.command_result_rx = None;
            // The receiver and the view are replaced together on submit.
            // An old command owns neither this receiver nor a newer generation.
            let view = self
                .squad
                .as_mut()
                .and_then(|state| state.attach_view.take());
            if let Some(view) = view {
                self.squad
                    .as_ref()
                    .unwrap()
                    .attach_session
                    .end_if_current(view.generation);
                let phase = self.execution_phase.clone();
                let status = self
                    .shared
                    .attach_status
                    .lock()
                    .ok()
                    .and_then(|s| s.clone())
                    .or_else(|| {
                        self.shared
                            .status_log
                            .lock()
                            .ok()?
                            .iter()
                            .rev()
                            .find(|line| line.level == crate::data::message::MessageLevel::Info)
                            .map(|line| crate::data::message::UserMessage {
                                level: line.level,
                                text: line.text.clone(),
                            })
                    });
                self.end_attach_session();
                self.execution_phase = phase;
                if let Ok(mut message) = self.shared.attach_status.lock() {
                    *message = status;
                }
            }
        }
    }
}
