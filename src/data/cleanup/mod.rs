//! Typed records for `awman clean` (Layer 0).
//!
//! Three groups of plain data, shared by every layer above:
//!
//! - [`plan`]: what discovery proposes. A [`CleanupCandidate`] names its
//!   category, its runtime or store, a stable identity, a byte estimate, its
//!   disposition (eligible, retained with a reason, or unavailable) and the
//!   safety facts that must still hold when it is removed.
//! - [`outcome`]: what happened. One [`CleanupItemResult`] per candidate and
//!   the deleted / retained / skipped / failed totals.
//! - [`roots`]: the reference-root inventory. Everything that keeps an object
//!   alive, with an explicit *unknown* for any source that could not be read.
//!
//! Nothing here touches a runtime or deletes anything; mechanics live in
//! `engine::cleanup` and the decision to delete in `CleanCommand`. The rules
//! these records carry are in `aspec/architecture/security.md` ("Cleanup
//! safety"): unknown protects, a name match alone is not ownership, and the
//! preview is a proposal that is revalidated under the producer's lock.

pub mod confined;
pub mod outcome;
pub mod plan;
pub mod render;
pub mod root_readers;
pub mod roots;

#[cfg(test)]
mod confined_tests;
#[cfg(test)]
mod outcome_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod render_tests;
#[cfg(test)]
mod root_readers_tests;
#[cfg(test)]
mod roots_tests;

pub use confined::{ConfinedNode, ConfinedRemoval};
pub use outcome::{CleanupItemResult, CleanupReport, CleanupState, CleanupTotals, RemovalOutcome};
pub use plan::{
    ByteEstimate, ByteTotals, CandidateId, CleanupCandidate, CleanupCategory, CleanupLock,
    CleanupPlan, CleanupStore, DeletionStage, Disposition, EstimateQuality, NodeIdentity, NodeKind,
    OwnershipEvidence, OwnershipKind, ResourceIdentity, RetainKind, Retention, SafetyFacts,
    StoreAvailability, StoreKind, StoreStatus,
};
pub use root_readers::{collect_roots, RootReader, RootReading, SharedDatabase};
pub use roots::{
    ProtectedImage, ProtectedImages, Reference, ReferenceRoots, RootEntry, RootKind, RootSource,
    SourceState,
};
