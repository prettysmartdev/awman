//! Image evidence, tagging and verification through the production driver
//! against the fault world, and proof that an attempt without images keeps
//! the exact files it had before images existed.

use super::timing_tests::{Release, VERSION};
use crate::release::evidence::Seal;
use crate::release::forge::Forge;
use crate::release::forge_dir::{Commit, DirForge, Store};
use crate::release::journal::Journal;
use serde_json::Value;

const CODEX: &str = "ghcr.io/prettysmartdev/awman-codex";
type Change = fn(&mut Store);
type Setup = fn(&Release);
const TAG_RUN: &str = "dispatch images-tag.yml ";
const DRY_RUN: &str = "dry-run images-tag.yml ";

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
/// Someone lands a commit with another publication policy on main.
fn move_policy(s: &mut Store) {
    let (next, main) = ("4".repeat(40), s.refs["heads/main"].clone());
    let mut plan = s.plans["default"].clone();
    plan["policy_sha256"] = "9".repeat(64).into();
    s.source.commits.insert(
        next.clone(),
        Commit {
            tree: "d".repeat(40),
            parents: vec![main],
            files: Default::default(),
        },
    );
    s.source.remote_only.insert(next.clone());
    s.refs.insert("heads/main".into(), next.clone());
    s.plans.insert(next, plan);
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
        fail("product"),
        "image-build-failed",
        "Build, test in the image and export",
    );
}

#[test]
fn a_failure_beside_the_push_is_a_product_failure() {
    never_sealed(
        "release::images::publish_failed",
        fail("publish"),
        "image-build-failed",
        "Check the accepted archives, join the platforms and write the record",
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
        "image-package-unavailable",
        "nobody without a login can read",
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
    for event in [
        "images.run",
        "images.tag-check",
        "images.tag",
        "images.verify",
    ] {
        assert!(names.contains(&event), "{event}");
    }
    let report = sample_report(&sample);
    for key in [
        "images_run_ms",
        "images_tag_check_ms",
        "images_tag_ms",
        "images_verify_ms",
    ] {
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
    assert_eq!(count(&r, DRY_RUN), 0);
    assert!(!s.releases[0].draft);
}

/// `accept`, `publish` and `verdict` run after a lost builder and fail for
/// want of its image. The lost builder decides: one automatic rerun.
fn a_lost_builder_is_rerun_once(kind: &'static str) {
    let r = Release::new(&format!("release::images::lost_{kind}"));
    r.dir.with(fail(kind));
    r.run().unwrap();
    assert_eq!(count(&r, "rerun "), 1, "{kind}");
    assert_eq!(count(&r, "dispatch images.yml "), 1, "{kind}");
}

#[test]
fn an_image_builder_lost_to_infrastructure_is_rerun_once() {
    a_lost_builder_is_rerun_once("infra");
}

#[test]
fn a_cancelled_image_builder_is_rerun_once() {
    a_lost_builder_is_rerun_once("cancelled");
}

#[test]
fn an_image_builder_lost_at_the_sbom_attestation_is_rerun_once() {
    a_lost_builder_is_rerun_once("sbom-attestation");
}

#[test]
fn an_image_builder_lost_twice_stops_as_infrastructure() {
    let r = Release::new("release::images::lost_twice");
    r.dir.with(|s| {
        s.script.images.fail.insert(1, "infra".into());
        s.script.images.fail.insert(2, "infra".into());
    });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "build-infrastructure", "{}", e.message);
    assert!(e.message.contains("retry exhausted"), "{}", e.message);
    assert_eq!(count(&r, "rerun "), 1);
}

/// A build that ran into its time limit may do so again: no blind rerun, and
/// no blame on the jobs that found nothing to test.
#[test]
fn an_image_builder_over_its_time_limit_is_not_rerun() {
    never_sealed(
        "release::images::timed_out",
        fail("timed_out"),
        "build-infrastructure",
        "without a classifiable cause",
    );
}

#[test]
fn an_image_that_awman_refuses_is_a_product_failure() {
    never_sealed(
        "release::images::refused",
        fail("accept"),
        "image-build-failed",
        "awman accepts the images",
    );
}

#[test]
fn a_rerun_of_the_failed_image_jobs_is_picked_up_by_the_same_command() {
    let r = Release::new("release::images::rerun_by_hand");
    r.dir.with(fail("product"));
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "image-build-failed");
    assert!(e.remedy.contains("re-run the failed jobs"), "{}", e.remedy);
    let id = json(&r, "state.json")["images_run"]["dispatch"]["run_id"].clone();
    let forge = DirForge { dir: r.dir.clone() };
    forge.rerun_failed(id.as_u64().unwrap()).unwrap();
    r.resume().unwrap();
    assert_eq!(count(&r, "dispatch images.yml "), 1);
    assert_eq!(json(&r, "state.json")["images_run"]["run_attempt"], 2);
}

/// Killed after each record is saved. The attempt number is in place before
/// the first one, so the sealed evidence never lacks it.
fn a_kill_keeps_the_finished_records(nth: u32) {
    let r = Release::new(&format!("release::images::record_killed_{nth}"));
    r.fault("verify_image_attestation", nth, "crash");
    assert_eq!(r.run().unwrap_err().code, "killed");
    let j = json(&r, "state.json");
    let saved = j["images"].as_object().map_or(0, |i| i.len());
    assert_eq!(saved, nth as usize - 1);
    if saved > 0 {
        assert_eq!(j["images_run"]["run_attempt"], 1);
    }
    r.resume().unwrap();
    let evidence = std::fs::read_to_string(r.state("evidence/release-evidence.json")).unwrap();
    assert!(!evidence.contains("\"run_attempt\": 0"), "{evidence}");
}

#[test]
fn a_kill_after_no_image_record_is_recovered() {
    a_kill_keeps_the_finished_records(1);
}

#[test]
fn a_kill_after_the_first_image_record_keeps_it() {
    a_kill_keeps_the_finished_records(2);
}

#[test]
fn a_kill_after_the_second_image_record_keeps_both() {
    a_kill_keeps_the_finished_records(3);
}

/// A pushed digest can take a moment to be readable without a login.
#[test]
fn a_package_private_after_the_push_blocks_and_recovers() {
    let r = Release::new("release::images::private_after_push");
    r.fault("checkpoint:collect", 1, "error");
    let public = |yes| {
        r.dir
            .with(|s| s.packages.get_mut(CODEX).unwrap().public = yes)
    };
    r.dir.with(|s| s.script.images.run_s = 3000);
    assert_eq!(r.run().unwrap_err().code, "network");
    public(false);
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "image-package-unavailable", "{}", e.message);
    public(true);
    r.resume().unwrap();
    assert_eq!(count(&r, "dispatch images.yml "), 1);
}

#[test]
fn the_tagging_job_is_exercised_on_the_sealed_images_before_the_confirmation() {
    let r = Release::new("release::images::dry_run");
    r.dir.with(|s| s.script.confirm = false);
    assert_eq!(r.run().unwrap_err().code, "not-confirmed");
    assert_eq!((count(&r, DRY_RUN), count(&r, TAG_RUN)), (1, 0));
    let s = r.dir.load();
    assert!(s.tags.is_empty());
    let run = s
        .runs
        .iter()
        .find(|x| x.inputs.contains_key("dry_run"))
        .unwrap();
    let j = json(&r, "state.json");
    assert_eq!(run.inputs["seal_sha256"], j["release"]["seal_sha256"]);
    assert_eq!(
        run.inputs["state_branch"],
        format!("awman-release-state/{VERSION}")
    );
    r.dir.with(|s| s.script.confirm = true);
    r.resume().unwrap();
    assert_eq!((count(&r, DRY_RUN), count(&r, TAG_RUN)), (1, 1));
}

/// Nothing irreversible has happened when the dry run fails, and the same
/// command tries it again.
fn a_dry_run_failure_stops_before_the_confirmation(kind: &str) {
    let r = Release::new(&format!("release::images::dry_run_{kind}"));
    r.dir.with(|s| {
        s.script.images_tag_check.fail.insert(1, kind.into());
    });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "image-tag-check-failed", "{}", e.message);
    assert!(!e.remedy.contains("SUPERSEDE"), "{}", e.remedy);
    assert!(r.dir.load().tags.is_empty());
    assert_eq!(count(&r, "confirm"), 0);
    r.resume().unwrap();
    assert_eq!((count(&r, DRY_RUN), count(&r, TAG_RUN)), (2, 1));
}

#[test]
fn a_failed_dry_run_stops_before_the_confirmation() {
    a_dry_run_failure_stops_before_the_confirmation("product");
}

#[test]
fn a_dry_run_that_never_starts_stops_before_the_confirmation() {
    a_dry_run_failure_stops_before_the_confirmation("startup");
}

#[test]
fn a_dry_run_that_github_refuses_is_recovered() {
    let r = Release::new("release::images::dry_run_refused");
    r.dir
        .with(|s| s.script.reject_dispatch = Some("images-tag.yml:dry-run".into()));
    assert_eq!(r.run().unwrap_err().code, "image-tag-check-failed");
    r.dir.with(|s| s.script.reject_dispatch = None);
    r.resume().unwrap();
}

#[test]
fn a_dry_run_dispatched_by_a_killed_driver_is_recovered() {
    let r = Release::new("release::images::dry_run_killed");
    r.fault("dispatch:images-tag.yml:dry-run", 1, "crash-after-commit");
    assert_eq!(r.run().unwrap_err().code, "killed");
    r.resume().unwrap();
    assert_eq!(count(&r, DRY_RUN), 1);
}

/// The release branch is no longer needed once R has landed.
#[test]
fn images_are_tagged_after_the_release_branch_is_deleted() {
    let r = Release::new("release::images::branch_deleted");
    r.dir.with(|s| {
        s.script.images_tag.fail.insert(1, "partial".into());
    });
    assert_eq!(r.run().unwrap_err().code, "image-tag-failed");
    r.dir.with(|s| {
        s.refs.remove(&format!("heads/release/{VERSION}")).unwrap();
    });
    r.resume().unwrap();
    assert_eq!(count(&r, TAG_RUN), 2);
}

/// Each way the tagging run can go missing after the Git tag: the release
/// stays a draft, and the same command finishes it.
fn a_missing_tagging_run_is_recovered(code: &str, setup: Setup, repair: Change) {
    let r = Release::new(&format!("release::images::tag_{code}"));
    setup(&r);
    let e = r.run().unwrap_err();
    assert_eq!(e.code, code, "{}", e.message);
    assert!(!e.remedy.contains("SUPERSEDE"), "{}", e.remedy);
    let s = r.dir.load();
    assert!(s.tags.contains_key(VERSION) && s.releases[0].draft);
    r.dir.with(repair);
    r.resume().unwrap();
    assert_eq!(count(&r, TAG_RUN), 1, "{code}");
}

#[test]
fn a_tagging_run_that_never_shows_is_recovered() {
    a_missing_tagging_run_is_recovered(
        "dispatch-uncertain",
        |r| r.fault("dispatch:images-tag.yml", 1, "error"),
        |_| {},
    );
}

#[test]
fn a_tagging_run_that_never_ends_is_recovered() {
    a_missing_tagging_run_is_recovered(
        "timeout",
        |r| r.dir.with(|s| s.script.images_tag.run_s = 2400),
        |_| {},
    );
}

#[test]
fn a_refused_tagging_run_is_recovered() {
    a_missing_tagging_run_is_recovered(
        "image-tag-failed",
        |r| {
            r.dir
                .with(|s| s.script.reject_dispatch = Some("images-tag.yml".into()))
        },
        |s| s.script.reject_dispatch = None,
    );
}

/// The guard of the tag phase also holds between the Git tag and the image
/// tags: nothing more is written.
fn a_change_stops_the_remaining_image_tags(code: &str, change: Change) {
    let r = Release::new(&format!("release::images::guard_{code}"));
    r.dir.with(|s| {
        s.script.images_tag.fail.insert(1, "partial".into());
    });
    assert_eq!(r.run().unwrap_err().code, "image-tag-failed");
    r.dir.with(change);
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, code, "{}", e.message);
    assert_eq!((count(&r, TAG_RUN), count(&r, "tag-image ")), (1, 1));
    assert!(r.dir.load().releases[0].draft);
}

#[test]
fn expired_evidence_stops_the_remaining_image_tags() {
    a_change_stops_the_remaining_image_tags("evidence-expired", |s| {
        s.clock += chrono::Duration::days(15)
    });
}

#[test]
fn a_new_policy_stops_the_remaining_image_tags() {
    a_change_stops_the_remaining_image_tags("policy-changed", move_policy);
}

/// Published long ago, then one package turns private: that is all there is
/// to say, whatever the evidence age and the policy are by now.
#[test]
fn a_published_release_never_reports_an_unpublished_draft() {
    let r = Release::new("release::images::published_private");
    r.fault("checkpoint:verify", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    r.dir.with(|s| {
        s.clock += chrono::Duration::days(15);
        s.packages.get_mut(CODEX).unwrap().public = false;
        move_policy(s);
    });
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "verify-unavailable", "{}", e.message);
    assert!(e.message.contains(CODEX), "{}", e.message);
    assert!(!e.remedy.contains("draft"), "{}", e.remedy);
    r.dir
        .with(|s| s.packages.get_mut(CODEX).unwrap().public = true);
    r.resume().unwrap();
    assert_eq!(count(&r, TAG_RUN), 1);
}

/// An unreachable attestation service is retried, and says nothing about the
/// image; a missing attestation does.
#[test]
fn an_unreachable_attestation_service_is_retried() {
    let r = Release::new("release::images::attestation_unreachable");
    // One read per image in collect; the fourth is the first after publishing.
    for nth in 4..7 {
        r.fault("verify_image_attestation", nth, "error");
    }
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "verify-unavailable", "{}", e.message);
    r.resume().unwrap();
}

#[test]
fn a_missing_attestation_is_a_mismatch_of_the_image() {
    let r = Release::new("release::images::attestation_missing");
    r.fault("checkpoint:verify", 1, "error");
    r.run().unwrap_err();
    r.dir.with(|s| {
        s.attestations
            .retain(|subject, _| !subject.starts_with(CODEX));
    });
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "verify-mismatch", "{}", e.message);
}

#[test]
fn status_shows_every_planned_image_and_the_dry_run() {
    use crate::release::status::render;
    let r = Release::new("release::images::status");
    r.fault("verify_image_attestation", 2, "crash");
    r.run().unwrap_err();
    let show = || {
        let j: Journal = serde_json::from_value(json(&r, "state.json")).unwrap();
        let planned: Vec<String> = json(&r, "plan.json")["images"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect();
        render(&j, &planned, None, Err("none".into()))
    };
    let text = show();
    assert_eq!(text.matches("  image awman-").count(), 3, "{text}");
    assert_eq!(text.matches(": pending (run ").count(), 2, "{text}");
    r.resume().unwrap();
    let text = show();
    assert!(
        text.contains("image tagging dry run: passed (run "),
        "{text}"
    );
}

/// The transport steps are matched by name, so a renamed step would turn a
/// registry outage into a product failure.
#[test]
fn the_transport_steps_exist_in_the_committed_workflow() {
    let yaml = include_str!("../../../../.github/workflows/images.yml");
    for name in super::super::hosted::IMAGE_TRANSPORT_STEPS {
        assert!(yaml.contains(&format!("- name: {name}\n")), "{name}");
    }
}
