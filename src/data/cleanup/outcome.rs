//! What happened to each plan entry, and the totals.
//!
//! A [`CleanupReport`] starts as the preview (every candidate in its
//! proposed state) and is updated in place as removals finish, so the
//! preview and the final result are the same record at two moments. It is
//! the additive payload carried by the existing `clean` command outcome:
//! every field defaults, and an older peer that ignores it still has the
//! `deleted` / `errors` counts it already understands.

use serde::{Deserialize, Serialize};

use crate::data::cleanup::plan::{
    ByteEstimate, ByteTotals, CandidateId, CleanupCandidate, CleanupCategory, CleanupPlan,
    CleanupStore, Disposition, Retention, StoreStatus,
};

/// The state of one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupState {
    /// Proposed for removal; nothing has been done yet.
    Eligible,
    /// Kept, at preview or because it changed or became active afterwards.
    Retained,
    /// Could not be inspected; skipped.
    Unavailable,
    /// Removal was attempted and failed.
    Failed,
    /// Gone before removal reached it. Not a deletion.
    AlreadyAbsent,
    Deleted,
    #[serde(other)]
    Unknown,
}

/// What a single `remove_by_identity` call reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalOutcome {
    /// The reviewed identity was removed. `reclaimed` replaces the estimate
    /// when the store measured what it freed.
    Deleted { reclaimed: Option<ByteEstimate> },
    /// It no longer exists.
    AlreadyAbsent,
    /// Revalidation under the lock found it changed, active, referenced or
    /// unverifiable. Nothing was removed.
    Retained(Retention),
    /// Removal was attempted and failed.
    Failed { error: String },
}

/// One line of the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupItemResult {
    pub id: CandidateId,
    pub category: CleanupCategory,
    pub store: CleanupStore,
    pub label: String,
    pub state: CleanupState,
    /// Why it was retained, skipped or failed. Empty for eligible/deleted.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub bytes: ByteEstimate,
}

impl CleanupItemResult {
    fn preview(candidate: &CleanupCandidate) -> Self {
        let (state, reason) = match &candidate.disposition {
            Disposition::Eligible => (CleanupState::Eligible, String::new()),
            Disposition::Retained { reason } => (CleanupState::Retained, reason.detail.clone()),
            Disposition::Unavailable { reason } => (CleanupState::Unavailable, reason.clone()),
        };
        Self {
            id: candidate.id.clone(),
            category: candidate.category,
            store: candidate.store.clone(),
            label: candidate.label.clone(),
            state,
            reason,
            bytes: candidate.bytes.clone(),
        }
    }
}

/// Counts over a report. `skipped` counts unavailable entries plus skipped
/// stores and unsupported categories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupTotals {
    #[serde(default)]
    pub eligible: usize,
    #[serde(default)]
    pub deleted: usize,
    #[serde(default)]
    pub already_absent: usize,
    #[serde(default)]
    pub retained: usize,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub failed: usize,
    /// Deduplicated bytes of eligible entries (what the preview offers).
    #[serde(default)]
    pub eligible_bytes: ByteTotals,
    /// Deduplicated bytes of deleted entries.
    #[serde(default)]
    pub deleted_bytes: ByteTotals,
    /// Deduplicated bytes of retained entries.
    #[serde(default)]
    pub retained_bytes: ByteTotals,
}

/// The preview and, later, the result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    #[serde(default)]
    pub items: Vec<CleanupItemResult>,
    #[serde(default)]
    pub stores: Vec<StoreStatus>,
}

impl CleanupReport {
    /// The preview of `plan`: one item per candidate in its proposed state.
    pub fn preview(plan: &CleanupPlan) -> Self {
        Self {
            items: plan
                .candidates
                .iter()
                .map(CleanupItemResult::preview)
                .collect(),
            stores: plan.stores.clone(),
        }
    }

    /// Record what removal did to the entry `id`. Only an entry still
    /// `Eligible` changes: a result is recorded once, so a second report for
    /// the same entry (two runs, a retry) can never add a deletion credit.
    /// Returns whether the entry was updated.
    pub fn record(&mut self, id: &CandidateId, outcome: RemovalOutcome) -> bool {
        let Some(item) = self
            .items
            .iter_mut()
            .find(|item| &item.id == id && item.state == CleanupState::Eligible)
        else {
            return false;
        };
        match outcome {
            RemovalOutcome::Deleted { reclaimed } => {
                item.state = CleanupState::Deleted;
                if let Some(reclaimed) = reclaimed {
                    // Keep the dedup key: it still identifies shared storage.
                    item.bytes = ByteEstimate {
                        dedup_key: reclaimed.dedup_key.or(item.bytes.dedup_key.take()),
                        ..reclaimed
                    };
                }
            }
            RemovalOutcome::AlreadyAbsent => {
                item.state = CleanupState::AlreadyAbsent;
                item.reason = "already absent".into();
            }
            RemovalOutcome::Retained(retention) => {
                item.state = CleanupState::Retained;
                item.reason = retention.detail;
            }
            RemovalOutcome::Failed { error } => {
                item.state = CleanupState::Failed;
                item.reason = error;
            }
        }
        true
    }

    /// Mark every entry still eligible as retained (the user declined, the
    /// command was cancelled before reaching it).
    pub fn retain_remaining(&mut self, reason: &str) {
        for item in &mut self.items {
            if item.state == CleanupState::Eligible {
                item.state = CleanupState::Retained;
                item.reason = reason.to_string();
            }
        }
    }

    fn count(&self, state: CleanupState) -> usize {
        self.items.iter().filter(|i| i.state == state).count()
    }

    fn bytes(&self, state: CleanupState) -> ByteTotals {
        ByteTotals::of(
            self.items
                .iter()
                .filter(|i| i.state == state)
                .map(|i| (&i.store, &i.bytes)),
        )
    }

    pub fn totals(&self) -> CleanupTotals {
        CleanupTotals {
            eligible: self.count(CleanupState::Eligible),
            deleted: self.count(CleanupState::Deleted),
            already_absent: self.count(CleanupState::AlreadyAbsent),
            retained: self.count(CleanupState::Retained),
            skipped: self.count(CleanupState::Unavailable)
                + self.count(CleanupState::Unknown)
                + self.stores.iter().filter(|s| s.is_skipped()).count(),
            failed: self.count(CleanupState::Failed),
            eligible_bytes: self.bytes(CleanupState::Eligible),
            deleted_bytes: self.bytes(CleanupState::Deleted),
            retained_bytes: self.bytes(CleanupState::Retained),
        }
    }

    /// Whether any attempted deletion failed: the only condition that makes
    /// `clean` exit 1. Retained, skipped and already-absent entries do not.
    pub fn has_failures(&self) -> bool {
        self.count(CleanupState::Failed) > 0
    }

    /// Whether nothing is proposed for removal.
    pub fn nothing_eligible(&self) -> bool {
        self.count(CleanupState::Eligible) == 0
    }
}
