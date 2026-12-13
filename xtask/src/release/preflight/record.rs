//! Environment readiness, deliberately separate from exact-candidate evidence.
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const REPORT_SCHEMA: u32 = 1;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Inspect,
    Exercise,
    ExerciseRepair,
    Admission,
}
impl Mode {
    pub fn exercises(self) -> bool {
        self != Self::Inspect
    }
    pub fn repairs(self) -> bool {
        matches!(self, Self::ExerciseRepair | Self::Admission)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRef {
    pub role: String,
    pub destination: Option<String>,
    pub account: Option<String>,
}
impl HostRef {
    pub fn label(&self) -> &str {
        self.destination.as_deref().unwrap_or(&self.role)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum How {
    Inspected,
    Exercised,
    ExercisedCached {
        observed: DateTime<Utc>,
        expires: DateTime<Utc>,
        key_sha256: String,
    },
    NotExercised {
        reason: String,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckOutcome {
    Passed,
    Blocked,
    Failed,
    Interrupted,
    Skipped,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ownership {
    pub intent: String,
    pub resources: Vec<String>,
    pub pids: Vec<u32>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Cleanup {
    NotNeeded,
    Verified,
    Unverified { detail: String },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepairRecord {
    pub action: String,
    pub attempted: bool,
    pub refused: Option<String>,
    pub result: String,
    pub evidence: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub schema: u32,
    pub id: String,
    pub host: HostRef,
    pub identity: BTreeMap<String, String>,
    pub how: How,
    pub deadline_seconds: u64,
    pub cleanup_deadline_seconds: u64,
    pub started: DateTime<Utc>,
    pub elapsed_ms: u64,
    pub outcome: CheckOutcome,
    pub code: Option<String>,
    pub original_error: Option<String>,
    pub repair: Option<RepairRecord>,
    pub ownership: Option<Ownership>,
    pub cleanup: Cleanup,
    pub proves: String,
    pub does_not_prove: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub schema: u32,
    pub mode: Mode,
    pub version: String,
    pub commit: String,
    pub plan_sha256: String,
    pub selection_sha256: String,
    pub linux_host: Option<String>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub checks: Vec<CheckRecord>,
}
/// Never retain an environment dump, credentials, or terminal controls.
pub fn safe(value: &str) -> String {
    let value = super::super::progress::safe(value);
    let lower = value.to_ascii_lowercase();
    if ["token", "secret", "password", "credential", "key"]
        .iter()
        .any(|s| lower.contains(s))
    {
        "[redacted]".into()
    } else {
        value
    }
}
impl PreflightReport {
    pub fn summary(&self) -> String {
        let inspected = self
            .checks
            .iter()
            .filter(|c| c.how == How::Inspected)
            .count();
        let exercised = self
            .checks
            .iter()
            .filter(|c| matches!(c.how, How::Exercised | How::ExercisedCached { .. }))
            .count();
        let missing = self
            .checks
            .iter()
            .filter(|c| matches!(c.how, How::NotExercised { .. }))
            .count();
        format!("release-doctor: {inspected} inspected, {exercised} exercised, {missing} NOT EXERCISED (run with EXERCISE=1)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostics_remove_controls_and_secret_bearing_identity_values() {
        for value in [
            "password=oops",
            "credential",
            "GH_TOKEN",
            "private key",
            "secret",
        ] {
            assert_eq!(safe(value), "[redacted]");
        }
        assert!(!safe("ok\x1b[2J\nnext").contains('\x1b'));
        assert!(Mode::Admission.exercises() && Mode::Admission.repairs());
        assert!(!Mode::Inspect.exercises() && !Mode::Exercise.repairs());
    }
}
