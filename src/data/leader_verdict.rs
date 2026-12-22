//! The run-scoped leader decision file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The verdict file's name inside the run directory.
pub const VERDICT_FILE_NAME: &str = "verdict.json";

/// The leader's verdict for one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderVerdict {
    /// Whether the task's triggering condition was met on this run.
    #[serde(rename = "triggered")]
    pub proceed: bool,
    /// An optional short explanation, logged by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Why a run's verdict could not be read.
#[derive(Debug)]
pub enum VerdictError {
    /// The leader never wrote one: it ignored the protocol, crashed before
    /// writing, or its container was killed.
    Missing(PathBuf),
    /// A file exists but is not a verdict this build understands.
    Unparseable { path: PathBuf, reason: String },
}

impl std::fmt::Display for VerdictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(path) => write!(
                f,
                "the leader agent wrote no verdict file at {}: an evaluation that does not \
                 report a verdict is a failed run, not an unmet task",
                path.display()
            ),
            Self::Unparseable { path, reason } => write!(
                f,
                "the leader agent's verdict file at {} could not be read: {reason}",
                path.display()
            ),
        }
    }
}

/// The verdict file's host path for one run directory.
pub fn verdict_path(run_log_dir: &Path) -> PathBuf {
    run_log_dir.join(VERDICT_FILE_NAME)
}

impl LeaderVerdict {
    /// Read the verdict the leader wrote into `run_dir`.
    ///
    /// Deliberately has no "absent means not triggered" fallback: a missing
    /// or malformed verdict returns an error, which the evaluator maps to a
    /// failed run so the task backs off and alerts like any other evaluation
    /// failure, rather than going silent forever.
    pub fn read_from(run_dir: &Path) -> Result<Self, VerdictError> {
        read_verdict(run_dir)
    }
}

/// Free-function form of [`LeaderVerdict::read_from`], kept for the call sites
/// that already name it.
pub fn read_verdict(run_log_dir: &Path) -> Result<LeaderVerdict, VerdictError> {
    read_verdict_file(&verdict_path(run_log_dir))
}

/// Read the verdict at the exact path provided by the run owner.
pub fn read_verdict_file(path: &Path) -> Result<LeaderVerdict, VerdictError> {
    let path = path.to_path_buf();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(VerdictError::Missing(path));
        }
        Err(error) => {
            return Err(VerdictError::Unparseable {
                path,
                reason: error.to_string(),
            });
        }
    };
    serde_json::from_str(&raw).map_err(|error| VerdictError::Unparseable {
        path,
        reason: error.to_string(),
    })
}
