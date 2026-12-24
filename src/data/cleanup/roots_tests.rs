//! Pure tests for the reference-root inventory: unknown protects.

use super::plan::{Disposition, RetainKind, StoreKind};
use super::roots::*;

fn complete_for(kind: RootKind) -> ReferenceRoots {
    let mut roots = ReferenceRoots::unknown();
    for source in RootSource::ALL.into_iter().filter(|s| s.covers(kind)) {
        roots.record_complete(source, Vec::new());
    }
    roots
}

fn image(source: RootSource, keys: &[&str], owner: &str) -> RootEntry {
    RootEntry::new(source, RootKind::Image, keys.iter().copied(), owner)
}

#[test]
fn an_empty_inventory_protects_everything() {
    let roots = ReferenceRoots::unknown();
    for kind in [
        RootKind::Image,
        RootKind::Layer,
        RootKind::OciArchive,
        RootKind::Worktree,
        RootKind::WorkflowRun,
        RootKind::RuntimeObject,
        RootKind::ApiSession,
    ] {
        let reference = roots.reference(kind, ["anything"]);
        assert!(
            matches!(reference, Reference::Unknown { .. }),
            "{kind:?} must be unknown, got {reference:?}"
        );
        assert!(!reference.is_unreferenced());
        assert!(matches!(
            reference.disposition(),
            Disposition::Retained { reason } if reason.kind == RetainKind::UnknownReference
        ));
    }
    assert_eq!(roots.unknown_sources().len(), RootSource::ALL.len());
}

#[test]
fn every_kind_has_a_covering_source() {
    for kind in [
        RootKind::Image,
        RootKind::Layer,
        RootKind::OciArchive,
        RootKind::Worktree,
        RootKind::WorkflowRun,
        RootKind::RuntimeObject,
        RootKind::ApiSession,
    ] {
        assert!(
            RootSource::ALL.into_iter().any(|s| s.covers(kind)),
            "{kind:?} would be unreferenced by default"
        );
    }
}

#[test]
fn unreferenced_needs_every_covering_source_complete() {
    let covering: Vec<RootSource> = RootSource::ALL
        .into_iter()
        .filter(|s| s.covers(RootKind::Image))
        .collect();
    // Leave each covering source out in turn: the answer must stay unknown.
    for missing in &covering {
        let mut roots = ReferenceRoots::unknown();
        for source in covering.iter().filter(|s| *s != missing) {
            roots.record_complete(*source, Vec::new());
        }
        match roots.reference(RootKind::Image, ["awman-old:latest"]) {
            Reference::Unknown { source, reason } => {
                assert_eq!(source, *missing);
                assert_eq!(reason, NOT_COLLECTED);
            }
            other => panic!("missing {missing:?} gave {other:?}"),
        }
    }
    let roots = complete_for(RootKind::Image);
    match roots.reference(RootKind::Image, ["awman-old:latest"]) {
        Reference::Unreferenced { checked } => assert_eq!(checked, covering),
        other => panic!("expected unreferenced, got {other:?}"),
    }
}

#[test]
fn a_failed_source_is_unknown_with_its_reason() {
    let mut roots = complete_for(RootKind::WorkflowRun);
    roots.record_unknown(
        RootSource::Workflows,
        "workflow state index is corrupt",
        Vec::new(),
    );
    let reference = roots.reference(RootKind::WorkflowRun, ["run-1"]);
    assert_eq!(
        reference,
        Reference::Unknown {
            source: RootSource::Workflows,
            reason: "workflow state index is corrupt".into()
        }
    );
    let Disposition::Retained { reason } = reference.disposition() else {
        panic!("unknown must retain");
    };
    assert!(reason.detail.contains("workflow state index is corrupt"));
    assert!(reason.detail.contains("workflow state"));
}

#[test]
fn a_failure_is_sticky_within_one_snapshot() {
    let mut roots = complete_for(RootKind::Image);
    roots.record_unknown(RootSource::Projects, "permission denied", Vec::new());
    // A second, successful reader for the same source does not erase it.
    roots.record_complete(RootSource::Projects, Vec::new());
    assert!(matches!(
        roots.reference(RootKind::Image, ["x"]),
        Reference::Unknown {
            source: RootSource::Projects,
            ..
        }
    ));
}

#[test]
fn references_from_a_failed_source_still_protect() {
    let mut roots = ReferenceRoots::unknown();
    roots.record_unknown(
        RootSource::Workflows,
        "one state file unreadable",
        vec![image(
            RootSource::Workflows,
            &["awman-web:latest"],
            "resumable workflow 3f2a",
        )],
    );
    assert_eq!(
        roots.reference(RootKind::Image, ["awman-web:latest"]),
        Reference::Referenced {
            source: RootSource::Workflows,
            owner: "resumable workflow 3f2a".into()
        }
    );
}

#[test]
fn a_partially_unreadable_source_protects_only_that_kind() {
    let mut roots = complete_for(RootKind::Worktree);
    for source in RootSource::ALL {
        roots.record_complete(source, Vec::new());
    }
    roots.record_unknown_kind(
        RootSource::Worktrees,
        RootKind::Worktree,
        "repository /src/web is not accessible",
    );
    assert!(matches!(
        roots.reference(RootKind::Worktree, ["/data/worktrees/web-1/x"]),
        Reference::Unknown { source: RootSource::Worktrees, ref reason }
            if reason.contains("not accessible")
    ));
    assert!(roots
        .reference(RootKind::Image, ["awman-old:latest"])
        .is_unreferenced());
}

#[test]
fn any_spelling_of_an_image_keeps_it_alive() {
    let mut roots = complete_for(RootKind::Image);
    roots.record_complete(
        RootSource::Projects,
        vec![image(
            RootSource::Projects,
            &["awman-web:latest"],
            "project web",
        )],
    );
    // The catalogue knows which content the tag resolves to.
    roots.add_aliases(
        RootKind::Image,
        "awman-web:latest",
        ["sha256:config", "sha256:manifest"],
    );
    // A renamed or retargeted tag of the same content is still referenced.
    let renamed = roots.reference(RootKind::Image, ["awman-renamed:latest", "sha256:manifest"]);
    assert!(matches!(renamed, Reference::Referenced { ref owner, .. } if owner == "project web"));
    assert!(roots
        .reference(RootKind::Image, ["awman-other:latest", "sha256:other"])
        .is_unreferenced());
    // Aliases are per kind: a layer with the same digest is not an image.
    assert!(roots.keys_of(RootKind::Layer).is_empty());
}

#[test]
fn a_family_protects_every_member_and_no_lookalike_prefix() {
    let mut roots = complete_for(RootKind::Image);
    roots.record_complete(
        RootSource::Projects,
        vec![image(RootSource::Projects, &[], "repository /src/web").family("awman-web")],
    );
    for member in [
        "awman-web",
        "awman-web:latest",
        "awman-web-claude:latest",
        "awman-web@sha256:1",
    ] {
        assert!(
            matches!(
                roots.reference(RootKind::Image, [member]),
                Reference::Referenced { .. }
            ),
            "{member} belongs to the family"
        );
    }
    assert!(roots
        .reference(RootKind::Image, ["awman-website:latest"])
        .is_unreferenced());
}

#[test]
fn an_object_without_identity_is_unknown() {
    let roots = complete_for(RootKind::Image);
    assert!(matches!(
        roots.reference(RootKind::Image, std::iter::empty::<&str>()),
        Reference::Unknown { .. }
    ));
    assert!(matches!(
        roots.reference(RootKind::Image, [""]),
        Reference::Unknown { .. }
    ));
}

#[test]
fn entries_are_filed_under_their_own_source() {
    let mut roots = complete_for(RootKind::Image);
    // A reader cannot make another source's reference appear or count.
    roots.record_complete(
        RootSource::Projects,
        vec![image(
            RootSource::Workflows,
            &["awman-x:latest"],
            "elsewhere",
        )],
    );
    assert!(roots.entries().is_empty());
}

#[test]
fn protected_images_fail_closed() {
    let mut protected = ProtectedImages::none();
    assert!(protected
        .retention(StoreKind::Docker, ["awman-web:latest"])
        .is_none());

    protected.protect(
        StoreKind::Apple,
        ["awman-web:latest", "sha256:1"],
        "resumable workflow 3f2a",
    );
    let kept = protected
        .retention(StoreKind::Apple, ["awman-renamed:latest", "sha256:1"])
        .expect("matched by digest");
    assert_eq!(kept.kind, RetainKind::EnabledBuilderSource);
    assert_eq!(
        kept.detail,
        "enabled builder source for resumable workflow 3f2a"
    );
    // Another store's image of the same name is not protected by it.
    assert!(protected
        .retention(StoreKind::Docker, ["sha256:1"])
        .is_none());

    protected.protect_store(StoreKind::Docker, "builder configuration is unreadable");
    let whole = protected
        .retention(StoreKind::Docker, ["anything"])
        .expect("whole store");
    assert_eq!(whole.kind, RetainKind::UnknownReference);
    assert!(whole.detail.contains("builder configuration is unreadable"));
}

#[test]
fn the_inventory_round_trips() {
    let mut roots = complete_for(RootKind::Image);
    roots.record_complete(
        RootSource::Projects,
        vec![image(RootSource::Projects, &["a"], "project a").family("awman-a")],
    );
    roots.record_unknown_kind(RootSource::Worktrees, RootKind::Worktree, "x");
    let json = serde_json::to_string(&roots).expect("serialize");
    assert_eq!(
        serde_json::from_str::<ReferenceRoots>(&json).expect("round trip"),
        roots
    );
    // Nothing on the wire means nothing is known.
    let empty: ReferenceRoots = serde_json::from_str("{}").expect("defaults");
    assert_eq!(empty, ReferenceRoots::unknown());
}
