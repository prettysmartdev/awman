//! A release without an image that failed (`WITHOUT_IMAGES`), and the image
//! that follows it (`make release-image`), against the fault world.

use super::super::late;
use super::timing_tests::{Release, VERSION};
use crate::release::error::Step;
use crate::release::evidence::{LateImage, Seal};
use crate::release::forge::Forge;
use crate::release::forge_dir::{DirForge, Store};
use crate::release::journal::Journal;
use crate::release::run::Options;
use serde_json::Value;

const CODEX: &str = "awman-codex";
const REPO: &str = "ghcr.io/prettysmartdev/awman-codex";
const LATE_FILE: &str = "late-image-awman-codex.json";
type Setup = fn(&Release);

fn count(r: &Release, prefix: &str) -> usize {
    let s = r.dir.load();
    s.calls.iter().filter(|c| c.starts_with(prefix)).count()
}
fn json(r: &Release, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(r.state(file)).unwrap()).unwrap()
}
fn without(r: &Release, names: &[&str]) -> Step {
    r.dir.with(|s| s.clock += awman_time::Duration::seconds(60));
    r.run_with(|o: &mut Options| o.without_images = names.iter().map(|n| n.to_string()).collect())
}
/// The first image run fails for awman-codex.
fn failed(id: &str, kind: &str) -> Release {
    let r = Release::new(id);
    r.dir.with(|s| {
        s.script.images.fail.insert(1, kind.into());
    });
    r
}
fn stopped(id: &str) -> Release {
    let r = failed(id, "product");
    assert_eq!(r.run().unwrap_err().code, "image-build-failed");
    r
}
/// Published without awman-codex; its installer works again.
fn published(id: &str) -> Release {
    let r = stopped(id);
    without(&r, &[CODEX]).unwrap();
    r.dir.with(|s| s.script.images.fail.clear());
    r
}
fn follow(r: &Release) -> Step {
    follow_image(r, CODEX)
}
fn follow_image(r: &Release, image: &str) -> Step {
    late::run(
        &r.world,
        &late::Request {
            version: VERSION,
            image,
            canonical_repo: None,
            state_root: &r.dir.path.join("state"),
        },
    )
}
fn tag_of(s: &Store) -> Option<String> {
    s.packages[REPO].tags.get(VERSION).cloned()
}
fn recorded(s: &Store) -> Option<LateImage> {
    let file = s.claims[VERSION].1.get(LATE_FILE)?;
    Some(serde_json::from_str(file).unwrap())
}

#[test]
fn a_release_goes_out_without_the_named_failed_image_and_says_so_everywhere() {
    let r = failed("release::late::chosen", "product");
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "image-build-failed", "{}", e.message);
    assert!(
        e.remedy
            .contains("add WITHOUT_IMAGES=awman-codex to the command"),
        "{}",
        e.remedy
    );
    // The exact command never carries the choice.
    let command = e.remedy.split("make release").nth(1).unwrap();
    assert!(!command.contains("WITHOUT_IMAGES"), "{}", e.remedy);
    let status = || {
        let j: Journal = serde_json::from_value(json(&r, "state.json")).unwrap();
        crate::release::status::render(&j, &[CODEX.into()], None, Err("none".into()))
    };
    assert!(
        status().contains("WITHOUT_IMAGES=awman-codex"),
        "{}",
        status()
    );

    without(&r, &[CODEX]).unwrap();
    let s = r.dir.load();
    assert!(!s.releases[0].draft && tag_of(&s).is_none());
    assert_eq!(count(&r, "tag-image "), 2);
    assert_eq!(
        (count(&r, "dispatch images.yml "), count(&r, "rerun ")),
        (1, 0)
    );
    // One list, frozen everywhere.
    let seal = json(&r, "evidence/seal.json");
    let left = &seal["images_left_out"];
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(left[0]["name"], CODEX);
    let reason = left[0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("Build, test in the image and export"),
        "{reason}"
    );
    assert!(left[0]["at"].is_string());
    let claim: Value = serde_json::from_str(&s.claims[VERSION].1["claim.json"]).unwrap();
    for doc in [
        claim,
        json(&r, "state.json"),
        json(&r, "evidence/receipt.json"),
        json(&r, "evidence/release-evidence.json"),
    ] {
        assert_eq!(&doc["images_left_out"], left);
    }
    let evidence = json(&r, "evidence/release-evidence.json");
    assert_eq!(evidence["gates"]["image.awman-codex"], "left-out");
    let summary = std::fs::read_to_string(r.dir.path.join("last-summary.txt")).unwrap();
    for text in [
        "LEFT OUT: awman-codex gets no v0.15.0 image in this release",
        "make release-image VERSION=v0.15.0 IMAGE=awman-codex",
    ] {
        assert!(summary.contains(text), "{summary}");
    }
    assert!(
        status().contains("image awman-codex: LEFT OUT"),
        "{}",
        status()
    );
    let report = crate::release::timing::sample_report(&r.sample());
    assert_eq!(report.images_left_out, [CODEX]);
    // Nothing is left to do, with or without the option.
    r.resume().unwrap();
    without(&r, &[CODEX]).unwrap();
    assert_eq!(count(&r, "dispatch images"), 2);
}

/// An installer that awman's own checks refuse counts as failed too. So does
/// one that hangs or whose builder is lost twice (the next two tests).
#[test]
fn a_refused_build_can_be_left_out() {
    let r = failed("release::late::refused", "accept");
    assert_eq!(r.run().unwrap_err().code, "image-build-failed");
    without(&r, &[CODEX]).unwrap();
}

#[test]
fn a_twice_lost_build_can_be_left_out() {
    let r = failed("release::late::lost", "infra");
    r.dir.with(|s| {
        s.script.images.fail.insert(2, "infra".into());
    });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "build-infrastructure");
    assert!(
        e.remedy.contains("WITHOUT_IMAGES=awman-codex"),
        "{}",
        e.remedy
    );
    without(&r, &[CODEX]).unwrap();
    assert_eq!(count(&r, "rerun "), 1);
}

#[test]
fn a_hung_build_can_be_left_out() {
    let r = failed("release::late::hung", "timed_out");
    assert_eq!(r.run().unwrap_err().code, "build-infrastructure");
    without(&r, &[CODEX]).unwrap();
}

#[test]
fn every_other_choice_is_refused_and_records_nothing() {
    let r = stopped("release::late::refusals");
    for (name, why) in [
        ("awman-gemini", "not an image of this release"),
        ("awman-base", "never left out"),
        ("awman-opencode", "did not fail to build or test"),
    ] {
        let e = without(&r, &[CODEX, name]).unwrap_err();
        assert_eq!(e.code, "without-images-refused", "{}", e.message);
        assert!(e.message.contains(why), "{}", e.message);
        assert!(json(&r, "state.json").get("images_left_out").is_none());
    }
    // A plain run, with every prompt answered yes, never leaves anything out.
    assert_eq!(r.resume().unwrap_err().code, "image-build-failed");
    assert!(r.dir.load().releases.is_empty());
}

/// Built and accepted, but not pushed: that is no failed build.
#[test]
fn an_image_that_only_could_not_be_pushed_is_not_left_out() {
    let r = failed("release::late::push", "transport");
    r.dir.with(|s| {
        s.script.images.fail.insert(2, "transport".into());
    });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "build-infrastructure");
    assert!(!e.remedy.contains("WITHOUT_IMAGES"), "{}", e.remedy);
    let e = without(&r, &[CODEX]).unwrap_err();
    assert_eq!(e.code, "without-images-refused", "{}", e.message);
}

#[test]
fn a_choice_in_a_new_attempt_is_refused() {
    let r = failed("release::late::new", "product");
    assert_eq!(
        without(&r, &[CODEX]).unwrap_err().code,
        "without-images-refused"
    );
    assert_eq!(count(&r, "dispatch ") + count(&r, "claim "), 0);
}

fn a_choice_during_the_image_run_is_refused(id: &str, at: &str, why: &str) {
    let r = failed(&format!("release::late::{id}"), "product");
    r.dir.with(|s| s.script.images.run_s = 3000);
    r.fault(at, 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    let e = without(&r, &[CODEX]).unwrap_err();
    assert!(e.message.contains(why), "{}", e.message);
}

#[test]
fn a_choice_before_the_image_run_started_is_refused() {
    a_choice_during_the_image_run_is_refused("early", "checkpoint:dispatch", "has not started");
}

#[test]
fn a_choice_before_the_image_run_finished_is_refused() {
    a_choice_during_the_image_run_is_refused("running", "checkpoint:collect", "has not finished");
}

/// After the seal, and for an image that passed.
#[test]
fn a_choice_after_the_seal_is_refused() {
    let r = Release::new("release::late::sealed");
    r.fault("checkpoint:confirm", 1, "error");
    r.run().unwrap_err();
    let e = without(&r, &[CODEX]).unwrap_err();
    assert!(e.message.contains("sealed"), "{}", e.message);
}

#[test]
fn a_superseding_attempt_does_not_inherit_the_choice() {
    let r = stopped("release::late::supersede");
    r.fault("checkpoint:seal", 1, "error");
    assert_eq!(without(&r, &[CODEX]).unwrap_err().code, "network");
    assert!(json(&r, "state.json").get("images_left_out").is_some());
    let both = |o: &mut Options| {
        o.supersede = true;
        o.without_images = vec![CODEX.into()];
    };
    assert_eq!(r.run_with(both).unwrap_err().code, "without-images-refused");
    assert_eq!(json(&r, "state.json")["generation"], 1);
    // The new attempt fails in the same way and asks again.
    let e = r.run_with(|o| o.supersede = true).unwrap_err();
    assert_eq!(e.code, "image-build-failed", "{}", e.message);
    let j = json(&r, "state.json");
    assert_eq!(j["generation"], 2);
    assert!(j.get("images_left_out").is_none());
}

/// Killed around the recording of the choice: the same release comes out.
fn choice_survives_a_kill(effect: &str) {
    let r = stopped(&format!("release::late::kill_{effect}"));
    // The next claim write is the one that records the choice.
    fault_next(&r, "write_claim", effect);
    assert_eq!(without(&r, &[CODEX]).unwrap_err().code, "killed");
    // Recorded: the option is not needed again.
    r.resume().unwrap();
    assert_eq!(
        json(&r, "evidence/receipt.json")["images_left_out"][0]["name"],
        CODEX
    );
}

#[test]
fn the_choice_survives_a_kill_before_it_is_recorded() {
    choice_survives_a_kill("crash");
}

#[test]
fn the_choice_survives_a_kill_after_it_is_recorded() {
    choice_survives_a_kill("crash-after-commit");
}

/// The journal lost after the seal: the same release comes out.
#[test]
fn the_recorded_choice_survives_a_lost_journal() {
    let r = stopped("release::late::journal_lost");
    r.fault("checkpoint:confirm", 1, "error");
    assert_eq!(without(&r, &[CODEX]).unwrap_err().code, "network");
    std::fs::remove_file(r.state("state.json")).unwrap();
    r.resume().unwrap();
    assert_eq!(json(&r, "state.json")["images_left_out"][0]["name"], CODEX);
}

#[test]
fn the_left_out_image_follows_at_the_git_tag_once() {
    let r = published("release::late::follows");
    let sealed = r.dir.load().claims[VERSION].1["seal.json"].clone();
    follow(&r).unwrap();
    let s = r.dir.load();
    let late = recorded(&s).unwrap();
    assert_eq!(tag_of(&s), Some(late.index.clone()));
    assert_eq!(late.agent_version.as_deref(), Some("1.2.3"));
    let run = s.runs.iter().find(|x| x.info.id == late.run_id).unwrap();
    assert_eq!(
        (run.inputs["mode"].as_str(), run.inputs["image"].as_str()),
        ("release", CODEX)
    );
    assert!(s
        .calls
        .iter()
        .any(|c| c.starts_with("dispatch images-tag.yml")));
    // Nothing else of the release changed, and other images were not built.
    assert_eq!(s.claims[VERSION].1["seal.json"], sealed);
    assert!(s.claims[VERSION].1.contains_key("plan.json"));
    assert_eq!(count(&r, "push-image "), 3);
    // Again: no new build, no new tag.
    let dispatched = count(&r, "dispatch ");
    follow(&r).unwrap();
    assert_eq!(count(&r, "dispatch "), dispatched);
    // The release command still finds its release complete.
    r.resume().unwrap();
    assert_eq!(recorded(&r.dir.load()).unwrap(), late);
}

/// A takeover rewrites the state branch; the late image stays recorded.
#[test]
fn a_takeover_keeps_the_late_image() {
    let r = published("release::late::takeover");
    follow(&r).unwrap();
    let late = recorded(&r.dir.load()).unwrap();
    let state = r.dir.path.join("state");
    let owner = std::fs::read_to_string(state.join("owner-id")).unwrap();
    std::fs::write(state.join("owner-id"), format!("{}\n", "a".repeat(32))).unwrap();
    r.run_with(|o| o.takeover = Some(owner.trim().into()))
        .unwrap();
    let s = r.dir.load();
    assert!(s.claims[VERSION].1["claim.json"].contains(&"a".repeat(32)));
    assert_eq!(recorded(&s), Some(late));
}

#[test]
fn only_an_image_that_a_published_release_left_out_can_follow() {
    let r = published("release::late::only");
    for image in ["awman-opencode", "awman-gemini", "awman-base"] {
        let e = follow_image(&r, image).unwrap_err();
        assert_eq!(e.code, "late-image-refused", "{}", e.message);
        assert!(e.message.contains("did not leave out"), "{}", e.message);
    }
    // Another seal under the Git tag, then no Git tag, then a draft.
    let whole = r.dir.load();
    type Damage = fn(&mut Store);
    let damages: [Damage; 3] = [
        |s| {
            s.tags.get_mut(VERSION).unwrap().message =
                format!("awman-release-seal: sha256:{}", "0".repeat(64))
        },
        |s| {
            s.tags.remove(VERSION);
        },
        |s| s.releases[0].draft = true,
    ];
    for damage in damages {
        r.dir.with(|s| {
            *s = whole.clone();
            damage(s);
        });
        let e = follow(&r).unwrap_err();
        assert_eq!(e.code, "late-image-refused", "{}", e.message);
    }
    assert_eq!(count(&r, "dispatch images.yml "), 1);
}

/// Every way to stop on the way: the same command finishes, with one recorded
/// digest under the tag.
/// One test per stop: each runs a whole release first, and together they
/// would not fit one test's time limit.
fn a_late_image_stopped_at(n: usize) {
    let stops: [(&str, &str, Setup); 8] = [
        ("late-image-build-failed", "still down", |r| {
            r.dir.with(|s| {
                s.script.images.fail.insert(1, "product".into());
            })
        }),
        ("killed", "after the build dispatch", |r| {
            fault_next(r, "dispatch:images.yml", "crash-after-commit")
        }),
        ("dispatch-uncertain", "build dispatch lost", |r| {
            fault_next(r, "dispatch:images.yml", "error")
        }),
        ("killed", "before the record", |r| {
            fault_next(r, "write_claim", "crash")
        }),
        ("network", "record response lost", |r| {
            fault_next(r, "write_claim", "error-after-commit")
        }),
        ("killed", "after the tag dispatch", |r| {
            fault_next(r, "dispatch:images-tag.yml", "crash-after-commit")
        }),
        ("late-image-tag-failed", "tag run failed", |r| {
            r.dir.with(|s| {
                // The release's own tagging run was the first.
                s.script.images_tag.fail.insert(2, "product".into());
            })
        }),
        ("image-package-unavailable", "private", |r| {
            r.dir
                .with(|s| s.packages.get_mut(REPO).unwrap().public = false)
        }),
    ];
    {
        let (code, what, setup) = stops[n];
        let r = published(&format!("release::late::stop_{n}"));
        setup(&r);
        let e = follow(&r).unwrap_err();
        assert_eq!(e.code, code, "{what}: {}", e.message);
        let again = "make release-image VERSION=v0.15.0 IMAGE=awman-codex";
        assert!(e.remedy.ends_with(again), "{what}: {}", e.remedy);
        assert_eq!(tag_of(&r.dir.load()), None, "{what}");
        let before = recorded(&r.dir.load());
        r.dir.with(|s| {
            s.script.images.fail.clear();
            s.packages.get_mut(REPO).unwrap().public = true;
        });
        follow(&r).unwrap_or_else(|e| panic!("{what}: {}: {}", e.code, e.message));
        let s = r.dir.load();
        let late = recorded(&s).unwrap();
        assert!(before.is_none_or(|b| b == late), "{what}");
        assert_eq!(tag_of(&s), Some(late.index), "{what}");
        let builds = if code == "late-image-build-failed" {
            3
        } else {
            2
        };
        assert_eq!(count(&r, "dispatch images.yml "), builds, "{what}");
    }
}
#[test]
fn a_late_image_whose_build_fails_again_is_finished_by_the_same_command() {
    a_late_image_stopped_at(0);
}
#[test]
fn a_late_image_killed_after_the_build_dispatch_is_finished_by_the_same_command() {
    a_late_image_stopped_at(1);
}
#[test]
fn a_late_image_with_a_lost_build_dispatch_is_finished_by_the_same_command() {
    a_late_image_stopped_at(2);
}
#[test]
fn a_late_image_killed_before_its_record_is_finished_by_the_same_command() {
    a_late_image_stopped_at(3);
}
#[test]
fn a_late_image_with_a_lost_record_response_is_finished_by_the_same_command() {
    a_late_image_stopped_at(4);
}
#[test]
fn a_late_image_killed_after_the_tag_dispatch_is_finished_by_the_same_command() {
    a_late_image_stopped_at(5);
}
#[test]
fn a_late_image_whose_tag_run_fails_is_finished_by_the_same_command() {
    a_late_image_stopped_at(6);
}
#[test]
fn a_late_image_in_a_private_package_is_finished_by_the_same_command() {
    a_late_image_stopped_at(7);
}
fn fault_next(r: &Release, op: &str, effect: &str) {
    let seen = r.dir.load().counters.get(op).copied().unwrap_or(0);
    r.fault(op, seen + 1, effect);
}

/// Another operator records a different build first: theirs stays.
#[test]
fn a_second_different_late_digest_is_refused() {
    let r = published("release::late::second");
    // Stop with a finished build and no record, then record another digest.
    fault_next(&r, "write_claim", "crash");
    assert_eq!(follow(&r).unwrap_err().code, "killed");
    let forge = DirForge { dir: r.dir.clone() };
    let other = format!("sha256:{}", "7".repeat(64));
    r.dir.with(|s| {
        let p = s.packages.get_mut(REPO).unwrap();
        p.tags.insert(VERSION.into(), other.clone());
    });
    // A tag that nothing records is not adopted.
    let e = follow(&r).unwrap_err();
    assert_eq!(e.code, "image-tag-foreign", "{}", e.message);
    r.dir.with(|s| {
        s.packages.get_mut(REPO).unwrap().tags.remove(VERSION);
    });
    follow(&r).unwrap();
    let first = recorded(&r.dir.load()).unwrap();

    let claim = forge.read_claim(VERSION).unwrap().unwrap();
    let second = LateImage {
        index: other,
        ..first.clone()
    };
    // A writer that read the branch before the first one was recorded.
    let mut stale = claim.clone();
    stale.files.remove(LATE_FILE);
    stale.oid = "0".repeat(40);
    let e = late::record_for_test(&r.world, stale, &second).unwrap_err();
    assert_eq!(e.code, "late-image-refused", "{}", e.message);
    assert!(e.message.contains(&first.index), "{}", e.message);
    assert_eq!(recorded(&r.dir.load()), Some(first));
}

/// The digest is only tagged when `images.yml` attested it for the release
/// commit. One release per test: a simulated release is slow without
/// optimisation.
fn a_late_image_with_damaged_evidence_is_refused(damage: &str, code: &str) {
    let r = published(&format!("release::late::damage_{damage}"));
    r.dir
        .with(|s| s.script.images.missing = Some(damage.into()));
    let e = follow(&r).unwrap_err();
    assert_eq!(e.code, code, "{}", e.message);
    let s = r.dir.load();
    assert!(recorded(&s).is_none() && tag_of(&s).is_none());
}
#[test]
fn a_late_image_without_an_attestation_is_never_recorded_or_tagged() {
    a_late_image_with_damaged_evidence_is_refused("attestation", "image-evidence-invalid");
}
#[test]
fn a_late_image_attested_for_another_commit_is_never_recorded_or_tagged() {
    a_late_image_with_damaged_evidence_is_refused("commit", "image-evidence-invalid");
}
#[test]
fn a_late_image_without_its_digest_is_never_recorded_or_tagged() {
    a_late_image_with_damaged_evidence_is_refused("digest", "image-package-unavailable");
}

/// A damaged file on the state branch is never used.
#[test]
fn a_damaged_late_image_record_is_never_used() {
    let r = published("release::late::other_file");
    follow(&r).unwrap();
    r.dir.with(|s| {
        let files = &mut s.claims.get_mut(VERSION).unwrap().1;
        let text = files[LATE_FILE].replace(VERSION, "v9.9.9");
        files.insert(LATE_FILE.into(), text);
    });
    assert_eq!(follow(&r).unwrap_err().code, "state-corrupt");
}

/// A seal from before this option keeps its bytes and so its digest.
#[test]
fn a_seal_without_left_out_images_does_not_name_them() {
    let r = Release::new("release::late::none");
    r.run().unwrap();
    for file in [
        "state.json",
        "evidence/seal.json",
        "evidence/receipt.json",
        "evidence/release-evidence.json",
    ] {
        let text = std::fs::read_to_string(r.state(file)).unwrap();
        assert!(!text.contains("left_out"), "{file}");
    }
    let bytes = std::fs::read(r.state("evidence/seal.json")).unwrap();
    let seal: Seal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(seal.bytes(), bytes);
    let e = follow(&r).unwrap_err();
    assert!(e.message.contains("it left out: nothing"), "{}", e.message);
}

/// The rule of what counts as failed reads job and step names.
#[test]
fn the_names_that_decide_what_failed_exist_in_the_committed_workflow() {
    let yaml = include_str!("../../../../.github/workflows/images.yml");
    let named = |f: fn(&str) -> String| f("${{ matrix.image }}");
    for line in [
        format!(
            "name: {}${{{{ matrix.platform.arch }}}})\n",
            named(super::super::images::build_job)
        ),
        format!("name: {}\n", named(super::super::images::publish_job)),
        format!("- name: {}\n", super::super::images::ACCEPTED_STEP),
    ] {
        assert!(yaml.contains(&line), "{line}");
    }
}
