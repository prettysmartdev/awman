//! Cleanup mechanics (Layer 1): per-store inventory and removal by identity.
//!
//! `CleanCommand` (Layer 2) composes one [`CleanupPlan`] from several
//! [`CleanupSource`]s and authorizes deletion; each source owns the
//! mechanics for one store. There is no plugin framework here: one small
//! trait, one request record and a fixed set of sources.
//!
//! # The contract every source implements
//!
//! **Inventory** ([`CleanupSource::inventory`]) is read-only, bounded and
//! cancellable. It takes no lock a producer would wait on, starts no daemon
//! or service, and reports a missing or unreachable store as an unavailable
//! [`StoreStatus`], never as an error. A candidate is eligible only when
//! ownership is proved by more than a name, the reference-root inventory
//! answers [`Reference::Unreferenced`](crate::data::cleanup::Reference) for
//! it, and the category's own lifecycle conditions hold. Anything it cannot
//! decide is listed as retained with the reason.
//!
//! **Removal** ([`CleanupSource::remove_by_identity`]) treats the reviewed
//! candidate as a proposal. For one candidate it must, in this order:
//!
//! 1. take the category's producer exclusion ([`producer_lock`]), bounded;
//!    a lock that stays busy retains the candidate (`LockBusy`);
//! 2. under that exclusion, look the object up by its stable identity. Gone
//!    means [`RemovalOutcome::AlreadyAbsent`];
//! 3. compare it with the reviewed [`SafetyFacts`](crate::data::cleanup::SafetyFacts)
//!    (fingerprint, node identity, lifecycle state, ownership). A difference
//!    retains it (`Changed`) and the replacement is never removed;
//! 4. re-read the store's own authoritative liveness (leases, sandboxes,
//!    registrations, run state) and consult the fresh roots in the request.
//!    Live, referenced or unknown retains it;
//! 5. remove exactly that identity, through the store's own operation or
//!    [`crate::data::cleanup::confined::remove`];
//! 6. release the exclusion.
//!
//! No lock is held between inventory and removal, so none is held while the
//! user is asked. Removal is idempotent: repeating it reports "already
//! absent". Sources never call a system, image, builder or volume prune.
//!
//! # Order
//!
//! Layer 2 removes in [`DeletionStage`](crate::data::cleanup::DeletionStage)
//! order (stopped objects, images, registrations, layers, caches, files,
//! keychain). A source whose later stage depends on an earlier one (layers
//! after registrations) recomputes reachability inside its own removal, under
//! its lock, instead of trusting the preview.
//!
//! # Supported stores
//!
//! Docker, Apple Containers, builtin and the awman data home. Docker
//! Sandboxes (`sbx`) was removed as a runtime (WI 0157); there is no SBX
//! source and none may be added.

use std::sync::Arc;

use crate::data::cleanup::{
    CleanupCandidate, CleanupCategory, CleanupLock, CleanupPlan, CleanupStore, ProtectedImages,
    ReferenceRoots, RemovalOutcome, RetainKind, Retention, StoreStatus,
};

pub mod control;
pub mod roots;

// Builtin store: archive cache, image registrations, layers, stopped
// sessions and the enabled-builder source root set.
pub mod builtin_store;

// Data home: orphaned worktrees, workflow context, ended API-session data.
pub mod api_sessions;
pub mod workflow_context;
pub mod worktrees;

// Files awman leaves in a repository and in its data home.
pub mod migration_backups;
pub mod workflow_state;

// Docker and Apple Containers stores.
pub mod apple;
pub mod docker;

// The saved squad environment in the OS keychain.
pub mod squad_env;

mod host_cli;
mod producers;

#[cfg(test)]
mod contract_tests;

pub use control::{CleanupControl, Interrupted};

/// What one inventory found in one store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub candidates: Vec<CleanupCandidate>,
    /// Skipped stores and unsupported categories.
    pub stores: Vec<StoreStatus>,
}

impl Inventory {
    /// The whole store could not be inspected.
    pub fn unavailable(store: CleanupStore, reason: impl Into<String>) -> Self {
        Self {
            candidates: Vec::new(),
            stores: vec![StoreStatus::unavailable(store, reason)],
        }
    }

    /// The store is reachable but none of `categories` can be cleaned by
    /// identity there.
    pub fn unsupported(store: &CleanupStore, categories: &[CleanupCategory], reason: &str) -> Self {
        Self {
            candidates: Vec::new(),
            stores: categories
                .iter()
                .map(|category| StoreStatus::unsupported(store.clone(), *category, reason))
                .collect(),
        }
    }

    pub fn merge_into(self, plan: &mut CleanupPlan) {
        plan.merge(self.candidates, self.stores);
    }
}

/// Everything a source is given. Cheap to clone and `'static`, so a call
/// can move to the blocking pool.
#[derive(Debug, Clone)]
pub struct CleanupRequest {
    /// The reference-root inventory. For removal this is a snapshot taken
    /// after confirmation, not the one the preview used.
    pub roots: Arc<ReferenceRoots>,
    /// Required sources of the enabled builtin builder. Runtime sources
    /// retain every image this names.
    pub protected_images: Arc<ProtectedImages>,
    /// Cancellation and the deadline for this call.
    pub control: CleanupControl,
}

impl CleanupRequest {
    pub fn new(
        roots: Arc<ReferenceRoots>,
        protected_images: Arc<ProtectedImages>,
        control: CleanupControl,
    ) -> Self {
        Self {
            roots,
            protected_images,
            control,
        }
    }
}

/// The mechanics for one store. See the module documentation for the
/// contract. Both methods block; call them through [`inventory`] and
/// [`remove`], which run them off the async executor.
pub trait CleanupSource: Send + Sync {
    /// The store this source inspects.
    fn store(&self) -> CleanupStore;

    /// The categories this source can list. A candidate of any other
    /// category is never handed to its removal.
    fn categories(&self) -> &'static [CleanupCategory];

    /// Read-only, bounded discovery. Never fails: what cannot be inspected
    /// is reported in [`Inventory::stores`].
    fn inventory(&self, request: &CleanupRequest) -> Inventory;

    /// Revalidate `candidate` under the producer's exclusion and remove
    /// exactly that identity.
    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome;
}

/// The exclusion a category's removal holds while it revalidates and
/// deletes: the same one the resource's producers take.
pub fn producer_lock(category: CleanupCategory) -> CleanupLock {
    match category {
        // The runtime's remove-by-id refuses a running or referenced object.
        CleanupCategory::StoppedRuntimeObject
        | CleanupCategory::RuntimeImage
        | CleanupCategory::BuilderCache
        | CleanupCategory::RuntimeVolume => CleanupLock::RuntimeAtomic,
        // The image build lock, then the lease-image lock.
        CleanupCategory::LeaseImage => CleanupLock::ImageBuild,
        CleanupCategory::BuiltinImageRegistration | CleanupCategory::BuiltinLayer => {
            CleanupLock::BuiltinImport
        }
        CleanupCategory::BuiltinOciArchive => CleanupLock::OciCacheEntry,
        CleanupCategory::OrphanWorktree => CleanupLock::WorktreeAllocation,
        CleanupCategory::WorkflowState | CleanupCategory::WorkflowContext => {
            CleanupLock::WorkflowRun
        }
        CleanupCategory::ApiSessionData => CleanupLock::SharedDatabase,
        CleanupCategory::MigrationBackup => CleanupLock::DatabaseMigration,
        CleanupCategory::SquadEnvironment => CleanupLock::SquadEnvironment,
        CleanupCategory::Unknown => CleanupLock::Other,
    }
}

/// The checks that hold for every source, made before its removal runs.
/// `Some` is the outcome to record without calling the source.
pub fn preflight(
    store: &CleanupStore,
    categories: &[CleanupCategory],
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> Option<RemovalOutcome> {
    let retain = |kind, detail: &str| Some(RemovalOutcome::Retained(Retention::new(kind, detail)));
    if !candidate.is_eligible() {
        return retain(RetainKind::Other, "not proposed for removal");
    }
    if &candidate.store != store || !categories.contains(&candidate.category) {
        return retain(
            RetainKind::NotOwned,
            "does not belong to the store asked to remove it",
        );
    }
    if !candidate.safety.ownership_proved() {
        return retain(RetainKind::NotOwned, "ownership is not proved");
    }
    if candidate.safety.lock != producer_lock(candidate.category) {
        return retain(
            RetainKind::Changed,
            "reviewed under a different exclusion than removal requires",
        );
    }
    if let Err(interrupted) = request.control.check() {
        return retain(RetainKind::Other, &interrupted.to_string());
    }
    None
}

/// Run `source.inventory` on the blocking pool. A source that panics, is
/// cancelled or overruns its deadline yields an unavailable store.
pub async fn inventory(source: Arc<dyn CleanupSource>, request: CleanupRequest) -> Inventory {
    let store = source.store();
    let control = request.control.clone();
    let task = tokio::task::spawn_blocking(move || source.inventory(&request));
    match control.bound(task).await {
        // Work that returned after it was interrupted may be partial, and a
        // partial listing must not be mistaken for a complete one.
        Ok(Ok(inventory)) => match control.check() {
            Ok(()) => inventory,
            Err(interrupted) => Inventory::unavailable(store, interrupted.to_string()),
        },
        Ok(Err(_panicked)) => Inventory::unavailable(store, "inspection failed"),
        Err(interrupted) => Inventory::unavailable(store, interrupted.to_string()),
    }
}

/// Run one removal on the blocking pool, after [`preflight`].
///
/// A removal that has started is never abandoned: cancellation and the
/// deadline are observed by the source between steps, so its lock is
/// released and its outcome recorded before this returns.
pub async fn remove(
    source: Arc<dyn CleanupSource>,
    candidate: CleanupCandidate,
    request: CleanupRequest,
) -> RemovalOutcome {
    if let Some(outcome) = preflight(&source.store(), source.categories(), &candidate, &request) {
        return outcome;
    }
    tokio::task::spawn_blocking(move || source.remove_by_identity(&candidate, &request))
        .await
        .unwrap_or_else(|_panicked| RemovalOutcome::Failed {
            error: "removal failed unexpectedly".into(),
        })
}

/// A source built without the environment it needs: it lists nothing, reports
/// its categories as unsupported and retains whatever it is handed.
pub(crate) fn unsupported_inventory(
    store: &CleanupStore,
    categories: &[CleanupCategory],
) -> Inventory {
    Inventory::unsupported(store, categories, "cleanup is not supported here yet")
}

pub(crate) fn unsupported_removal() -> RemovalOutcome {
    RemovalOutcome::Retained(Retention::new(
        RetainKind::Unsupported,
        "cleanup is not supported here yet",
    ))
}
