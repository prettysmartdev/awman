//! `make release-rehearse` (design 6.1 layer 1, 6.2, 7.13): every scenario
//! runs the production driver (`run::run`) against a fresh fault world, in
//! process, with a virtual clock. A "killed" fault stops the driver exactly
//! where SIGKILL would; the next invocation builds a new world handle, as a
//! new process would. Virtual release durations are **modelled** from scripted
//! latencies; monotonic wall time around the driver is measured separately and
//! neither is wall-clock publication evidence.
//!
//! After every run the scenario's timing ledgers are analysed exactly as
//! `release timings` does (`rehearse_timing.rs`): each sample must be a
//! modelled `fault-world` sample that never yields a percentile, and the
//! release lineage must match the scenario's [`want`] entry (outcome,
//! COMPLETE/INCOMPLETE breakdown, attempt classification, recovery time and
//! the original decision kept across resumes). `--keep` retains each final
//! world under `OUT/worlds/<scenario>` for `release timings --ledger`.

use super::error::Stop;
use super::forge_dir::{self, Dir, Fault, Store};
use super::journal::StateRoot;
use super::run::{self, Options};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

#[path = "rehearse_timing.rs"]
pub mod timing;
pub use timing::Summary as TimingSummary;

pub const VERSION: &str = "v0.15.0";
pub const LINUX_HOST: &str = "build@kvm1";
/// Modelled preparation time between the decision and the first invocation.
pub const DECISION_LEAD_MINUTES: i64 = 3;
/// Modelled operator delay before each resumed invocation.
pub const RESUME_DELAY_MINUTES: i64 = 2;
const PLAN: &str = include_str!("../../tests/release_contract/fixtures/release-plan.json");

/// One invocation of `make release` and what it must end with.
pub struct Call {
    pub before: fn(&Path),
    pub opts: fn(&mut Options),
    /// `None` = success; otherwise the expected stop code.
    pub expect: Option<&'static str>,
}

pub struct Scenario {
    pub name: &'static str,
    pub setup: fn(&mut Store),
    pub calls: Vec<Call>,
    pub check: fn(&Path, &Store) -> Vec<String>,
}

fn nothing(_: &Path) {}
fn plain(_: &mut Options) {}
fn call(expect: Option<&'static str>) -> Call {
    Call {
        before: nothing,
        opts: plain,
        expect,
    }
}
fn count(s: &Store, prefix: &str) -> usize {
    s.calls.iter().filter(|c| c.starts_with(prefix)).count()
}
fn fault(op: &str, nth: u32, effect: &str) -> Fault {
    Fault {
        op: op.into(),
        nth,
        effect: effect.into(),
    }
}
fn published(s: &Store) -> bool {
    s.releases.iter().any(|r| r.tag == VERSION && !r.draft)
}
fn journal(world: &Path) -> Value {
    std::fs::read(world.join(format!("state/{VERSION}/state.json")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
fn expect(errors: &mut Vec<String>, ok: bool, what: &str) {
    if !ok {
        errors.push(what.to_string());
    }
}

/// CI gate and asset build runs; the image runs are counted separately.
fn ci_and_build_dispatches(s: &Store) -> usize {
    count(s, "dispatch ci.yml ") + count(s, "dispatch release.yml ")
}
/// Images of the current plan that have the version tag.
fn tagged_images(s: &Store) -> usize {
    s.packages
        .values()
        .filter(|p| p.tags.contains_key(VERSION))
        .count()
}
/// Every planned image was built in one run, and its version tag serves the
/// digest its record names.
fn images_complete(e: &mut Vec<String>, world: &Path, s: &Store) {
    let images = journal(world)["images"].clone();
    let planned = forge_dir::plan_for(s, &"2".repeat(40))["images"].clone();
    let planned = planned.as_array().map_or(0, Vec::len);
    expect(
        e,
        images.as_object().is_some_and(|i| i.len() == planned)
            && images.as_object().is_some_and(|i| {
                i.values().all(|r| {
                    let package = &s.packages[r["repository"].as_str().unwrap_or_default()];
                    package.tags.get(VERSION).map(String::as_str) == r["index"].as_str()
                })
            }),
        "an image version tag does not serve the recorded digest",
    );
    expect(
        e,
        count(s, "dispatch images.yml ") == 1,
        "the images were not built in exactly one run",
    );
    expect(
        e,
        count(s, "tag-image ") == planned,
        "an image tag was written more than once",
    );
}
fn tagged_once(w: &Path, s: &Store, tag_runs: usize) -> Vec<String> {
    let mut e = complete(w, s, 5);
    expect(
        &mut e,
        count(s, "dispatch images-tag.yml ") == tag_runs,
        &format!("expected {tag_runs} tagging runs"),
    );
    expect(
        &mut e,
        count(s, "dry-run images-tag.yml ") == 1,
        "the tagging job was not exercised exactly once",
    );
    expect(
        &mut e,
        count(s, "tag ") == 1,
        "the Git tag was touched again",
    );
    e
}
/// Stopped before the seal: no draft, no Git tag and no image tag.
fn unsealed(s: &Store) -> Vec<String> {
    let mut e = Vec::new();
    expect(
        &mut e,
        s.releases.is_empty() && s.tags.is_empty() && tagged_images(s) == 0,
        "something was sealed, tagged or published",
    );
    e
}
fn set_codex_public<const PUBLIC: bool>(w: &Path) {
    Dir {
        path: w.to_path_buf(),
    }
    .with(|s| {
        s.packages
            .get_mut("ghcr.io/prettysmartdev/awman-codex")
            .expect("seeded package")
            .public = PUBLIC;
    });
}

/// Default agent images (issue #204): a failure at each step of the image
/// path, driven through the same command as every other release fault.
fn image_scenarios() -> Vec<Scenario> {
    const TAG_DISPATCH: &str = "dispatch:images-tag.yml";
    vec![
        Scenario {
            name: "image-build-failed",
            setup: |s| {
                s.script.images.fail.insert(1, "product".into());
            },
            calls: vec![
                call(Some("image-build-failed")),
                call(Some("image-build-failed")),
            ],
            check: |_, s| {
                let mut e = unsealed(s);
                expect(
                    &mut e,
                    count(s, "rerun ") == 0 && count(s, "dispatch images.yml ") == 1,
                    "a failed image build was retried",
                );
                e
            },
        },
        Scenario {
            name: "image-left-out",
            // One installer is down: the operator names that image, and the
            // release goes out with the others.
            setup: |s| {
                s.script.images.fail.insert(1, "product".into());
            },
            calls: vec![
                call(Some("image-build-failed")),
                Call {
                    opts: |o| o.without_images = vec!["awman-codex".into()],
                    ..call(None)
                },
            ],
            check: |w, s| {
                let mut e = Vec::new();
                let left_out = journal(w)["images_left_out"][0]["name"].clone();
                expect(
                    &mut e,
                    published(s) && left_out == "awman-codex",
                    "not published, or the missing image is not recorded",
                );
                expect(
                    &mut e,
                    tagged_images(s) == 2
                        && !s.packages["ghcr.io/prettysmartdev/awman-codex"]
                            .tags
                            .contains_key(VERSION),
                    "the wrong images were tagged",
                );
                e
            },
        },
        Scenario {
            name: "image-push-transport",
            setup: |s| {
                s.script.images.fail.insert(1, "transport".into());
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = tagged_once(w, s, 1);
                expect(
                    &mut e,
                    count(s, "rerun ") == 1,
                    "a failed push was not rerun exactly once",
                );
                e
            },
        },
        Scenario {
            name: "image-builder-lost",
            // The accept, publish and verdict jobs fail after it.
            setup: |s| {
                s.script.images.fail.insert(1, "infra".into());
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = tagged_once(w, s, 1);
                expect(
                    &mut e,
                    count(s, "rerun ") == 1,
                    "a lost image builder was not rerun exactly once",
                );
                e
            },
        },
        Scenario {
            name: "image-package-private",
            setup: |s| {
                for p in s.packages.values_mut() {
                    p.public = false;
                }
            },
            calls: vec![call(Some("image-package-unavailable"))],
            check: |_, s| {
                let mut e = unsealed(s);
                expect(
                    &mut e,
                    count(s, "dispatch ") + count(s, "push ") + count(s, "claim ") == 0,
                    "work started before preflight passed",
                );
                e
            },
        },
        Scenario {
            name: "image-record-missing",
            setup: |s| s.script.images.missing = Some("record".into()),
            calls: vec![call(Some("image-evidence-invalid"))],
            check: |_, s| unsealed(s),
        },
        Scenario {
            name: "image-tag-check-failed",
            // The tagging job cannot run: found while the release can still
            // be abandoned.
            setup: |s| {
                s.script.images_tag_check.fail.insert(1, "product".into());
            },
            calls: vec![call(Some("image-tag-check-failed"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    s.tags.is_empty() && tagged_images(s) == 0 && !published(s),
                    "something irreversible happened",
                );
                expect(&mut e, count(s, "confirm") == 0, "a confirmation was asked");
                e
            },
        },
        Scenario {
            name: "image-tag-partial",
            // The first tagging run fails after one of the tags. The Git tag
            // is public by then; the same command writes only the rest.
            setup: |s| {
                s.script.images_tag.fail.insert(1, "partial".into());
            },
            calls: vec![call(Some("image-tag-failed")), call(None)],
            check: |w, s| tagged_once(w, s, 2),
        },
        Scenario {
            name: "image-tag-killed",
            // Killed right after the tagging run was sent: the resume waits
            // for that run instead of sending another.
            setup: |s| {
                s.script.images_tag.run_s = 300; // still running at the resume
                s.faults.push(fault(TAG_DISPATCH, 1, "crash-after-commit"));
            },
            calls: vec![call(Some("killed")), call(None)],
            check: |w, s| {
                let mut e = tagged_once(w, s, 1);
                expect(
                    &mut e,
                    count(s, "fault ") == 1 && tagged_images(s) == 3,
                    "not killed after the dispatch, or an image is untagged",
                );
                e
            },
        },
        Scenario {
            name: "image-tag-response-lost",
            setup: |s| s.faults.push(fault(TAG_DISPATCH, 1, "error-after-commit")),
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = tagged_once(w, s, 1);
                expect(&mut e, count(s, "fault ") == 1, "no response was lost");
                e
            },
        },
        Scenario {
            name: "image-verify-private",
            // Published, but one package is not public when it is verified.
            setup: |s| s.faults.push(fault("checkpoint:verify", 1, "error")),
            calls: vec![
                call(Some("network")),
                Call {
                    before: |w| {
                        set_codex_public::<false>(w);
                        assert!(!w
                            .join(format!("state/{VERSION}/evidence/receipt.json"))
                            .exists());
                    },
                    ..call(Some("verify-unavailable"))
                },
                Call {
                    before: |w| {
                        assert!(!w
                            .join(format!("state/{VERSION}/evidence/receipt.json"))
                            .exists());
                        set_codex_public::<true>(w);
                    },
                    ..call(None)
                },
            ],
            check: |w, s| tagged_once(w, s, 1),
        },
    ]
}
/// Publication completed with exactly the sealed bytes at R.
fn complete(world: &Path, s: &Store, dispatches: usize) -> Vec<String> {
    let mut e = Vec::new();
    expect(&mut e, published(s), "release is not published");
    expect(
        &mut e,
        s.tags
            .get(VERSION)
            .is_some_and(|t| t.commit == "2".repeat(40) && t.annotated),
        "tag does not point at R",
    );
    expect(
        &mut e,
        ci_and_build_dispatches(s) == dispatches,
        &format!(
            "expected {dispatches} CI and build dispatches, saw {}",
            ci_and_build_dispatches(s)
        ),
    );
    images_complete(&mut e, world, s);
    expect(
        &mut e,
        world
            .join(format!("state/{VERSION}/evidence/receipt.json"))
            .exists(),
        "no verification receipt",
    );
    // The published evidence asset, read back from the release itself.
    let dir = Dir {
        path: world.to_path_buf(),
    };
    let ev: Value = s
        .releases
        .iter()
        .filter(|r| r.tag == VERSION)
        .flat_map(|r| r.assets.iter())
        .find(|a| a.name == "release-evidence.json")
        .and_then(|a| s.asset_blobs.get(&a.id))
        .and_then(|b| serde_json::from_slice(&dir.blob(b)).ok())
        .unwrap_or(Value::Null);
    expect(
        &mut e,
        ev["assets"].as_array().map(|a| a.len()) == Some(4),
        "evidence does not list 4 assets",
    );
    expect(
        &mut e,
        ev["native"].as_object().is_some_and(|n| {
            n.len()
                == forge_dir::plan_for(s, &"2".repeat(40))["native"]
                    .as_array()
                    .unwrap()
                    .len()
                && n.values().all(|v| v["outcome"] == "passed")
        }),
        "evidence does not list every selected native pass",
    );
    expect(
        &mut e,
        ev["schema"] == 2
            && ev["native"].as_object().is_some_and(|n| n.len() == 4)
            && !ev.to_string().contains("sbx")
            && !s.calls.iter().any(|c| c.contains("sbx")),
        "unexpected release contract or host operation",
    );
    expect(
        &mut e,
        s.releases
            .iter()
            .filter(|r| r.tag == VERSION)
            .all(|r| r.assets.len() == 6),
        "release does not hold exactly 6 assets",
    );
    e
}

pub fn scenarios() -> Vec<Scenario> {
    let mut scenarios = vec![
        Scenario {
            name: "native-staging-collects-other-results",
            setup: |s| {
                s.script
                    .native
                    .entry("native.linux-x64".into())
                    .or_default()
                    .stage_s = 1500;
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                let ledger =
                    super::timing::load_ledgers(
                        &[w.join(format!("state/{VERSION}/timings.jsonl"))],
                    )
                    .unwrap();
                let at = |id: &str, event: &str| {
                    ledger
                        .events
                        .iter()
                        .find(|x| {
                            x.name() == event && x.input.binding.check_id.as_deref() == Some(id)
                        })
                        .and_then(|x| x.at())
                };
                let docker = at("native.linux-x64-docker", "check.result");
                let kvm = at("native.linux-x64", "check.start");
                expect(
                    &mut e,
                    docker.zip(kvm).is_some_and(|(d, k)| d < k),
                    "Docker result was not collected while KVM was staging",
                );
                expect(
                    &mut e,
                    count(s, "native-run native.linux-x64 ") == 1,
                    "staged check started more than once",
                );
                e
            },
        },
        Scenario {
            name: "runner-unacquired-retry-exhausted",
            setup: |s| {
                let mac = s.script.builds.get_mut("awman-macos-arm64").unwrap();
                mac.queue_s = 901;
                mac.run_s = 0;
                mac.fail.insert(1, "unacquired".into());
                mac.fail.insert(2, "unacquired".into());
            },
            calls: vec![call(Some("build-infrastructure"))],
            check: |w, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    count(s, "rerun ") == 1,
                    "acquisition retry was not bounded to one",
                );
                expect(
                    &mut e,
                    !published(s),
                    "unacquired runner licensed publication",
                );
                let ledger =
                    super::timing::load_ledgers(
                        &[w.join(format!("state/{VERSION}/timings.jsonl"))],
                    )
                    .unwrap();
                expect(
                    &mut e,
                    ledger
                        .events
                        .iter()
                        .any(|x| x.name() == "hosted.job.unacquired"),
                    "unacquired runner not recorded",
                );
                e
            },
        },
        Scenario {
            name: "clean",
            setup: |_| {},
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "confirm") == 1,
                    "confirmation not asked exactly once",
                );
                e
            },
        },
        Scenario {
            name: "clean-reuse",
            setup: |s| {
                s.runs.push(forge_dir::Run {
                    info: super::forge::RunInfo {
                        id: 900,
                        workflow: "ci.yml".into(),
                        title: "CI push".into(),
                        head_sha: "2".repeat(40),
                        event: "push".into(),
                        status: "completed".into(),
                        conclusion: Some("success".into()),
                        attempt: 1,
                        created: s.clock,
                        updated: s.clock,
                    },
                    attempt_started: s.clock,
                    materialized: true,
                    ..Default::default()
                });
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 4);
                expect(
                    &mut e,
                    journal(w)["ci"]["reused"] == true,
                    "CI was not reused",
                );
                e
            },
        },
        Scenario {
            name: "transient-ci",
            setup: |s| {
                s.script.ci.fail.insert(1, "infra".into());
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "rerun ") == 1,
                    "failed CI jobs were not rerun exactly once",
                );
                expect(
                    &mut e,
                    journal(w)["ci"]["run_attempt"] == 2,
                    "CI attempt is not 2",
                );
                e
            },
        },
        Scenario {
            name: "product-ci",
            setup: |s| {
                s.script.ci.fail.insert(1, "product".into());
                s.script.ci.fail.insert(2, "product".into());
            },
            calls: vec![call(Some("ci-failed")), call(Some("ci-failed"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    count(s, "rerun ") == 0,
                    "a product failure was retried",
                );
                expect(
                    &mut e,
                    ci_and_build_dispatches(s) == 5 && count(s, "dispatch images") == 1,
                    "resume dispatched again",
                );
                expect(
                    &mut e,
                    !published(s) && s.tags.is_empty(),
                    "something was published",
                );
                e
            },
        },
        Scenario {
            name: "build-startup-failure",
            setup: |s| {
                s.script
                    .builds
                    .get_mut("awman-linux-arm64")
                    .unwrap()
                    .fail
                    .insert(1, "startup".into());
            },
            calls: vec![call(Some("workflow-rejected"))],
            check: |w, s| {
                let mut e = Vec::new();
                let pinned = journal(w)["builds"]
                    .as_object()
                    .map(|b| {
                        b.values()
                            .filter(|v| v["dispatch"]["run_id"].is_u64())
                            .count()
                    })
                    .unwrap_or(0);
                expect(
                    &mut e,
                    pinned == 4,
                    "the other build runs were not kept pinned",
                );
                expect(
                    &mut e,
                    count(s, "cancel ") == 0,
                    "independent build runs were cancelled",
                );
                expect(&mut e, !published(s), "something was published");
                e
            },
        },
        Scenario {
            name: "host-unreachable-preflight",
            setup: |s| s.script.unreachable.push(LINUX_HOST.into()),
            calls: vec![call(Some("linux-host-unreachable"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    count(s, "dispatch ") == 0 && count(s, "push ") == 0,
                    "work started before preflight passed",
                );
                expect(
                    &mut e,
                    count(s, "claim ") == 0,
                    "a claim was created before preflight passed",
                );
                e
            },
        },
        Scenario {
            name: "host-lost-midway",
            setup: |s| {
                s.faults
                    .push(fault("native_run:native.linux-x64", 1, "error"))
            },
            calls: vec![call(Some("linux-host-unreachable")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "native-run native.macos-arm64 on") == 1,
                    "the macOS result was not reused",
                );
                expect(
                    &mut e,
                    count(s, "native-run native.linux-x64 on") == 2,
                    "the Linux check did not rerun exactly once",
                );
                e
            },
        },
        Scenario {
            name: "native-interrupted",
            setup: |s| {
                s.faults
                    .push(fault("native_run:native.macos-arm64", 1, "crash"))
            },
            calls: vec![call(Some("killed")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    s.calls
                        .iter()
                        .filter(|c| c.as_str() == "native-orphan-stopped native.macos-arm64")
                        .count()
                        == 1,
                    "the orphan was not stopped",
                );
                expect(
                    &mut e,
                    count(s, "native-run native.linux-x64 on") == 1,
                    "the passed Linux check reran",
                );
                expect(
                    &mut e,
                    count(s, "native-run native.macos-arm64 on") == 2,
                    "only the interrupted Mac check should restart",
                );
                e
            },
        },
        Scenario {
            name: "killed-before-claim",
            setup: |s| s.faults.push(fault("checkpoint:pin", 1, "crash")),
            calls: vec![call(Some("killed")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "claim v0.15.0 create") == 1,
                    "the claim was not created exactly once on resume",
                );
                e
            },
        },
        Scenario {
            name: "interrupted-collect",
            setup: |s| s.faults.push(fault("run", 4, "crash")),
            calls: vec![call(Some("killed")), call(None)],
            check: |w, s| complete(w, s, 5),
        },
        Scenario {
            name: "dispatch-response-lost",
            setup: |s| {
                s.faults
                    .push(fault("dispatch:release.yml", 2, "error-after-commit"))
            },
            calls: vec![call(None)],
            check: |w, s| complete(w, s, 5),
        },
        Scenario {
            name: "journal-lost",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: |w| {
                        let _ = std::fs::remove_dir_all(w.join(format!("state/{VERSION}")));
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| s.script.confirm = true);
                    },
                    opts: plain,
                    expect: None,
                },
            ],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "native-run") == 4,
                    "native checks reran after the seal",
                );
                e
            },
        },
        Scenario {
            name: "upload-partial",
            setup: |s| {
                s.faults
                    .push(fault("upload_asset", 2, "error-after-commit"));
                s.faults.push(fault("upload_asset", 3, "stub"));
            },
            calls: vec![call(Some("network")), call(Some("network")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "delete-asset") == 1,
                    "the owned stub was not replaced exactly once",
                );
                e
            },
        },
        Scenario {
            name: "tag-response-lost",
            setup: |s| s.faults.push(fault("create_tag", 1, "error-after-commit")),
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "tag ") == 1,
                    "the tag was created more than once",
                );
                e
            },
        },
        Scenario {
            name: "publish-retry",
            setup: |s| s.faults.push(fault("publish", 1, "error")),
            calls: vec![call(Some("publish-failed")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(&mut e, count(s, "tag ") == 1, "the tag was touched again");
                expect(
                    &mut e,
                    count(s, "native-run") == 4,
                    "promotion retry reran native checks",
                );
                e
            },
        },
        Scenario {
            name: "verify-retry",
            setup: |s| s.faults.push(fault("download_public", 4, "error")),
            calls: vec![call(None)],
            check: |w, s| complete(w, s, 5),
        },
        Scenario {
            name: "verify-mismatch",
            setup: |s| s.faults.push(fault("download_public", 4, "mismatch")),
            calls: vec![call(Some("verify-mismatch"))],
            check: |w, _| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !w.join(format!("state/{VERSION}/evidence/receipt.json"))
                        .exists(),
                    "a receipt was written for mismatched bytes",
                );
                e
            },
        },
        Scenario {
            name: "main-moved",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: move_main::<false>,
                    opts: plain,
                    expect: None,
                },
            ],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(&mut e, count(s, "merge main") == 1, "main was not merged");
                e
            },
        },
        Scenario {
            name: "main-moved-policy",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: move_main::<true>,
                    opts: plain,
                    expect: Some("policy-changed"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !published(s) && s.tags.is_empty(),
                    "published under a changed policy",
                );
                e
            },
        },
        Scenario {
            name: "main-conflict",
            setup: |s| {
                s.script.confirm = false;
                s.script.merge_conflict = true;
            },
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: move_main::<false>,
                    opts: plain,
                    expect: Some("land-conflict"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(&mut e, s.tags.is_empty(), "tagged before landing");
                e
            },
        },
        Scenario {
            name: "controller-checkout-changed",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: change_head,
                    opts: |o| o.supersede = true,
                    expect: Some("supersede-refused"),
                },
                Call {
                    before: confirm_yes,
                    opts: plain,
                    expect: None,
                },
            ],
            check: |w, s| complete(w, s, 5),
        },
        Scenario {
            name: "tag-elsewhere",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: |w| {
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| {
                            s.script.confirm = true;
                            s.tags.insert(
                                VERSION.into(),
                                super::forge::TagInfo {
                                    commit: "1".repeat(40),
                                    annotated: true,
                                    message: "other".into(),
                                },
                            );
                        })
                    },
                    opts: plain,
                    expect: Some("tag-foreign"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(&mut e, !published(s), "published despite a foreign tag");
                e
            },
        },
        Scenario {
            name: "missing-build-record",
            setup: |s| {
                s.script
                    .builds
                    .get_mut("awman-linux-amd64")
                    .unwrap()
                    .missing = Some("build.json".into())
            },
            calls: vec![call(Some("build-evidence-invalid"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(&mut e, !published(s), "published without build.json");
                e
            },
        },
        Scenario {
            name: "missing-native-test",
            setup: |s| {
                s.script
                    .native
                    .get_mut("native.linux-x64")
                    .unwrap()
                    .omit_test = true
            },
            calls: vec![call(Some("native-result-invalid"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !published(s) && s.releases.is_empty(),
                    "sealed without a complete native result",
                );
                e
            },
        },
        Scenario {
            name: "native-failed",
            setup: |s| {
                s.script
                    .native
                    .get_mut("native.macos-arm64")
                    .unwrap()
                    .outcome = Some("failed".into())
            },
            calls: vec![call(Some("native-failed")), call(Some("native-failed"))],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    count(s, "native-run native.macos-arm64 on") == 1,
                    "a failed native check was retried",
                );
                expect(
                    &mut e,
                    s.releases.is_empty(),
                    "a draft exists after a native failure",
                );
                e
            },
        },
        Scenario {
            name: "second-owner",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: |w| {
                        let _ = std::fs::rename(w.join("state"), w.join("state-first"));
                    },
                    opts: plain,
                    expect: Some("attempt-locked"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    count(s, "claim ") >= 1 && !published(s),
                    "a second owner mutated the release",
                );
                e
            },
        },
        // ── adversarial-review regressions ──────────────────────────────
        Scenario {
            name: "transport-step-retry",
            setup: |s| {
                s.source
                    .commits
                    .get_mut(&"2".repeat(40))
                    .unwrap()
                    .files
                    .insert(".github/workflows/release.yml".into(), RELEASE_YML.into());
                s.script
                    .builds
                    .get_mut("awman-linux-amd64")
                    .unwrap()
                    .fail
                    .insert(1, "transport".into());
            },
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "rerun ") == 1,
                    "a failed upload step was not retried once as infrastructure",
                );
                e
            },
        },
        Scenario {
            name: "hosted-evidence-lost",
            setup: |s| s.faults.push(fault("checkpoint:seal", 1, "crash")),
            calls: vec![
                call(Some("killed")),
                Call {
                    before: remove_hosted_evidence,
                    opts: plain,
                    expect: None,
                },
            ],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(&mut e, count(s, "rerun ") == 0, "hosted work was rerun");
                expect(
                    &mut e,
                    std::fs::read_dir(w.join(format!("state/{VERSION}/ci")))
                        .is_ok_and(|d| d.count() > 0),
                    "CI evidence was not re-verified from the pinned run",
                );
                e
            },
        },
        Scenario {
            name: "hosted-evidence-unrecoverable",
            setup: |s| s.faults.push(fault("checkpoint:seal", 1, "crash")),
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        remove_hosted_evidence(w);
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| s.artifacts.values_mut().for_each(|a| a.expired = true));
                    },
                    opts: plain,
                    expect: Some("hosted-evidence-missing"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    s.releases.is_empty() && s.tags.is_empty(),
                    "sealed without the hosted evidence",
                );
                e
            },
        },
        Scenario {
            name: "expired-journal-lost",
            setup: |s| s.faults.push(fault("checkpoint:confirm", 1, "crash")),
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        later(w, 30);
                        let _ = std::fs::remove_file(w.join(format!("state/{VERSION}/state.json")));
                    },
                    opts: plain,
                    expect: Some("evidence-expired"),
                },
            ],
            check: |w, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !published(s) && s.tags.is_empty(),
                    "stale evidence was published after the journal was rebuilt",
                );
                expect(
                    &mut e,
                    journal(w)["native"]
                        .as_object()
                        .is_some_and(|n| n.len() == 4),
                    "the rebuilt journal lost the sealed native records",
                );
                e
            },
        },
        Scenario {
            name: "expired-after-tag",
            setup: |s| s.faults.push(fault("checkpoint:publish", 1, "crash")),
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| later(w, 30),
                    opts: plain,
                    expect: Some("evidence-expired"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !published(s),
                    "stale evidence was published after tagging",
                );
                expect(&mut e, s.tags.contains_key(VERSION), "the tag was removed");
                e
            },
        },
        Scenario {
            name: "receipt-lost",
            setup: |_| {},
            calls: vec![
                call(None),
                Call {
                    before: |w| {
                        let _ = std::fs::remove_file(
                            w.join(format!("state/{VERSION}/evidence/receipt.json")),
                        );
                    },
                    opts: plain,
                    expect: None,
                },
            ],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(&mut e, count(s, "tag ") == 1, "the tag was touched again");
                e
            },
        },
        Scenario {
            name: "public-assets-lost",
            setup: |_| {},
            calls: vec![
                call(None),
                Call {
                    before: |w| {
                        let _ = std::fs::remove_file(
                            w.join(format!("state/{VERSION}/evidence/receipt.json")),
                        );
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| s.releases.iter_mut().for_each(|r| r.assets.clear()));
                    },
                    opts: plain,
                    expect: Some("seal-mismatch"),
                },
            ],
            check: |w, _| {
                let mut e = Vec::new();
                expect(
                    &mut e,
                    !w.join(format!("state/{VERSION}/evidence/receipt.json"))
                        .exists(),
                    "a receipt was written for a release without its assets",
                );
                e
            },
        },
        Scenario {
            name: "tag-annotation-lost",
            setup: |_| {},
            calls: vec![
                call(None),
                Call {
                    before: |w| {
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| {
                            let t = s.tags.get_mut(VERSION).unwrap();
                            t.annotated = false;
                            t.message.clear();
                        })
                    },
                    opts: plain,
                    expect: Some("tag-foreign"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(&mut e, count(s, "tag ") == 1, "the tag was rewritten");
                e
            },
        },
        Scenario {
            name: "merge-absorbs-policy",
            setup: |s| s.script.confirm = false,
            calls: vec![
                call(Some("not-confirmed")),
                Call {
                    before: |w| {
                        move_main::<false>(w);
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| s.script.merge_policy = Some("9".repeat(64)));
                    },
                    opts: plain,
                    expect: Some("policy-changed"),
                },
            ],
            check: |_, s| {
                let mut e = Vec::new();
                expect(&mut e, count(s, "merge main") == 1, "main was not merged");
                expect(
                    &mut e,
                    !published(s) && s.tags.is_empty(),
                    "tagged or published under a policy absorbed by the merge",
                );
                e
            },
        },
        Scenario {
            // A blocked Apple container service: the required Apple check
            // cannot pass, so nothing is sealed and no finish is timed.
            name: "apple-service-blocked",
            setup: |s| {
                let n = s.script.native.get_mut("native.macos-arm64-apple").unwrap();
                n.outcome = Some("blocked".into());
                n.reason_code = Some("apple-container-unavailable".into());
            },
            calls: vec![call(Some("native-blocked"))],
            check: |w, s| {
                let mut e = Vec::new();
                expect(&mut e, !published(s), "published without the Apple check");
                expect(
                    &mut e,
                    !w.join(format!("state/{VERSION}/evidence/receipt.json"))
                        .exists(),
                    "receipt without the Apple check",
                );
                e
            },
        },
        Scenario {
            // The driver dies after an upload is committed; before the resume
            // another actor rewrites that draft asset. The readback sees other
            // bytes, the seal stops and nothing is frozen or published.
            name: "seal-readback-conflict",
            setup: |s| {
                s.faults
                    .push(fault("upload_asset", 2, "crash-after-commit"))
            },
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        Dir {
                            path: w.to_path_buf(),
                        }
                        .with(|s| {
                            if let Some(a) = s
                                .releases
                                .iter_mut()
                                .filter(|r| r.tag == VERSION && r.draft)
                                .flat_map(|r| r.assets.iter_mut())
                                .find(|a| a.state == "uploaded")
                            {
                                a.digest = Some("f".repeat(64));
                            }
                        });
                    },
                    opts: plain,
                    expect: Some("upload-conflict"),
                },
            ],
            check: |w, s| {
                let mut e = Vec::new();
                expect(&mut e, !published(s), "published over a readback conflict");
                expect(
                    &mut e,
                    !w.join(format!("state/{VERSION}/evidence/receipt.json"))
                        .exists(),
                    "receipt over a readback conflict",
                );
                e
            },
        },
    ];
    scenarios.extend(super::native::rehearsal::scenarios());
    scenarios.extend(recovery_scenarios());
    scenarios.extend(image_scenarios());
    scenarios
}

/// How many times a sealed file was committed (`upload <name>` calls).
fn uploads_of(s: &Store, name: &str) -> usize {
    s.calls
        .iter()
        .filter(|c| *c == &format!("upload {name}"))
        .count()
}
/// The sealed file whose transfer hit the modelled deadline.
fn timed_out_upload(s: &Store) -> Option<String> {
    s.calls
        .iter()
        .find_map(|c| c.strip_prefix("upload-timeout ").map(str::to_string))
}
/// No sealed file appears twice on the release and none is incomplete.
fn no_duplicate_assets(e: &mut Vec<String>, s: &Store) {
    for r in s.releases.iter().filter(|r| r.tag == VERSION) {
        let mut names: Vec<_> = r.assets.iter().map(|a| a.name.as_str()).collect();
        names.sort();
        let n = names.len();
        names.dedup();
        expect(
            e,
            names.len() == n,
            "a sealed file is duplicated on the release",
        );
        expect(
            e,
            r.assets.iter().all(|a| a.state == "uploaded"),
            "an incomplete asset survived on the release",
        );
    }
}

/// WI 0112 section 4 recovery worlds that the original inventory lacked:
/// bounded transfer timeouts, a lost upload response after a timeout, and a
/// controller-only repair that reuses exact-commit evidence.
fn recovery_scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "upload-transfer-timeout",
            // The first sealed file's transfer stops at its deadline leaving
            // an owned incomplete stub; the same command reads back, deletes
            // only that stub and uploads once more.
            setup: |s| s.faults.push(fault("upload_asset", 1, "timeout-stub")),
            calls: vec![call(Some("network")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "upload-timeout ") == 1,
                    "the transfer deadline was not modelled exactly once",
                );
                expect(
                    &mut e,
                    count(s, "delete-asset") == 1,
                    "the owned stub was not replaced exactly once",
                );
                let name = timed_out_upload(s).unwrap_or_default();
                expect(
                    &mut e,
                    uploads_of(s, &name) == 1,
                    &format!(
                        "{name} was uploaded {} times after the timeout",
                        uploads_of(s, &name)
                    ),
                );
                expect(&mut e, count(s, "native-run") == 4, "a host check reran");
                expect(&mut e, count(s, "tag ") == 1, "the tag was touched again");
                no_duplicate_assets(&mut e, s);
                e
            },
        },
        Scenario {
            name: "upload-timeout-then-lost-response",
            // Timeout with nothing committed, then the retried upload commits
            // but its response is lost: the third call adopts the committed
            // bytes by name, size and digest and never uploads them again.
            setup: |s| {
                s.faults.push(fault("upload_asset", 1, "timeout"));
                s.faults
                    .push(fault("upload_asset", 2, "error-after-commit"));
            },
            calls: vec![call(Some("network")), call(Some("network")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                let name = timed_out_upload(s).unwrap_or_default();
                expect(
                    &mut e,
                    uploads_of(s, &name) == 1,
                    &format!(
                        "{name} committed {} times (the lost response must be adopted)",
                        uploads_of(s, &name)
                    ),
                );
                expect(
                    &mut e,
                    count(s, "delete-asset") == 0,
                    "a verified committed asset was deleted",
                );
                no_duplicate_assets(&mut e, s);
                e
            },
        },
        Scenario {
            name: "controller-repair-reuses-evidence",
            // The controller's in-process CI verifier loses a dependency after
            // the hosted run finished. Repairing only the controller resumes
            // on the same commit and run: completed evidence is reused, owned
            // in-flight checks are stopped and retried, and CI is reverified.
            setup: |s| s.faults.push(fault("verify_ci", 1, "tool-missing")),
            calls: vec![call(Some("tool-missing")), call(None)],
            check: |w, s| {
                let mut e = complete(w, s, 5);
                expect(
                    &mut e,
                    count(s, "verify-ci-failed ") == 1 && count(s, "verify-ci ") >= 1,
                    "the repaired controller did not re-verify the same CI run",
                );
                expect(
                    &mut e,
                    count(s, "rerun ") == 0,
                    "a controller repair reran hosted jobs",
                );
                for id in [
                    "native.macos-arm64",
                    "native.macos-arm64-apple",
                    "native.linux-x64",
                    "native.linux-x64-docker",
                ] {
                    let run = format!("native-run {id} on ");
                    let orphan = format!("native-orphan-stopped {id}");
                    let events: Vec<_> = s
                        .calls
                        .iter()
                        .filter_map(|entry| {
                            if entry.starts_with(&run) {
                                Some("run")
                            } else if entry == &orphan {
                                Some("orphan")
                            } else {
                                None
                            }
                        })
                        .collect();
                    expect(
                        &mut e,
                        events == ["run"] || events == ["run", "orphan", "run"],
                        &format!("{id} did not reuse completed evidence or recover its owned orphan: {events:?}"),
                    );
                }
                e
            },
        },
    ]
}

/// The release workflow's transport steps as the classifier reads them at R.
const RELEASE_YML: &str = "jobs:\n  validate:\n    steps:\n      - name: Smoke\n        run: cargo xtask smoke\n      - name: Validated release asset\n        uses: actions/upload-artifact@v7\n";

/// Delete the retained hosted proof the seal depends on (verified CI JSON
/// and every `build.json` and `image.json`), keeping the journal.
fn remove_hosted_evidence(w: &Path) {
    let state = w.join(format!("state/{VERSION}"));
    if let Ok(d) = std::fs::read_dir(state.join("ci")) {
        for f in d.flatten() {
            let _ = std::fs::remove_file(f.path());
        }
    }
    if let Ok(d) = std::fs::read_dir(state.join("evidence/images")) {
        for f in d.flatten() {
            let _ = std::fs::remove_file(f.path().join("image.json"));
        }
    }
    if let Ok(d) = std::fs::read_dir(state.join("assets")) {
        for f in d.flatten().filter(|f| f.path().is_dir()) {
            let _ = std::fs::remove_file(f.path().join("build.json"));
        }
    }
}

/// Advance the world clock by `days`.
fn later(w: &Path, days: i64) {
    Dir {
        path: w.to_path_buf(),
    }
    .with(|s| s.clock += awman_time::Duration::days(days));
}

fn confirm_yes(w: &Path) {
    Dir {
        path: w.to_path_buf(),
    }
    .with(|s| s.script.confirm = true);
}

fn change_head(w: &Path) {
    Dir {
        path: w.to_path_buf(),
    }
    .with(|s| {
        let other = "3".repeat(40);
        let mut c = s.source.commits[&"2".repeat(40)].clone();
        c.parents = vec!["2".repeat(40)];
        c.tree = "c".repeat(40);
        s.source.commits.insert(other.clone(), c);
        s.source.head = other;
    });
}

/// main advances with an unrelated commit; `POLICY` also changes the plan.
fn move_main<const POLICY: bool>(w: &Path) {
    Dir {
        path: w.to_path_buf(),
    }
    .with(|s| {
        s.script.confirm = true;
        let m2 = "4".repeat(40);
        s.source.commits.insert(
            m2.clone(),
            forge_dir::Commit {
                tree: "d".repeat(40),
                parents: vec!["1".repeat(40)],
                files: Default::default(),
            },
        );
        s.refs.insert("heads/main".into(), m2.clone());
        // Another developer pushed it: the controller's clone has not
        // fetched it yet (finding: the policy recheck must fetch).
        s.source.remote_only.insert(m2.clone());
        if POLICY {
            let mut p = s.plans["default"].clone();
            p["policy_sha256"] = "9".repeat(64).into();
            s.plans.insert(m2, p);
        }
    });
}

/// Deterministic xorshift for modelled latencies.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

/// Latencies sampled from the measured v0.14 ranges (design 1.1), plus the
/// observed 603 s hosted macOS queue in one run of ten. Modelled only.
fn sample(s: &mut Store, rng: &mut Rng) {
    s.script.ci.queue_s = rng.range(2, 15);
    s.script.ci.run_s = rng.range(600, 840);
    for (asset, (lo, hi)) in [
        ("awman-linux-amd64", (540, 780)),
        ("awman-linux-arm64", (480, 600)),
        ("awman-macos-arm64", (900, 1500)),
        ("awman-windows-amd64.exe", (840, 1260)),
    ] {
        let b = s.script.builds.get_mut(asset).unwrap();
        b.queue_s = if asset == "awman-macos-arm64" && rng.range(1, 10) == 1 {
            603
        } else {
            rng.range(2, 15)
        };
        b.run_s = rng.range(lo, hi);
    }
    for n in s.script.native.values_mut() {
        n.run_s = rng.range(180, 300);
    }
}

pub struct Outcome {
    pub failures: Vec<String>,
    pub codes: Vec<String>,
    pub minutes: f64,
    pub dispatches: usize,
    pub reruns: usize,
    pub wall_ms: f64,
    pub recovery_wall_ms: f64,
    pub recovery_modelled_minutes: Option<f64>,
    pub stops: Vec<Value>,
    /// What `release timings` sees over this run's state root.
    pub timing: TimingSummary,
}

fn tagged_fingerprint(s: &Store) -> Value {
    let tag = s.tags.get(VERSION);
    let assets: Vec<_> = s
        .releases
        .iter()
        .filter(|r| r.tag == VERSION)
        .flat_map(|r| r.assets.iter())
        .map(|a| json!({"name": a.name, "size": a.size, "digest": a.digest}))
        .collect();
    match tag {
        None => Value::Null,
        Some(tag) => json!({"commit": tag.commit, "annotated": tag.annotated,
            "message": tag.message, "assets": assets}),
    }
}

/// Run one scenario once in `world`.
pub fn run_one(sc: &Scenario, world: &Path, seed: Option<u64>) -> Outcome {
    let plan: Value = serde_json::from_str(PLAN).expect("fixture plan");
    let _ = std::fs::remove_dir_all(world);
    std::fs::create_dir_all(world).expect("world dir");
    forge_dir::seed(world, VERSION, plan);
    let dir = Dir {
        path: world.to_path_buf(),
    };
    dir.with(|s| {
        s.source
            .config
            .insert("awman.release.linuxHost".into(), LINUX_HOST.into());
        if let Some(seed) = seed {
            sample(s, &mut Rng(seed | 1));
        }
        (sc.setup)(s);
    });
    let start = dir.load().clock;
    let decision_world = forge_dir::world(world, Arc::new(AtomicBool::new(false)));
    let decided = start - awman_time::Duration::minutes(DECISION_LEAD_MINUTES);
    super::timing::decision::record_in_world(
        &decision_world,
        &world.join("state"),
        VERSION,
        "production",
        &decided.to_rfc3339(),
        decided,
    )
    .expect("modelled preparation decision");
    let initial_source = dir.load().source;
    let initial_head = initial_source.head.clone();
    let mut initial_commits: Vec<_> = initial_source.commits.keys().cloned().collect();
    initial_commits.sort();
    let wall_start = Instant::now();
    let mut failures = Vec::new();
    let mut codes = Vec::new();
    let mut stops = Vec::new();
    let mut recovery_wall_ms = 0.0;
    let mut expected_tag: Option<Value> = None;
    let mut first_call_ms = 0u64;
    for (i, c) in sc.calls.iter().enumerate() {
        if i > 0 {
            // Modelled operator reaction before each resume: the pause must
            // appear as recovery time and inside decision-to-verified.
            dir.with(|s| s.clock += awman_time::Duration::minutes(RESUME_DELAY_MINUTES));
        }
        (c.before)(world);
        // A scenario's own hook may damage the published tag or assets (an
        // external actor); the invariant is that the *driver* never does.
        if expected_tag.is_some() {
            let after_hook = tagged_fingerprint(&dir.load());
            if !after_hook.is_null() {
                expected_tag = Some(after_hook);
            }
        }
        let mut opts = Options {
            linux_host: None,
            // The operator's DECIDED_AT, given once: resumes must keep it from
            // the journal and ledger rather than restart the timing clock. A
            // refused admission pinned nothing, so the same command (with the
            // same DECIDED_AT) starts the attempt and the clock still runs
            // from the original decision.
            decided_at: (i == 0 || journal(world).is_null())
                .then(|| start - awman_time::Duration::minutes(DECISION_LEAD_MINUTES)),
            ..Default::default()
        };
        (c.opts)(&mut opts);
        let w = forge_dir::world(world, Arc::new(AtomicBool::new(false)));
        let call_start = Instant::now();
        let result =
            StateRoot::new(world.join("state")).and_then(|root| run::run(&w, &root, &opts));
        let call_wall = call_start.elapsed().as_secs_f64() * 1000.0;
        if i == 0 {
            first_call_ms = (dir.load().clock - start).num_milliseconds().max(0) as u64
                + (DECISION_LEAD_MINUTES * 60_000) as u64;
        }
        if i > 0 && sc.calls[..i].iter().any(|prior| prior.expect.is_some()) {
            recovery_wall_ms += call_wall;
        }
        let got = result.as_ref().err().map(|s: &Stop| s.code.clone());
        if let Err(stop) = &result {
            stops.push(
                json!({"call": i + 1, "code": stop.code, "message": stop.message,
                "recovery": stop.remedy, "formatted_lines": stop.to_string().lines().count()}),
            );
        }
        codes.push(got.clone().unwrap_or_else(|| "ok".into()));
        if got.as_deref() != c.expect {
            failures.push(format!(
                "call {}: expected {}, got {}",
                i + 1,
                c.expect.unwrap_or("success"),
                result
                    .err()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "success".into())
            ));
        }
        let current_tag = tagged_fingerprint(&dir.load());
        if !current_tag.is_null() {
            if let Some(previous) = &expected_tag {
                if previous != &current_tag {
                    failures.push(format!(
                        "call {} changed the existing tag or its asset identity",
                        i + 1
                    ));
                }
            } else {
                expected_tag = Some(current_tag);
            }
        }
        if matches!(
            sc.name,
            "clean"
                | "transient-ci"
                | "host-unreachable-preflight"
                | "host-lost-midway"
                | "native-interrupted"
                | "publish-retry"
        ) {
            let source = dir.load().source;
            let mut commits: Vec<_> = source.commits.keys().cloned().collect();
            commits.sort();
            if source.head != initial_head || commits != initial_commits {
                failures.push(format!(
                    "call {} changed the source head or created a commit",
                    i + 1
                ));
            }
        }
    }
    let store = dir.load();
    let recovery_modelled_minutes = if sc.name == "transient-ci" {
        Some(
            store
                .runs
                .iter()
                .filter(|r| r.info.workflow == "ci.yml" && r.info.attempt > 1)
                .map(|r| (r.queue_s + r.run_s) as f64 / 60.0)
                .sum(),
        )
    } else {
        None
    };
    failures.extend((sc.check)(world, &store));
    let timing = timing::summarize(&world.join("state"));
    failures.extend(timing::universal(&timing));
    // Ad-hoc scenarios (focused tests) assert their own timing; the
    // rehearse command requires an entry for every registered one.
    if let Some(w) = want(sc.name) {
        let lead_ms = (DECISION_LEAD_MINUTES * 60_000) as u64;
        let run = timing::Run {
            resumes: sc.calls.len().saturating_sub(1),
            lead_ms,
            delay_ms: (RESUME_DELAY_MINUTES * 60_000) as u64,
            elapsed_ms: (store.clock - start).num_milliseconds().max(0) as u64 + lead_ms,
            first_call_ms,
        };
        failures.extend(timing::check(&timing, &w, &run));
    }
    Outcome {
        failures,
        codes,
        minutes: (store.clock - start).num_seconds() as f64 / 60.0,
        dispatches: count(&store, "dispatch "),
        reruns: count(&store, "rerun "),
        wall_ms: wall_start.elapsed().as_secs_f64() * 1000.0,
        recovery_wall_ms,
        recovery_modelled_minutes,
        stops,
        timing,
    }
}

fn nearest_rank(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

pub fn run(args: &[String]) -> anyhow::Result<std::process::ExitCode> {
    let get = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let repeat: usize = get("--repeat")
        .map(|r| r.parse())
        .transpose()?
        .unwrap_or(10);
    let out = PathBuf::from(get("--out").unwrap_or_else(|| "target/release-rehearsal".into()));
    let only = get("--scenario");
    if args.iter().any(|a| a == "--list") {
        for s in scenarios() {
            println!("{}", s.name);
        }
        return Ok(std::process::ExitCode::SUCCESS);
    }
    std::fs::create_dir_all(&out)?;
    let work = tempfile::Builder::new().prefix("work-").tempdir_in(&out)?;
    // `--keep` retains each scenario's final world (state root and timing
    // ledgers) under OUT/worlds/<scenario> for `release timings --ledger`.
    let keep = args.iter().any(|a| a == "--keep");
    let worlds = out.join("worlds");
    if keep {
        let _ = std::fs::remove_dir_all(&worlds);
        std::fs::create_dir_all(&worlds)?;
    }
    let mut report = Vec::new();
    let mut md = String::from(
        "# Release rehearsal (layer 1, fault-injected, measured overhead and modelled time)\n\n",
    );
    md.push_str("Orchestration wall columns are measured with a monotonic clock around the production driver in this container. Virtual-clock release durations are **modelled**, not wall-clock publication evidence.\n\n");
    md.push_str("| scenario | runs | passed | exit codes (run 1) | dispatches | reruns | orchestration wall p50/p95 ms | recovery wall p50/p95 ms | modelled p50/p95 min |\n|---|---|---|---|---|---|---|---|---|\n");
    let mut all_ok = true;
    for sc in scenarios()
        .iter()
        .filter(|s| only.as_deref().is_none_or(|o| o == s.name))
    {
        let mut minutes = Vec::new();
        let mut wall_ms = Vec::new();
        let mut recovery_wall_ms = Vec::new();
        let mut recovery_modelled_minutes = Vec::new();
        let mut failures = Vec::new();
        if want(sc.name).is_none() {
            failures.push(format!("no timing expectation for scenario {}", sc.name));
        }
        let mut first: Option<Outcome> = None;
        for i in 0..repeat {
            let o = run_one(
                sc,
                &if keep {
                    worlds.join(sc.name)
                } else {
                    work.path().join(sc.name)
                },
                Some(0x9e37_79b9 + i as u64 * 7919),
            );
            minutes.push(o.minutes);
            wall_ms.push(o.wall_ms);
            recovery_wall_ms.push(o.recovery_wall_ms);
            if let Some(m) = o.recovery_modelled_minutes {
                recovery_modelled_minutes.push(m);
            }
            failures.extend(o.failures.iter().map(|f| format!("run {}: {f}", i + 1)));
            first.get_or_insert(o);
        }
        minutes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        wall_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        recovery_wall_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        recovery_modelled_minutes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let first = first.expect("at least one run");
        let passed = failures.is_empty();
        all_ok &= passed;
        let recovery = if sc.name == "transient-ci" {
            json!([{"primary_error": "CI infrastructure attempt 1 failed", "action": "rerun only failed CI jobs on the same run; keep the four release builds", "mode": "automatic-retry"}])
        } else {
            Value::Array(
                first
                    .stops
                    .iter()
                    .map(|stop| {
                        json!({
                            "primary_error": stop["code"],
                            "action": stop["recovery"],
                            "mode": "operator-resume"
                        })
                    })
                    .collect(),
            )
        };
        md.push_str(&format!(
            "| {} | {repeat} | {} | {} | {} | {} | {:.1}/{:.1} | {:.1}/{:.1} | {:.1}/{:.1} |\n",
            sc.name,
            if passed { "yes" } else { "**no**" },
            first.codes.join(" → "),
            first.dispatches,
            first.reruns,
            nearest_rank(&wall_ms, 0.5),
            nearest_rank(&wall_ms, 0.95),
            nearest_rank(&recovery_wall_ms, 0.5),
            nearest_rank(&recovery_wall_ms, 0.95),
            nearest_rank(&minutes, 0.5),
            nearest_rank(&minutes, 0.95)
        ));
        for f in failures.iter().take(5) {
            eprintln!("rehearse {}: {f}", sc.name);
        }
        report.push(json!({"scenario": sc.name, "runs": repeat, "passed": passed, "failures": failures,
            "exit_codes": first.codes, "stops": first.stops, "recovery": recovery,
            "dispatches": first.dispatches, "reruns": first.reruns,
            "orchestration_wall_ms": {"samples": wall_ms, "p50": nearest_rank(&wall_ms, 0.5), "p95": nearest_rank(&wall_ms, 0.95)},
            "recovery_wall_ms": {"samples": recovery_wall_ms, "p50": nearest_rank(&recovery_wall_ms, 0.5), "p95": nearest_rank(&recovery_wall_ms, 0.95)},
            "recovery_modelled_minutes": if recovery_modelled_minutes.is_empty() { Value::Null } else { json!({"samples": recovery_modelled_minutes, "p50": nearest_rank(&recovery_modelled_minutes, 0.5), "p95": nearest_rank(&recovery_modelled_minutes, 0.95)}) },
            "modelled_minutes": {"samples": minutes, "p50": nearest_rank(&minutes, 0.5), "p95": nearest_rank(&minutes, 0.95)},
            "timing": first.timing.to_json()}));
    }
    let doc = json!({"schema": 1, "kind": "mixed", "orchestration_wall": "measured-monotonic", "virtual_clock": "modelled", "percentile": "nearest-rank ceil(p*N)", "scenarios": report});
    std::fs::write(out.join("report.json"), serde_json::to_vec_pretty(&doc)?)?;
    std::fs::write(out.join("report.md"), &md)?;
    print!("{md}");
    println!("\nreport: {}", out.join("report.json").display());
    Ok(if all_ok {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::from(1)
    })
}

/// The timing outcome each scenario must produce (WI 0097). Every scenario,
/// including the runtime-owned ones, must be listed: an unlisted scenario
/// fails rather than passing without a timing assertion.
///
/// `complete` / `incomplete` is the validator's breakdown verdict; it never
/// changes the release result. A killed invocation always leaves the
/// breakdown incomplete; a stop with a code followed by a resume can stay
/// complete when every edge was recorded (a lost response is an explicit
/// `unknown` span closed by the later reconciliation).
pub fn want(name: &str) -> Option<timing::Want> {
    use timing::Resume::{HistoryLost, Killed, Reverified, Stopped, Superseded};
    use timing::Want;
    const NONE: timing::Resume = timing::Resume::None;
    let w = Want::new;
    Some(match name {
        // Clean paths: COMPLETE critical path over the whole inventory.
        "clean" | "verify-retry" | "native-staging-collects-other-results" => Want::complete(4),
        "runner-unacquired-retry-exhausted" => w("blocked", "complete", NONE),
        // Duplicate/reused hosted checkpoints and in-process automatic
        // recovery (failed-only CI rerun, transport retry, lost tag
        // response): still one complete invocation.
        "clean-reuse" | "transient-ci" | "transport-step-retry" | "tag-response-lost" => {
            Want::complete(4)
        }
        // A lost dispatch response leaves that dispatch edge unknown.
        "dispatch-response-lost" => w("verified", "incomplete", NONE),
        // Lost upload responses: two stopped invocations, then the seal
        // reconciles the committed upload; recovery covers both pauses.
        "upload-partial" => Want {
            resume: Stopped,
            ..Want::complete(4)
        },
        "publish-retry" | "main-moved" | "controller-checkout-changed" => {
            w("verified", "complete", Stopped)
        }
        // Finished, then re-verified on a later call: the first receipt is
        // the finish; a later failure never removes it.
        "receipt-lost" | "public-assets-lost" | "tag-annotation-lost" => {
            w("verified", "complete", Reverified)
        }
        // Host loss: blocked mid-run, resumed to a verified release.
        "host-lost-midway" => w("verified", "incomplete", Stopped),
        "host-unreachable-preflight" => w("blocked", "incomplete", NONE),
        // Killed invocations resumed to verification.
        "native-interrupted"
        | "killed-before-claim"
        | "interrupted-collect"
        | "hosted-evidence-lost"
        | "runtime-smokes-pass-and-resume" => w("verified", "incomplete", Killed),
        "runtime-native-supersede-interrupted" => w("verified", "incomplete", Superseded),
        "journal-lost" => w("verified", "incomplete", HistoryLost),
        "apple-service-blocked" | "runtime-docker-blocked" | "build-startup-failure" => {
            w("blocked", "incomplete", NONE)
        }
        // Policy/confirmation refusals after a complete prefix.
        "main-moved-policy" | "main-conflict" | "merge-absorbs-policy" => {
            w("blocked", "complete", Stopped)
        }
        // Killed, then the resume refuses: changed selection, expired
        // evidence, lost hosted proof, seal/readback conflict.
        "hosted-evidence-unrecoverable"
        | "expired-journal-lost"
        | "expired-after-tag"
        | "seal-readback-conflict" => w("blocked", "incomplete", Killed),
        // Asset/kit provenance mismatch, duplicate results and tampering
        // found on resume after a kill.
        "runtime-native-duplicate-test"
        | "runtime-native-stale-kit"
        | "runtime-native-stale-asset"
        | "runtime-docker-tampered" => w("failed", "incomplete", Killed),
        // Failures in a single invocation.
        "missing-native-test" | "runtime-apple-missing-test" => w("failed", "incomplete", NONE),
        "verify-mismatch" | "missing-build-record" => w("failed", "complete", NONE),
        // Failures that persist across a resume.
        "native-failed" => w("failed", "incomplete", Stopped),
        "product-ci" | "tag-elsewhere" => w("failed", "complete", Stopped),
        // A second controller is refused before it holds any state.
        "second-owner" => w(timing::REFUSED, "incomplete", NONE),
        // ── WI 0112 section 4 recovery worlds ──
        // Transfer timeout (owned stub) and a lost response after a timeout:
        // every invocation ends normally, so the breakdown stays complete and
        // recovery covers the operator pauses.
        "upload-transfer-timeout" | "upload-timeout-then-lost-response" => Want {
            resume: Stopped,
            ..Want::complete(4)
        },
        // A controller-only repair resumes on the same exact-commit evidence.
        "controller-repair-reuses-evidence" => w("verified", "complete", Stopped),
        // ── Default agent images ──
        "image-push-transport" | "image-builder-lost" | "image-tag-response-lost" => {
            Want::complete(4)
        }
        "image-build-failed" => w("failed", "complete", Stopped),
        "image-tag-check-failed" => w("blocked", "complete", NONE),
        "image-package-private" => w("blocked", "incomplete", NONE),
        "image-record-missing" => w("failed", "complete", NONE),
        "image-tag-partial" | "image-verify-private" | "image-left-out" => {
            w("verified", "complete", Stopped)
        }
        "image-tag-killed" => w("verified", "incomplete", Killed),
        _ => return None,
    })
}

#[cfg(test)]
mod timing_registry_tests {
    #[test]
    fn every_registered_scenario_has_a_timing_expectation() {
        let missing: Vec<_> = super::scenarios()
            .iter()
            .map(|s| s.name)
            .filter(|n| super::want(n).is_none())
            .collect();
        assert!(missing.is_empty(), "no timing expectation: {missing:?}");
    }
}
