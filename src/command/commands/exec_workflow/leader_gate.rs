//! Optional first-attempt verdict policy for a dynamic leader.

use super::dynamic::LeaderDriveOutcome;
use super::*;
use crate::data::leader_verdict::{read_verdict_file, LeaderVerdict, VerdictError};

#[derive(Debug, Clone)]
pub struct LeaderVerdictGate {
    pub verdict_file: PathBuf,
    /// Refuse a positive decision before loading or admitting its workflow.
    pub proceed_refusal: Option<String>,
}

pub const LEADER_IDLE_KILL_REASON: &str =
    "leader idle: killed by the yolo countdown before writing a verdict";

impl LeaderVerdictGate {
    pub(super) fn reset(&self) -> Result<(), CommandError> {
        match std::fs::remove_file(&self.verdict_file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CommandError::LeaderVerdictInvalid {
                reason: format!("cannot reset verdict for leader restart: {error}"),
            }),
        }
    }

    pub(super) fn evaluate(
        &self,
        drive: &LeaderDriveOutcome,
    ) -> Result<LeaderVerdict, CommandError> {
        if let LeaderDriveOutcome::Exited(code) = drive {
            if *code != 0 {
                return Err(CommandError::DynamicLeaderExited { code: *code });
            }
        }
        let verdict = match read_verdict_file(&self.verdict_file) {
            Ok(verdict) => verdict,
            Err(VerdictError::Missing(_)) if *drive == LeaderDriveOutcome::Advanced => {
                LeaderVerdict {
                    proceed: false,
                    reason: Some(LEADER_IDLE_KILL_REASON.to_owned()),
                }
            }
            Err(error) => {
                return Err(CommandError::LeaderVerdictInvalid {
                    reason: error.to_string(),
                });
            }
        };
        Ok(verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(id: &'static str) -> (awman_test_support::TestSandbox, LeaderVerdictGate) {
        let s =
            awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(id));
        let gate = LeaderVerdictGate {
            verdict_file: s.work().join("verdict.json"),
            proceed_refusal: None,
        };
        (s, gate)
    }

    #[test]
    fn a_missing_or_unreadable_verdict_fails_unless_the_countdown_advanced() {
        let (s, gate) = gate("command::commands::exec_workflow::leader_gate::tests::a_missing_or_unreadable_verdict_fails_unless_the_countdown_advanced");
        // The leader exited cleanly without writing a verdict: a failed run.
        assert!(matches!(
            gate.evaluate(&LeaderDriveOutcome::Exited(0)),
            Err(CommandError::LeaderVerdictInvalid { .. })
        ));
        // An explicit board advance never manufactures a verdict.
        assert!(matches!(
            gate.evaluate(&LeaderDriveOutcome::AdvancedByUser),
            Err(CommandError::LeaderVerdictInvalid { .. })
        ));
        // An idle leader the countdown advanced is a negative decision.
        let idle = gate.evaluate(&LeaderDriveOutcome::Advanced).unwrap();
        assert!(!idle.proceed);
        assert_eq!(idle.reason.as_deref(), Some(LEADER_IDLE_KILL_REASON));
        // A malformed file fails even after a countdown advance.
        std::fs::write(&gate.verdict_file, b"{not json").unwrap();
        assert!(matches!(
            gate.evaluate(&LeaderDriveOutcome::Advanced),
            Err(CommandError::LeaderVerdictInvalid { .. })
        ));
        s.finish();
    }

    #[test]
    fn a_failed_leader_exit_wins_over_a_written_verdict_and_reset_clears_it() {
        let (s, gate) =
            gate("command::commands::exec_workflow::leader_gate::tests::a_failed_leader_exit_wins_over_a_written_verdict_and_reset_clears_it");
        std::fs::write(&gate.verdict_file, br#"{"triggered":true,"reason":"r"}"#).unwrap();
        assert!(matches!(
            gate.evaluate(&LeaderDriveOutcome::Exited(3)),
            Err(CommandError::DynamicLeaderExited { code: 3 })
        ));
        let verdict = gate.evaluate(&LeaderDriveOutcome::Exited(0)).unwrap();
        assert!(verdict.proceed);
        assert_eq!(verdict.reason.as_deref(), Some("r"));
        gate.reset().unwrap();
        assert!(!gate.verdict_file.exists());
        // Resetting an absent file is not an error.
        gate.reset().unwrap();
        s.finish();
    }
}
