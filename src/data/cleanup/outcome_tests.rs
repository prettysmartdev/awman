//! Pure tests for outcome aggregation.

use super::outcome::*;
use super::plan::*;

fn store() -> CleanupStore {
    CleanupStore::new(StoreKind::Builtin, "state")
}

fn candidate(id: &str, bytes: ByteEstimate, disposition: Disposition) -> CleanupCandidate {
    CleanupCandidate::new(
        CleanupCategory::BuiltinLayer,
        store(),
        ResourceIdentity::StoreRecord {
            key: id.into(),
            revision: None,
        },
        id,
        bytes,
        SafetyFacts::new(CleanupLock::BuiltinImport).owned_by(OwnershipKind::StoreRecord, "store"),
        disposition,
    )
}

fn plan() -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    plan.merge(
        vec![
            candidate(
                "a",
                ByteEstimate::exact(10).shared("l1"),
                Disposition::Eligible,
            ),
            candidate(
                "b",
                ByteEstimate::exact(10).shared("l1"),
                Disposition::Eligible,
            ),
            candidate("c", ByteEstimate::exact(4), Disposition::Eligible),
            candidate("d", ByteEstimate::unknown(), Disposition::Eligible),
            candidate(
                "e",
                ByteEstimate::exact(100),
                Disposition::retained(RetainKind::Referenced, "in use by project web"),
            ),
            candidate(
                "f",
                ByteEstimate::unknown(),
                Disposition::Unavailable {
                    reason: "unreadable".into(),
                },
            ),
        ],
        vec![
            StoreStatus::available(store()),
            StoreStatus::unavailable(
                CleanupStore::new(StoreKind::Docker, "unix:///var/run/docker.sock"),
                "daemon is not running",
            ),
            StoreStatus::unsupported(
                CleanupStore::new(StoreKind::Apple, ""),
                CleanupCategory::BuilderCache,
                "no removal by identity",
            ),
        ],
    );
    plan
}

fn id(report: &CleanupReport, label: &str) -> CandidateId {
    report
        .items
        .iter()
        .find(|i| i.label == label)
        .expect("item")
        .id
        .clone()
}

#[test]
fn the_preview_mirrors_the_plan() {
    let report = CleanupReport::preview(&plan());
    let totals = report.totals();
    assert_eq!(totals.eligible, 4);
    assert_eq!(totals.retained, 1);
    // One unavailable entry, one skipped runtime, one unsupported category.
    assert_eq!(totals.skipped, 3);
    assert_eq!(totals.deleted, 0);
    assert_eq!(totals.failed, 0);
    assert_eq!(totals.eligible_bytes.reclaimable_bytes, 14);
    assert_eq!(totals.eligible_bytes.unknown, 1);
    assert_eq!(totals.retained_bytes.reclaimable_bytes, 100);
    assert!(!report.has_failures());
    assert!(!report.nothing_eligible());
    let retained = report.items.iter().find(|i| i.label == "e").expect("e");
    assert_eq!(retained.reason, "in use by project web");
}

#[test]
fn every_outcome_lands_in_its_own_total() {
    let mut report = CleanupReport::preview(&plan());
    let (a, b, c, d) = (
        id(&report, "a"),
        id(&report, "b"),
        id(&report, "c"),
        id(&report, "d"),
    );
    assert!(report.record(&a, RemovalOutcome::Deleted { reclaimed: None }));
    assert!(report.record(&b, RemovalOutcome::AlreadyAbsent));
    assert!(report.record(
        &c,
        RemovalOutcome::Retained(Retention::new(
            RetainKind::Active,
            "an import acquired a lease"
        ))
    ));
    assert!(report.record(
        &d,
        RemovalOutcome::Failed {
            error: "permission denied".into()
        }
    ));
    let totals = report.totals();
    assert_eq!(
        (
            totals.eligible,
            totals.deleted,
            totals.already_absent,
            totals.retained,
            totals.skipped,
            totals.failed
        ),
        (0, 1, 1, 2, 3, 1)
    );
    assert_eq!(totals.deleted_bytes.reclaimable_bytes, 10);
    assert!(report.has_failures());
    let changed = report.items.iter().find(|i| i.label == "c").expect("c");
    assert_eq!(changed.state, CleanupState::Retained);
    assert_eq!(changed.reason, "an import acquired a lease");
}

#[test]
fn already_absent_is_not_a_deletion_and_not_a_failure() {
    let mut report = CleanupReport::preview(&plan());
    for label in ["a", "b", "c", "d"] {
        let id = id(&report, label);
        report.record(&id, RemovalOutcome::AlreadyAbsent);
    }
    let totals = report.totals();
    assert_eq!(totals.deleted, 0);
    assert_eq!(totals.already_absent, 4);
    assert_eq!(totals.deleted_bytes, ByteTotals::default());
    assert!(!report.has_failures());
}

#[test]
fn an_entry_is_credited_once() {
    let mut report = CleanupReport::preview(&plan());
    let a = id(&report, "a");
    assert!(report.record(&a, RemovalOutcome::AlreadyAbsent));
    // A second report for the same entry changes nothing.
    assert!(!report.record(&a, RemovalOutcome::Deleted { reclaimed: None }));
    assert_eq!(report.totals().deleted, 0);

    // Retained and unavailable entries can never be recorded as deleted.
    for label in ["e", "f"] {
        let id = id(&report, label);
        assert!(!report.record(&id, RemovalOutcome::Deleted { reclaimed: None }));
    }
    assert_eq!(report.totals().deleted, 0);
    assert!(!report.record(
        &CandidateId("not in the plan".into()),
        RemovalOutcome::Deleted { reclaimed: None }
    ));
}

#[test]
fn measured_reclaim_replaces_the_estimate_and_keeps_sharing() {
    let mut report = CleanupReport::preview(&plan());
    let (a, b) = (id(&report, "a"), id(&report, "b"));
    report.record(
        &a,
        RemovalOutcome::Deleted {
            reclaimed: Some(ByteEstimate::exact(8)),
        },
    );
    report.record(
        &b,
        RemovalOutcome::Deleted {
            reclaimed: Some(ByteEstimate::exact(8)),
        },
    );
    // Both entries were the one shared layer: counted once.
    assert_eq!(report.totals().deleted_bytes.reclaimable_bytes, 8);
}

#[test]
fn declining_retains_everything_still_proposed() {
    let mut report = CleanupReport::preview(&plan());
    let a = id(&report, "a");
    report.record(&a, RemovalOutcome::Deleted { reclaimed: None });
    report.retain_remaining("cancelled");
    let totals = report.totals();
    assert_eq!(totals.eligible, 0);
    assert_eq!(totals.deleted, 1);
    assert_eq!(totals.retained, 4);
    assert!(report.nothing_eligible());
}

#[test]
fn the_report_is_additive_on_the_wire() {
    let report = CleanupReport::preview(&plan());
    let json = serde_json::to_string(&report).expect("serialize");
    assert_eq!(
        serde_json::from_str::<CleanupReport>(&json).expect("round trip"),
        report
    );
    // An empty object, as an older peer would send, is an empty report.
    let empty: CleanupReport = serde_json::from_str("{}").expect("defaults");
    assert!(empty.items.is_empty() && empty.nothing_eligible());
    let totals: CleanupTotals = serde_json::from_str(r#"{"deleted":2}"#).expect("defaults");
    assert_eq!((totals.deleted, totals.failed), (2, 0));
    // A state added later decodes as unknown and is counted as skipped.
    let item = serde_json::to_string(&report.items[0])
        .expect("item")
        .replace("\"eligible\"", "\"quarantined\"");
    let decoded: CleanupItemResult = serde_json::from_str(&item).expect("tolerant");
    assert_eq!(decoded.state, CleanupState::Unknown);
}
