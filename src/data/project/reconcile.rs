//! Crash-lease reconciliation evidence and verdict (WI 0118, M3b).
//!
//! Types and one pure decision. Layer 2 (`command::project::lease_reconcile`)
//! gathers the evidence under the lifecycle lock and calls
//! [`super::ProjectLeaseStore::examine_crashed_use`] only for a
//! [`ReconcileVerdict::Clear`]. Contract (see
//! `aspec/architecture/security.md`, "Crash-lease reconciliation"): a marker
//! is removed only when *both* owner absence and runtime absence are proven;
//! every uncertainty keeps it and keeps deletion blocked.
use super::ProjectUseRecord;
use crate::data::project::ProjectErrorCode;
use serde::{Deserialize, Serialize};

/// What is known about the process that wrote a marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerEvidence {
    /// The marker's owner lock could be taken and the recorded session, job
    /// or run is not live in any instance state: the owner is gone.
    ProvenGone,
    /// The owner lock is held, or live instance state still names the owner.
    Live,
    /// Instance state could not be read, or more than one owner could match.
    Ambiguous,
}

/// What the runtime reports for containers labeled with this project and
/// the marker's invocation identity. Obtained only through
/// `AgentRuntimeEngine` capability methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEvidence {
    /// The runtime answered and no matching container or VM exists.
    ProvenAbsent,
    /// At least one matching container or VM exists (running or not removed).
    Present,
    /// The runtime is unreachable, lacks the inspection capability, or
    /// returned an answer that could not be interpreted.
    Unqueryable,
}

/// Why a marker stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileBlocked {
    OwnerLive,
    OwnerAmbiguous,
    RuntimeLive,
    RuntimeUnqueryable,
    /// The marker on disk no longer equals the record that was examined.
    MarkerChanged,
}
impl ReconcileBlocked {
    pub fn code(self) -> ProjectErrorCode {
        match self {
            Self::OwnerLive => ProjectErrorCode::ProjectUseOwnerLive,
            Self::OwnerAmbiguous => ProjectErrorCode::ProjectUseOwnerAmbiguous,
            Self::RuntimeLive => ProjectErrorCode::ProjectUseRuntimeLive,
            Self::RuntimeUnqueryable => ProjectErrorCode::ProjectUseRuntimeUnqueryable,
            Self::MarkerChanged => ProjectErrorCode::ProjectUseMarkerChanged,
        }
    }
}

/// The decision for one marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileVerdict {
    /// Both absences are proven; the exact marker may be removed.
    Clear,
    Keep(ReconcileBlocked),
}

impl ReconcileVerdict {
    /// The only rule: clear on two proofs, keep on anything else. A count,
    /// a label alone or a caller's assertion is not evidence and has no
    /// parameter here.
    pub fn decide(owner: OwnerEvidence, runtime: RuntimeEvidence) -> Self {
        match (owner, runtime) {
            (OwnerEvidence::Live, _) => Self::Keep(ReconcileBlocked::OwnerLive),
            (OwnerEvidence::Ambiguous, _) => Self::Keep(ReconcileBlocked::OwnerAmbiguous),
            (OwnerEvidence::ProvenGone, RuntimeEvidence::Present) => {
                Self::Keep(ReconcileBlocked::RuntimeLive)
            }
            (OwnerEvidence::ProvenGone, RuntimeEvidence::Unqueryable) => {
                Self::Keep(ReconcileBlocked::RuntimeUnqueryable)
            }
            (OwnerEvidence::ProvenGone, RuntimeEvidence::ProvenAbsent) => Self::Clear,
        }
    }
}

/// One marker's outcome, for the report shown to the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledUse {
    pub record: ProjectUseRecord,
    /// `None` = the marker was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<ReconcileBlocked>,
    /// What the owner can do next when it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_hint: Option<String>,
}

/// The result of reconciling one project's markers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    #[serde(default)]
    pub uses: Vec<ReconciledUse>,
}
impl ReconcileReport {
    /// Whether any marker remains, which keeps deletion blocked.
    pub fn has_unreconciled(&self) -> bool {
        self.uses.iter().any(|u| u.blocked.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_clears_only_when_owner_and_runtime_absence_are_both_proven() {
        use OwnerEvidence as O;
        use ReconcileBlocked as B;
        use RuntimeEvidence as R;
        let all = [
            (O::ProvenGone, R::ProvenAbsent, None),
            (O::ProvenGone, R::Present, Some(B::RuntimeLive)),
            (O::ProvenGone, R::Unqueryable, Some(B::RuntimeUnqueryable)),
            (O::Live, R::ProvenAbsent, Some(B::OwnerLive)),
            (O::Live, R::Present, Some(B::OwnerLive)),
            (O::Live, R::Unqueryable, Some(B::OwnerLive)),
            (O::Ambiguous, R::ProvenAbsent, Some(B::OwnerAmbiguous)),
            (O::Ambiguous, R::Present, Some(B::OwnerAmbiguous)),
            (O::Ambiguous, R::Unqueryable, Some(B::OwnerAmbiguous)),
        ];
        for (owner, runtime, blocked) in all {
            let expected = blocked.map_or(ReconcileVerdict::Clear, ReconcileVerdict::Keep);
            assert_eq!(ReconcileVerdict::decide(owner, runtime), expected);
        }
    }

    #[test]
    fn an_empty_report_has_nothing_unreconciled() {
        assert!(!ReconcileReport::default().has_unreconciled());
    }
}
