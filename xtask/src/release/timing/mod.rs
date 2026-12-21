//! Release timing ledger core (WI 0097): versioned events, the single
//! append owner per ledger, read-only loading of current and legacy
//! ledgers, completeness/validity checks, the observed critical path and
//! cohort statistics.
//!
//! The ledger is a measurement record beside release evidence. It never
//! authorizes publication, changes a stop code or retries anything: a
//! release may succeed with TIMING INCOMPLETE. The report command lives in
//! `timing/report.rs` (wired from `release/mod.rs`); this module does not
//! depend on it.
// Public API consumed by the instrumentation and report steps of WI 0097
// (hosted, runtime, seal/publish call sites and `timing/report.rs`).
#![allow(dead_code, unused_imports)]

pub mod critical_path;
pub mod decision;
pub mod ledger;
pub mod legacy;
pub mod lifecycle;
pub mod recorder;
pub mod schema;
pub mod stats;
pub mod validate;

pub use critical_path::{critical_path, CriticalPath, CriticalSegment, DurationValue};
pub use ledger::{load_ledgers, Ledger, LegacyLine};
pub use recorder::{
    import_trace, read_trace, write_trace, HealthFile, LocalTrace, Recorder, RecorderConfig,
    TimingHealth, HEALTH_FILE, INVOCATIONS_DIR, LEDGER_FILE, TRACE_DIR,
};
pub use schema::*;
pub use stats::{
    analyze, cohort_stats, nearest_rank, rollups, sample_report, selection_rollups, summary,
    Analysis, AttemptReport, CohortStats, InvocationReport, SampleReport,
};
pub use validate::{
    expected_path, validate, ExpectedPath, SampleOutcome, ValidatedSample, Validation,
    ValidationOptions,
};

#[cfg(test)]
mod migration_tests;
