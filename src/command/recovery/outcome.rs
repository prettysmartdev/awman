//! What becomes of a command that was running when awman stopped.
use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::data::{command_status::OnRestart, fs::api_db::CommandRecord};

/// `commands.worker_id` of a command whose owner holds a work server's lease
/// or runs in the foreground.
pub(super) const PULLED: &str = "pull";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartOutcome {
    /// `cancelled`: that was asked for before awman stopped.
    Cancelled,
    /// `cancelled` with `daemon_restarted`: whoever holds the lease starts a
    /// new command.
    Ended,
    /// `error` with `execution_lost`.
    Lost,
    /// Queued again.
    Requeued,
}

impl RestartOutcome {
    /// The outcome of `command`, which has no recorded completion. A started
    /// automation run is finalized from its own records before this.
    pub(super) fn of(command: &CommandRecord, cancel_requested: bool) -> Self {
        if cancel_requested {
            Self::Cancelled
        } else if is_automation(command) {
            Self::Lost
        } else if command.lease_epoch.is_some() || command.worker_id.as_deref() == Some(PULLED) {
            Self::Ended
        } else {
            match command.on_restart.unwrap_or_else(|| default_for(command)) {
                OnRestart::Rerun => Self::Requeued,
                OnRestart::End => Self::Lost,
            }
        }
    }
}

/// A prompt has no saved progress, so running it again repeats what its agent
/// already did.
fn default_for(command: &CommandRecord) -> OnRestart {
    match canonical_path(command).as_slice() {
        ["exec", "prompt"] | ["chat"] => OnRestart::End,
        _ => OnRestart::Rerun,
    }
}

fn is_automation(command: &CommandRecord) -> bool {
    command.automation.is_some()
        || command
            .decode_args()
            .ok()
            .and_then(|args| {
                CommandCatalogue::get()
                    .parse_raw_args(&canonical_path(command), &args)
                    .ok()
            })
            .is_some_and(|args| args.automation_mode().is_some())
}

fn canonical_path(command: &CommandRecord) -> Vec<&'static str> {
    let path: Vec<&str> = command.subcommand.split_whitespace().collect();
    CommandCatalogue::get().canonical_path(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::command_status::CommandStatus;

    fn command(subcommand: &str) -> CommandRecord {
        CommandRecord {
            automation: None,
            listener_name: None,
            allow_remote_input: false,
            listener: "local".into(),
            trace_parent: None,
            id: "cmd_1".into(),
            session_id: "ses_1".into(),
            subcommand: subcommand.into(),
            args: "[]".into(),
            status: CommandStatus::Running,
            exit_code: None,
            started_at: None,
            finished_at: None,
            log_path: String::new(),
            worker_id: Some("worker-1".into()),
            queued_at: None,
            result: None,
            attempt: 1,
            on_restart: None,
            lease_epoch: None,
            cleanup_pending: false,
        }
    }

    #[test]
    fn a_requested_cancel_comes_before_everything_else() {
        for command in [
            command("exec prompt"),
            CommandRecord {
                lease_epoch: Some(3),
                on_restart: Some(OnRestart::Rerun),
                ..command("exec workflow")
            },
        ] {
            assert_eq!(
                RestartOutcome::of(&command, true),
                RestartOutcome::Cancelled
            );
        }
    }

    #[test]
    fn an_automation_run_is_never_started_again() {
        for on_restart in [None, Some(OnRestart::Rerun), Some(OnRestart::End)] {
            let command = CommandRecord {
                args: r#"["--settings-profile","p","--automation","hello"]"#.into(),
                on_restart,
                ..command("exec prompt")
            };
            assert_eq!(RestartOutcome::of(&command, false), RestartOutcome::Lost);
        }
    }

    #[test]
    fn a_command_under_a_lease_ends() {
        for on_restart in [None, Some(OnRestart::Rerun), Some(OnRestart::End)] {
            for command in [
                CommandRecord {
                    lease_epoch: Some(0),
                    on_restart,
                    ..command("exec workflow")
                },
                CommandRecord {
                    worker_id: Some(PULLED.into()),
                    on_restart,
                    ..command("exec workflow")
                },
            ] {
                assert_eq!(RestartOutcome::of(&command, false), RestartOutcome::Ended);
            }
        }
    }

    #[test]
    fn without_a_choice_only_a_prompt_or_a_chat_ends() {
        for (subcommand, expected) in [
            ("exec prompt", RestartOutcome::Lost),
            ("chat", RestartOutcome::Lost),
            ("exec workflow", RestartOutcome::Requeued),
            ("ready", RestartOutcome::Requeued),
        ] {
            assert_eq!(
                RestartOutcome::of(&command(subcommand), false),
                expected,
                "{subcommand}"
            );
        }
    }

    #[test]
    fn on_restart_decides_for_every_kind_without_a_lease() {
        for subcommand in ["exec prompt", "chat", "exec workflow"] {
            for (on_restart, expected) in [
                (OnRestart::Rerun, RestartOutcome::Requeued),
                (OnRestart::End, RestartOutcome::Lost),
            ] {
                let command = CommandRecord {
                    on_restart: Some(on_restart),
                    ..command(subcommand)
                };
                assert_eq!(RestartOutcome::of(&command, false), expected);
            }
        }
    }
}
