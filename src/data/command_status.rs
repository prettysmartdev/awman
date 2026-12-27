//! The lifecycle of one API command row (`commands.status`).
//!
//! The column stays free text; `SqliteSessionStore` converts at its boundary,
//! so records and mutations carry this enum and an unknown stored value is a
//! read error rather than a state nothing matches.

use crate::data::execution_event::CommandStatusKind;
use crate::data::fs::api_db::{failure_codes, failure_stages, CommandFailure};

/// Exit code recorded on a `cancelled` row: the SIGINT convention, the same
/// code `CommandError::Aborted` maps to.
pub const CANCELLED_EXIT_CODE: i32 = 130;

/// Why a command was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CancelReason {
    /// Someone asked for it.
    Requested,
    /// The owner of its session did not renew its lease.
    LeaseExpired,
    /// Another owner took its session over.
    LeaseLost,
    /// The owner of its session gave its lease back.
    LeaseReleased,
}

impl CancelReason {
    /// The spelling in `command_cancellations.reason` and in `failure.code`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => failure_codes::CANCELLED,
            Self::LeaseExpired => failure_codes::LEASE_EXPIRED,
            Self::LeaseLost => failure_codes::LEASE_LOST,
            Self::LeaseReleased => failure_codes::LEASE_RELEASED,
        }
    }

    pub fn parse(value: &str) -> Self {
        [Self::LeaseExpired, Self::LeaseLost, Self::LeaseReleased]
            .into_iter()
            .find(|reason| reason.as_str() == value)
            .unwrap_or(Self::Requested)
    }

    /// Whether the owner lease of the command's session ended.
    pub fn is_lease_end(self) -> bool {
        self != Self::Requested
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Requested => "cancelled",
            Self::LeaseExpired => "the owner of the session did not renew its lease in time",
            Self::LeaseLost => "another owner has taken the session over",
            Self::LeaseReleased => "the owner of the session released its lease",
        }
    }

    pub fn failure(self, stage: &str) -> CommandFailure {
        CommandFailure {
            stage: stage.into(),
            code: self.as_str().into(),
            message: self.message().into(),
            step: None,
            details: None,
        }
    }
}

/// An accepted cancel of a running command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    /// RFC 3339.
    pub requested_at: String,
    pub reason: CancelReason,
}

/// The `result` JSON of a `cancelled` row: `{"exit_code":130,"error":"cancelled"}`,
/// plus `"cancelled_at"` when the command was cancelled while running, and
/// `"failure"` when a lease ended it.
pub fn cancelled_result_json(cancelled_at: Option<&str>, reason: CancelReason) -> String {
    let mut result = serde_json::json!({
        "exit_code": CANCELLED_EXIT_CODE,
        "error": reason.message(),
    });
    if reason.is_lease_end() {
        let stage = match cancelled_at {
            Some(_) => failure_stages::STEP,
            None => failure_stages::PREFLIGHT,
        };
        result["failure"] = serde_json::json!(reason.failure(stage));
    }
    if let Some(at) = cancelled_at {
        result["cancelled_at"] = serde_json::Value::String(at.to_string());
    }
    result.to_string()
}

/// A command's terminal outcome, written to its `completion.json` sidecar
/// before the row. A restart finalizes a `running` row from this record instead
/// of running the command's side effects again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandCompletion {
    /// `CommandRecord.attempt` at completion. A sidecar from another attempt
    /// says nothing about the current one.
    pub attempt: u32,
    pub status: CommandStatus,
    pub exit_code: i32,
    /// Exactly what `commands.result` receives.
    pub result_json: String,
    /// RFC 3339.
    pub finished_at: String,
}

/// What happens to a command that was running when awman stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnRestart {
    /// It is queued again.
    Rerun,
    /// It ends, and is never started again.
    End,
}

impl OnRestart {
    /// The spelling in the API and in `commands.on_restart`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rerun => "rerun",
            Self::End => "end",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Rerun, Self::End]
            .into_iter()
            .find(|choice| choice.as_str() == value)
    }
}

/// The lifecycle of one API command row (`commands.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    /// Enqueued, waiting for a worker and for its session to be ready.
    Queued,
    /// Legacy spelling of `Queued` from pre-0079 databases; never written.
    Pending,
    /// Claimed by a worker. A cancel request leaves the row `running` until
    /// the worker finalises it.
    Running,
    /// Finished with exit 0.
    Done,
    /// Finished non-zero, failed to start, push failed, or its session setup
    /// failed.
    Error,
    /// Cancelled while queued, while running, or during session setup.
    Cancelled,
}

impl CommandStatus {
    pub const ALL: &'static [CommandStatus] = &[
        CommandStatus::Queued,
        CommandStatus::Pending,
        CommandStatus::Running,
        CommandStatus::Done,
        CommandStatus::Error,
        CommandStatus::Cancelled,
    ];

    pub const TERMINAL: &'static [CommandStatus] = &[
        CommandStatus::Done,
        CommandStatus::Error,
        CommandStatus::Cancelled,
    ];

    /// The wire spelling stored in `commands.status`.
    pub fn as_str(self) -> &'static str {
        match self {
            CommandStatus::Queued => "queued",
            CommandStatus::Pending => "pending",
            CommandStatus::Running => "running",
            CommandStatus::Done => "done",
            CommandStatus::Error => "error",
            CommandStatus::Cancelled => "cancelled",
        }
    }

    /// Exact, lower-case match on the wire spelling.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.as_str() == s)
    }

    pub fn is_terminal(self) -> bool {
        Self::TERMINAL.contains(&self)
    }

    /// Whether a worker may claim a row in this status.
    pub fn is_claimable(self) -> bool {
        matches!(self, CommandStatus::Queued | CommandStatus::Pending)
    }

    /// The status with the legacy `Pending` spelling folded into `Queued`.
    pub fn canonical(self) -> Self {
        match self {
            CommandStatus::Pending => CommandStatus::Queued,
            status => status,
        }
    }

    /// The wire event status of a terminal row. A row never holds the
    /// `paused`/`aborted` refinements; `CommandResult::outcome` carries those.
    pub fn terminal_wire_kind(self) -> Option<CommandStatusKind> {
        match self {
            CommandStatus::Done => Some(CommandStatusKind::Done),
            CommandStatus::Error => Some(CommandStatusKind::Error),
            CommandStatus::Cancelled => Some(CommandStatusKind::Cancelled),
            CommandStatus::Queued | CommandStatus::Pending | CommandStatus::Running => None,
        }
    }
}

impl std::str::FromStr for CommandStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown command status: {s}"))
    }
}

impl std::fmt::Display for CommandStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
