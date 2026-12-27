//! Image evidence, tagging and verification through the production driver
//! against the fault world, and proof that an attempt without images keeps
//! the exact files it had before images existed.

use super::timing_tests::{Release, VERSION};
use crate::release::evidence::Seal;
use crate::release::forge_dir::Store;
use crate::release::journal::Journal;
use serde_json::Value;

const CODEX: &str = "ghcr.io/prettysmartdev/awman-codex";

fn count(r: &Release, prefix: &str) -> usize {
    r.dir
        .load()
        .calls
        .iter()
        .filter(|c| c.starts_with(prefix))
        .count()
}
fn json(r: &Release, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(r.state(file)).unwrap()).unwrap()
}
/// One failing step or damaged record: the attempt stops, and nothing is
/// sealed, tagged or published.
fn never_sealed(id: &str, script: impl FnOnce(&mut Store), code: &str, message: &str) {
    let r = Release::new(id);
    r.dir.with(script);
    let e = r.run().unwrap_err();
    assert_eq!(e.code, code, "{}", e.message);
    assert!(e.message.contains(message), "{}", e.message);
    let s = r.dir.load();
    assert!(s.releases.is_empty() && s.tags.is_empty());
    assert_eq!(count(&r, "tag-image "), 0);
    assert_eq!(count(&r, "rerun "), 0);
}
fn fail(kind: &'static str) -> impl FnOnce(&mut Store) {
    move |s| {
        s.script.images.fail.insert(1, kind.into());
    }
}
fn damage(kind: &'static str) -> impl FnOnce(&mut Store) {
    move |s| s.script.images.missing = Some(kind.into())
}

#[test]
fn a_failed_image_test_is_a_product_failure() {
    never_sealed(
        "release::images::test_failed",
        fail("test"),
        "build-failed",
        "Test the image",
    );
}

#[test]
fn a_failure_beside_the_push_is_a_product_failure() {
    never_sealed(
        "release::images::publish_failed",
        fail("publish"),
        "build-failed",
        "Assemble the index",
    );
}

#[test]
fn a_record_without_attestation_never_seals() {
    never_sealed(
        "release::images::unattested",
        damage("attestation"),
        "image-evidence-invalid",
        "attestation",
    );
}

#[test]
fn a_record_of_another_commit_never_seals() {
    never_sealed(
        "release::images::other_commit",
        damage("commit"),
        "image-evidence-invalid",
        "another commit",
    );
}

#[test]
fn a_digest_the_registry_does_not_serve_never_seals() {
    never_sealed(
        "release::images::wrong_digest",
        damage("digest"),
        "image-evidence-invalid",
        "does not serve",
    );
}

#[test]
fn preflight_names_every_unreadable_package() {
    let r = Release::new("release::images::private");
    r.dir.with(|s| {
        s.packages.get_mut(CODEX).unwrap().public = false;
        s.packages.remove("ghcr.io/prettysmartdev/awman-base");
    });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "image-package-unavailable", "{}", e.message);
    for name in ["awman-codex", "awman-base"] {
        assert!(e.message.contains(name), "{}", e.message);
    }
    assert!(!e.message.contains("awman-opencode"), "{}", e.message);
    assert_eq!(count(&r, "dispatch "), 0);
}

#[test]
fn preflight_refuses_a_version_tag_that_already_exists() {
    let r = Release::new("release::images::taken");
    r.dir.with(|s| {
        let p = s.packages.get_mut(CODEX).unwrap();
        p.tags.insert(VERSION.into(), p.tags["nightly"].clone());
    });
    assert_eq!(r.run().unwrap_err().code, "version-taken");
    assert_eq!(count(&r, "dispatch "), 0);
}

/// A foreign tag appears after preflight: it is never moved, the release is
/// not published, and running again does not change that.
#[test]
fn a_foreign_digest_under_the_version_tag_is_refused() {
    let r = Release::new("release::images::foreign");
    r.fault("checkpoint:tag", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    let foreign = format!("sha256:{}", "7".repeat(64));
    r.dir.with(|s| {
        let p = s.packages.get_mut(CODEX).unwrap();
        p.tags.insert(VERSION.into(), foreign.clone());
    });
    for _ in 0..2 {
        let e = r.resume().unwrap_err();
        assert_eq!(e.code, "image-tag-foreign", "{}", e.message);
    }
    let s = r.dir.load();
    assert_eq!(s.packages[CODEX].tags[VERSION], foreign);
    assert!(s.releases[0].draft);
    assert_eq!(count(&r, "dispatch images-tag.yml "), 0);
}

/// The Git tag exists from an earlier invocation, so its own guard no longer
/// runs. Tagging images must still check the draft against the seal.
#[test]
fn image_tagging_checks_the_draft_even_when_the_git_tag_exists() {
    let r = Release::new("release::images::guard");
    r.dir.with(|s| {
        s.script.images_tag.fail.insert(1, "partial".into());
    });
    assert_eq!(r.run().unwrap_err().code, "image-tag-failed");
    r.dir.with(|s| {
        s.releases[0].assets.pop();
    });
    r.resume().unwrap_err();
    assert_eq!(count(&r, "dispatch images-tag.yml "), 1);
}

/// The last anonymous proof, called directly: the finished `tag` phase would
/// notice these changes first when the driver resumes.
#[test]
fn verification_needs_the_sealed_digest_from_an_anonymous_reader() {
    let r = Release::new("release::images::verify");
    // Reads so far: three packages each in preflight, collect, before and
    // after tagging. The thirteenth is the first of the verification.
    for nth in 13..16 {
        r.fault("image_digest", nth, "error");
    }
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "verify-unavailable", "{}", e.message);
    assert!(!r.state("evidence/receipt.json").exists());
    assert!(!r.dir.load().releases[0].draft);
    r.resume().unwrap();
    let receipt = json(&r, "evidence/receipt.json");
    let seal = json(&r, "evidence/seal.json");
    for (got, sealed) in receipt["images"]
        .as_array()
        .unwrap()
        .iter()
        .zip(seal["images"].as_array().unwrap())
    {
        assert_eq!(got["outcome"], "verified");
        assert_eq!(got["index"], sealed["index"]);
    }
}

#[test]
fn a_tag_moved_after_publication_is_never_verified() {
    let r = Release::new("release::images::moved");
    r.fault("checkpoint:verify", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    r.dir.with(|s| {
        let p = s.packages.get_mut(CODEX).unwrap();
        p.tags.insert(VERSION.into(), p.tags["nightly"].clone());
    });
    assert_eq!(r.resume().unwrap_err().code, "image-tag-foreign");
    assert!(!r.state("evidence/receipt.json").exists());
}

#[test]
fn the_image_line_is_reported_without_being_required() {
    use crate::release::timing::{sample_report, REQUIREMENT_SET};
    let r = Release::new("release::images::timing");
    r.run().unwrap();
    let sample = r.sample();
    let names: Vec<_> = sample.intervals.iter().map(|i| i.event.as_str()).collect();
    for event in ["images.run", "images.tag", "images.verify"] {
        assert!(names.contains(&event), "{event}");
    }
    let report = sample_report(&sample);
    for key in ["images_run_ms", "images_tag_ms", "images_verify_ms"] {
        assert!(report.durations.contains_key(key), "{key}");
    }
    assert_eq!(REQUIREMENT_SET, "release-current-v4");
}

/// An attempt pinned before images existed: same command, no image work, and
/// no file that names images. Its seal re-serializes to the sealed bytes.
#[test]
fn an_attempt_without_images_seals_resumes_and_publishes_unchanged() {
    let r = Release::new("release::images::before");
    r.dir.with(|s| {
        for plan in s.plans.values_mut() {
            plan.as_object_mut().unwrap().remove("images");
        }
    });
    r.fault("checkpoint:confirm", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    let sealed = std::fs::read(r.state("evidence/seal.json")).unwrap();
    let seal: Seal = serde_json::from_slice(&sealed).unwrap();
    assert_eq!(seal.bytes(), sealed);
    r.resume().unwrap();
    assert_eq!(
        std::fs::read(r.state("evidence/seal.json")).unwrap(),
        sealed
    );
    let j: Journal = serde_json::from_value(json(&r, "state.json")).unwrap();
    assert_eq!(serde_json::to_value(&j).unwrap(), json(&r, "state.json"));
    for file in [
        "state.json",
        "plan.json",
        "evidence/seal.json",
        "evidence/release-evidence.json",
        "evidence/receipt.json",
    ] {
        let text = std::fs::read_to_string(r.state(file)).unwrap();
        assert!(
            !text.contains("image.") && !text.contains("\"images"),
            "{file}"
        );
    }
    let s = r.dir.load();
    let claim = &s.claims[VERSION].1["claim.json"];
    assert!(!claim.contains("images"), "{claim}");
    assert_eq!(count(&r, "dispatch images"), 0);
    assert!(!s.releases[0].draft);
}
