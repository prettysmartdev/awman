//! Task run verdict location and compatibility exports.

pub use crate::data::leader_verdict::{
    read_verdict, verdict_path, LeaderVerdict as RunVerdict, VerdictError, VERDICT_FILE_NAME,
};

/// Run directory mount supplied to the leader when scheduling a task.
pub const RUN_DIR_CONTAINER_PATH: &str = "/awman/squad/run";
