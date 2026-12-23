//! Pure tests for the plan records: byte totals, ordering, and the rules a
//! candidate enforces on itself.

use super::plan::*;
use super::roots::RootSource;

fn store(kind: StoreKind) -> CleanupStore {
    CleanupStore::new(kind, "test")
}

fn owned(lock: CleanupLock) -> SafetyFacts {
    SafetyFacts::new(lock).owned_by(OwnershipKind::StoreRecord, "catalogue")
}

fn candidate(category: CleanupCategory, id: &str, bytes: ByteEstimate) -> CleanupCandidate {
    CleanupCandidate::new(
        category,
        store(StoreKind::Builtin),
        ResourceIdentity::StoreRecord {
            key: id.into(),
            revision: None,
        },
        id,
        bytes,
        owned(CleanupLock::BuiltinImport),
        Disposition::Eligible,
    )
}

#[test]
fn shared_storage_is_counted_once() {
    let builtin = store(StoreKind::Builtin);
    let layer = ByteEstimate::exact(100).shared("sha256:aaa");
    let other = ByteEstimate::exact(40).shared("sha256:bbb");
    let private = ByteEstimate::exact(7);
    let totals = ByteTotals::of([
        (&builtin, &layer),
        (&builtin, &layer),
        (&builtin, &other),
        (&builtin, &private),
        (&builtin, &private),
    ]);
    assert_eq!(totals.reclaimable_bytes, 100 + 40 + 7 + 7);
    assert_eq!(totals.logical_bytes, 100 + 40 + 7 + 7);
    assert_eq!(totals.unknown, 0);
    assert!(!totals.estimated);
}

#[test]
fn the_same_key_in_two_stores_is_two_units() {
    let docker = store(StoreKind::Docker);
    let apple = store(StoreKind::Apple);
    let layer = ByteEstimate::exact(100).shared("sha256:aaa");
    let totals = ByteTotals::of([(&docker, &layer), (&apple, &layer)]);
    assert_eq!(totals.reclaimable_bytes, 200);
}

#[test]
fn unknown_sizes_are_counted_not_zeroed() {
    let docker = store(StoreKind::Docker);
    let known = ByteEstimate::estimated(10);
    let unknown = ByteEstimate::unknown();
    let logical = ByteEstimate::logical_only(500);
    let shared_unknown = ByteEstimate::unknown().shared("blob");
    let totals = ByteTotals::of([
        (&docker, &known),
        (&docker, &unknown),
        (&docker, &logical),
        (&docker, &shared_unknown),
        (&docker, &shared_unknown),
    ]);
    assert_eq!(totals.reclaimable_bytes, 10);
    // Logical size is reported apart and never folded into reclaimable.
    assert_eq!(totals.logical_bytes, 510);
    assert_eq!(totals.unknown, 3);
    assert!(totals.estimated);
}

#[test]
fn a_shared_unit_uses_its_largest_figure() {
    let builtin = store(StoreKind::Builtin);
    let small = ByteEstimate::exact(10).shared("k");
    let large = ByteEstimate::exact(30).shared("k");
    let unknown = ByteEstimate::unknown().shared("k");
    let totals = ByteTotals::of([(&builtin, &small), (&builtin, &unknown), (&builtin, &large)]);
    assert_eq!(totals.reclaimable_bytes, 30);
    assert_eq!(totals.unknown, 0);
}

#[test]
fn plan_totals_cover_only_their_disposition() {
    let mut plan = CleanupPlan::default();
    plan.merge(
        vec![
            candidate(
                CleanupCategory::BuiltinLayer,
                "a",
                ByteEstimate::exact(5).shared("l"),
            ),
            candidate(
                CleanupCategory::BuiltinLayer,
                "b",
                ByteEstimate::exact(5).shared("l"),
            ),
            candidate(CleanupCategory::BuiltinLayer, "c", ByteEstimate::exact(9))
                .retain(RetainKind::Referenced, "in use by project web"),
        ],
        Vec::new(),
    );
    assert_eq!(plan.eligible_bytes().reclaimable_bytes, 5);
    assert_eq!(plan.retained_bytes().reclaimable_bytes, 9);
}

#[test]
fn deletion_order_puts_dependents_first() {
    let mut plan = CleanupPlan::default();
    let mut add = |category, id: &str| {
        let mut c = candidate(category, id, ByteEstimate::unknown());
        c.safety.lock = CleanupLock::None;
        plan.merge(vec![c], Vec::new());
    };
    add(CleanupCategory::OrphanWorktree, "files");
    add(CleanupCategory::BuiltinLayer, "layer");
    add(CleanupCategory::BuiltinOciArchive, "archive");
    add(CleanupCategory::BuiltinImageRegistration, "registration");
    add(CleanupCategory::RuntimeImage, "image");
    add(CleanupCategory::StoppedRuntimeObject, "container-1");
    add(CleanupCategory::StoppedRuntimeObject, "container-2");
    let order: Vec<&str> = plan
        .deletion_order()
        .into_iter()
        .map(|c| c.label.as_str())
        .collect();
    assert_eq!(
        order,
        [
            "container-1",
            "container-2",
            "image",
            "registration",
            "layer",
            "archive",
            "files"
        ]
    );
}

#[test]
fn a_name_match_alone_is_never_eligible() {
    let named_only = CleanupCandidate::new(
        CleanupCategory::RuntimeImage,
        store(StoreKind::Docker),
        ResourceIdentity::runtime_object("sha256:1"),
        "awman-web:latest",
        ByteEstimate::unknown(),
        SafetyFacts::new(CleanupLock::RuntimeAtomic)
            .owned_by(OwnershipKind::NamingConvention, "awman- prefix"),
        Disposition::Eligible,
    );
    assert!(!named_only.is_eligible());
    assert!(matches!(
        named_only.disposition,
        Disposition::Retained { ref reason } if reason.kind == RetainKind::NotOwned
    ));

    let no_evidence = CleanupCandidate::new(
        CleanupCategory::RuntimeImage,
        store(StoreKind::Docker),
        ResourceIdentity::runtime_object("sha256:2"),
        "x",
        ByteEstimate::unknown(),
        SafetyFacts::new(CleanupLock::RuntimeAtomic),
        Disposition::Eligible,
    );
    assert!(!no_evidence.is_eligible());

    let labelled = CleanupCandidate::new(
        CleanupCategory::RuntimeImage,
        store(StoreKind::Docker),
        ResourceIdentity::runtime_object("sha256:3"),
        "awman-web:latest",
        ByteEstimate::unknown(),
        SafetyFacts::new(CleanupLock::RuntimeAtomic)
            .owned_by(OwnershipKind::NamingConvention, "awman- prefix")
            .owned_by(OwnershipKind::Label, "awman=true")
            .checked([RootSource::Projects]),
        Disposition::Eligible,
    );
    assert!(labelled.is_eligible());
}

#[test]
fn an_unknown_category_is_never_eligible() {
    let c = candidate(CleanupCategory::Unknown, "x", ByteEstimate::unknown());
    assert!(matches!(
        c.disposition,
        Disposition::Retained { ref reason } if reason.kind == RetainKind::Unsupported
    ));
}

#[test]
fn merging_two_sightings_keeps_the_protective_one() {
    let eligible = candidate(CleanupCategory::BuiltinLayer, "a", ByteEstimate::exact(1));
    let retained = eligible
        .clone()
        .retain(RetainKind::Active, "held by an import");
    for (first, second) in [
        (eligible.clone(), retained.clone()),
        (retained.clone(), eligible.clone()),
    ] {
        let mut plan = CleanupPlan::default();
        plan.merge(vec![first], Vec::new());
        plan.merge(vec![second], Vec::new());
        assert_eq!(plan.candidates.len(), 1);
        assert!(!plan.has_eligible());
    }
}

#[test]
fn confined_paths_cannot_leave_their_root() {
    let root = if cfg!(windows) {
        r"C:\data\worktrees"
    } else {
        "/data/worktrees"
    };
    let ok = ResourceIdentity::confined_path(root, "repo-1/feature", None, None)
        .expect("plain relative path");
    assert_eq!(
        ok.path().expect("path"),
        std::path::Path::new(root).join("repo-1/feature")
    );
    for bad in ["", "..", "../x", "a/../../b", "/etc", "./a"] {
        assert!(
            ResourceIdentity::confined_path(root, bad, None, None).is_err(),
            "{bad:?} must be refused"
        );
    }
    assert!(ResourceIdentity::confined_path("relative/root", "a", None, None).is_err());
}

#[test]
fn records_survive_the_wire_and_tolerate_newer_kinds() {
    let c = candidate(
        CleanupCategory::BuiltinOciArchive,
        "sha256:abc",
        ByteEstimate::exact(3).shared("sha256:abc"),
    );
    let json = serde_json::to_string(&c).expect("serialize");
    assert_eq!(
        serde_json::from_str::<CleanupCandidate>(&json).expect("round trip"),
        c
    );
    assert!(json.contains("\"category\":\"builtin_oci_archive\""));

    // A kind added by a newer peer decodes as unknown instead of failing.
    let newer = json
        .replace("builtin_oci_archive", "some_future_category")
        .replace("\"builtin\"", "\"some_future_store\"");
    let decoded: CleanupCandidate = serde_json::from_str(&newer).expect("tolerant decode");
    assert_eq!(decoded.category, CleanupCategory::Unknown);
    assert_eq!(decoded.store.kind, StoreKind::Unknown);

    // Fields added later default.
    let minimal: ByteEstimate = serde_json::from_str(r#"{"quality":"exact"}"#).expect("defaults");
    assert_eq!(minimal.reclaimable_bytes, None);
    let future_quality: ByteEstimate =
        serde_json::from_str(r#"{"quality":"measured_twice"}"#).expect("unknown quality");
    assert_eq!(future_quality.quality, EstimateQuality::Unknown);
}

#[test]
fn every_category_has_a_stage_and_label() {
    for category in CleanupCategory::ALL {
        assert!(!category.label().is_empty());
        assert_ne!(category, CleanupCategory::Unknown);
        // Dependents never come after what they depend on.
        if category == CleanupCategory::StoppedRuntimeObject {
            assert!(category.stage() < CleanupCategory::RuntimeImage.stage());
        }
    }
    assert!(
        CleanupCategory::RuntimeImage.stage() < CleanupCategory::BuiltinImageRegistration.stage()
    );
    assert!(
        CleanupCategory::BuiltinImageRegistration.stage() < CleanupCategory::BuiltinLayer.stage()
    );
    assert!(CleanupCategory::BuiltinLayer.stage() < CleanupCategory::OrphanWorktree.stage());
}
