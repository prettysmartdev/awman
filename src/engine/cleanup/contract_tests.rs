//! Tests for the shared source contract: preflight, the lock table, the
//! fail-closed behaviour of a source without an environment and running off the executor.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::*;
use crate::data::cleanup::{
    ByteEstimate, CleanupState, Disposition, OwnershipKind, ResourceIdentity, RootSource,
    SafetyFacts, StoreAvailability, StoreKind,
};

fn request(control: CleanupControl) -> CleanupRequest {
    CleanupRequest::new(
        Arc::new(ReferenceRoots::unknown()),
        Arc::new(ProtectedImages::none()),
        control,
    )
}

fn docker() -> CleanupStore {
    CleanupStore::new(StoreKind::Docker, "unix:///var/run/docker.sock")
}

fn image(store: CleanupStore, id: &str) -> CleanupCandidate {
    CleanupCandidate::new(
        CleanupCategory::RuntimeImage,
        store,
        ResourceIdentity::runtime_object(id),
        id,
        ByteEstimate::unknown(),
        SafetyFacts::new(producer_lock(CleanupCategory::RuntimeImage))
            .owned_by(OwnershipKind::Label, "awman=true"),
        Disposition::Eligible,
    )
}

/// Records every identity it is asked to remove.
struct Recording {
    store: CleanupStore,
    removed: std::sync::Mutex<Vec<String>>,
    delay: Duration,
}

impl Recording {
    fn new(store: CleanupStore) -> Arc<Self> {
        Arc::new(Self {
            store,
            removed: Default::default(),
            delay: Duration::ZERO,
        })
    }
}

impl CleanupSource for Recording {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        &[CleanupCategory::RuntimeImage]
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        let started = std::time::Instant::now();
        while started.elapsed() < self.delay {
            if request.control.check().is_err() {
                break;
            }
            std::thread::yield_now();
        }
        Inventory {
            candidates: vec![image(self.store.clone(), "sha256:1")],
            stores: vec![StoreStatus::available(self.store.clone())],
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        _request: &CleanupRequest,
    ) -> RemovalOutcome {
        self.removed
            .lock()
            .expect("lock")
            .push(candidate.identity.key());
        RemovalOutcome::Deleted { reclaimed: None }
    }
}

#[test]
fn every_category_names_its_producer_lock() {
    for category in CleanupCategory::ALL {
        assert_ne!(
            producer_lock(category),
            CleanupLock::Other,
            "{category:?} has no exclusion"
        );
    }
    assert_eq!(
        producer_lock(CleanupCategory::BuiltinLayer),
        producer_lock(CleanupCategory::BuiltinImageRegistration)
    );
}

#[tokio::test]
async fn a_foreign_candidate_never_reaches_removal() {
    let source = Recording::new(docker());
    let req = request(CleanupControl::unbounded());

    // Another store's object.
    let apple = image(CleanupStore::new(StoreKind::Apple, ""), "sha256:apple");
    // Another Docker endpoint's object.
    let remote = image(
        CleanupStore::new(StoreKind::Docker, "tcp://elsewhere"),
        "sha256:far",
    );
    // A category this source does not own.
    let mut volume = image(docker(), "vol");
    volume.category = CleanupCategory::RuntimeVolume;
    // Retained at preview.
    let retained = image(docker(), "sha256:kept").retain(RetainKind::Referenced, "in use");
    // Reviewed under the wrong exclusion.
    let mut wrong_lock = image(docker(), "sha256:lock");
    wrong_lock.safety.lock = CleanupLock::None;
    // Ownership stripped after construction.
    let mut unowned = image(docker(), "sha256:unowned");
    unowned.safety.ownership.clear();

    for candidate in [apple, remote, volume, retained, wrong_lock, unowned] {
        let label = candidate.label.clone();
        let outcome = remove(source.clone(), candidate, req.clone()).await;
        assert!(
            matches!(outcome, RemovalOutcome::Retained(_)),
            "{label}: {outcome:?}"
        );
    }
    assert!(source.removed.lock().expect("lock").is_empty());

    let own = image(docker(), "sha256:own");
    assert!(matches!(
        remove(source.clone(), own, req).await,
        RemovalOutcome::Deleted { .. }
    ));
    assert_eq!(*source.removed.lock().expect("lock"), ["id:sha256:own"]);
}

#[tokio::test]
async fn a_cancelled_command_removes_nothing() {
    let source = Recording::new(docker());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = remove(
        source.clone(),
        image(docker(), "sha256:1"),
        request(CleanupControl::new(cancel)),
    )
    .await;
    assert!(matches!(outcome, RemovalOutcome::Retained(ref r) if r.detail == "cancelled"));
    assert!(source.removed.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn an_inventory_past_its_deadline_is_an_unavailable_store() {
    let slow = Arc::new(Recording {
        store: docker(),
        removed: Default::default(),
        delay: Duration::from_secs(30),
    });
    let control = CleanupControl::unbounded().with_timeout(Duration::from_millis(20));
    let found = inventory(slow, request(control)).await;
    assert!(found.candidates.is_empty());
    assert_eq!(found.stores.len(), 1);
    assert_eq!(found.stores[0].availability, StoreAvailability::Unavailable);
    assert_eq!(found.stores[0].reason, "timed out");
}

#[tokio::test]
async fn a_cancelled_inventory_is_an_unavailable_store() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let found = inventory(
        Recording::new(docker()),
        request(CleanupControl::new(cancel)),
    )
    .await;
    assert!(found.candidates.is_empty());
    assert_eq!(found.stores[0].reason, "cancelled");
}

#[tokio::test]
async fn sources_without_an_environment_list_nothing_and_retain_everything() {
    let sources: Vec<Arc<dyn CleanupSource>> = vec![
        Arc::new(builtin_store::BuiltinStoreCleanup::new("/state")),
        Arc::new(worktrees::WorktreeCleanup::new("/data/worktrees")),
        Arc::new(workflow_context::WorkflowContextCleanup::new(
            "/data/context",
        )),
        Arc::new(api_sessions::ApiSessionCleanup::new("/data/api/sessions")),
        Arc::new(docker::DockerCleanup::new("unix:///var/run/docker.sock")),
        Arc::new(apple::AppleCleanup::new("")),
    ];
    let req = request(CleanupControl::unbounded());
    let mut plan = CleanupPlan::default();
    for source in &sources {
        let found = inventory(source.clone(), req.clone()).await;
        assert!(found.candidates.is_empty());
        assert_eq!(found.stores.len(), source.categories().len());
        assert!(found
            .stores
            .iter()
            .all(|s| s.availability == StoreAvailability::Unsupported));
        found.merge_into(&mut plan);

        // Even a well-formed candidate of its own is retained.
        let category = source.categories()[0];
        let candidate = CleanupCandidate::new(
            category,
            source.store(),
            ResourceIdentity::runtime_object("x"),
            "x",
            ByteEstimate::unknown(),
            SafetyFacts::new(producer_lock(category)).owned_by(OwnershipKind::StoreRecord, "x"),
            Disposition::Eligible,
        );
        assert!(matches!(
            remove(source.clone(), candidate, req.clone()).await,
            RemovalOutcome::Retained(ref r) if r.kind == RetainKind::Unsupported
        ));
    }
    let report = crate::data::cleanup::CleanupReport::preview(&plan);
    assert!(report.nothing_eligible());
    assert!(report.totals().skipped > 0);
    assert!(report
        .items
        .iter()
        .all(|i| i.state != CleanupState::Eligible));
}

#[test]
fn undetermined_builder_sources_protect_both_stores() {
    let builtin = builtin_store::BuiltinStoreCleanup::new("/state");
    let protected = builtin.builder_source_images(&request(CleanupControl::unbounded()));
    for store in [StoreKind::Docker, StoreKind::Apple] {
        assert!(protected.retention(store, ["awman-web:latest"]).is_some());
    }
}

#[tokio::test]
async fn every_root_source_is_read_unless_the_collection_is_cancelled() {
    let sandbox = awman_test_support::TestSandbox::new();
    let inputs = roots::RootInputs {
        env: crate::data::config::env::EnvSnapshot::with_overrides([
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().into_owned(),
            ),
            ("HOME", sandbox.home().to_string_lossy().into_owned()),
        ]),
        invoking_repo: None,
        builtin_state_dir: None,
    };
    let readers = roots::readers(&inputs);
    let sources: std::collections::BTreeSet<RootSource> =
        readers.iter().map(|r| r.source()).collect();
    assert_eq!(
        sources.len(),
        RootSource::ALL.len(),
        "one reader per source"
    );

    let collected = roots::collect(readers, CleanupControl::unbounded()).await;
    assert!(
        collected.unknown_sources().is_empty(),
        "{:?}",
        collected.unknown_sources()
    );

    // A cancelled collection knows nothing at all.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let none = roots::collect(roots::readers(&inputs), CleanupControl::new(cancel)).await;
    assert_eq!(none.unknown_sources().len(), RootSource::ALL.len());
}
