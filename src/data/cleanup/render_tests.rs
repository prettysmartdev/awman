//! How sizes, reasons and totals read, including the unknown ones.

use crate::data::cleanup::{
    ByteEstimate, CleanupCandidate, CleanupCategory, CleanupLock, CleanupPlan, CleanupReport,
    CleanupStore, Disposition, OwnershipKind, RemovalOutcome, ResourceIdentity, RetainKind,
    SafetyFacts, StoreKind, StoreStatus,
};

fn image(id: &str, bytes: ByteEstimate) -> CleanupCandidate {
    CleanupCandidate::new(
        CleanupCategory::RuntimeImage,
        CleanupStore::new(StoreKind::Docker, "unix:///docker.sock"),
        ResourceIdentity::runtime_object(id),
        id,
        bytes,
        SafetyFacts::new(CleanupLock::RuntimeAtomic).owned_by(OwnershipKind::Label, "awman=true"),
        Disposition::Eligible,
    )
}

fn plan(candidates: Vec<CleanupCandidate>, stores: Vec<StoreStatus>) -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    plan.merge(candidates, stores);
    plan
}

#[test]
fn a_plan_names_store_size_and_reason_and_never_adds_logical_to_reclaimable() {
    const MIB: u64 = 1 << 20;
    let plan = plan(
        vec![
            image("exact", ByteEstimate::exact(MIB)),
            image("tag-a", ByteEstimate::logical_only(4 * MIB).shared("layer")),
            image("tag-b", ByteEstimate::logical_only(4 * MIB).shared("layer")),
            image("nothing", ByteEstimate::unknown()),
            image("kept", ByteEstimate::estimated(MIB))
                .retain(RetainKind::Referenced, "in use by project web"),
        ],
        vec![StoreStatus::unavailable(
            CleanupStore::new(StoreKind::Apple, ""),
            "not installed",
        )],
    );
    let text = CleanupReport::preview(&plan).render_plan();
    for line in [
        "  Runtime images (4):",
        "    - exact [Docker (unix:///docker.sock)] 1.0 MiB",
        "    - tag-a [Docker (unix:///docker.sock)] 4.0 MiB logical, reclaimable unknown",
        "    - nothing [Docker (unix:///docker.sock)] size unknown",
        "    - kept [Docker (unix:///docker.sock)] about 1.0 MiB: in use by project web",
        "  - Apple Containers: not installed",
        // The shared layer is one unit of unknown reclaimable size, and its
        // 4 MiB is counted once.
        "To remove: 4 item(s), at least 1.0 MiB reclaimable (2 of unknown size), \
         5.0 MiB logical size.",
        "Retained: 1 item(s), about 1.0 MiB reclaimable.",
    ] {
        assert!(text.lines().any(|l| l == line), "{line:?} not in\n{text}");
    }
}

#[test]
fn results_cover_every_proposed_entry_and_escape_control_characters() {
    let plan = plan(
        vec![
            image("gone", ByteEstimate::unknown()),
            image("done\u{1b}[2J", ByteEstimate::exact(2048)),
            image("broken", ByteEstimate::unknown()),
            image("changed", ByteEstimate::unknown()),
            image("kept", ByteEstimate::unknown()).retain(RetainKind::Referenced, "in use"),
        ],
        vec![],
    );
    let preview = CleanupReport::preview(&plan);
    let mut report = preview.clone();
    let id = |label: &str| {
        let found = plan.candidates.iter().find(|c| c.label.starts_with(label));
        found.expect("listed").id.clone()
    };
    report.record(&id("gone"), RemovalOutcome::AlreadyAbsent);
    report.record(&id("done"), RemovalOutcome::Deleted { reclaimed: None });
    let error = "denied".to_string();
    report.record(&id("broken"), RemovalOutcome::Failed { error });
    report.retain_remaining("it changed since it was reviewed");

    let lines = report.render_results(&preview);
    let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    let store = "[Docker (unix:///docker.sock)]";
    assert_eq!(
        text,
        [
            format!("already absent: gone {store} size unknown"),
            format!("deleted: done\u{fffd}[2J {store} 2.0 KiB"),
            format!("failed: broken {store} size unknown: denied"),
            format!("retained: changed {store} size unknown: it changed since it was reviewed"),
            "Deleted 1, retained 2, skipped 0, failed 1, already absent 1; \
             2.0 KiB reclaimable."
                .to_string(),
        ]
    );
    let failed: Vec<bool> = lines.iter().map(|l| l.failed).collect();
    assert_eq!(failed, [false, false, true, false, false]);
}
