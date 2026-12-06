//! Release-contract faults for the lightweight obligations (no service claims).
use crate::release::{
    forge_dir::{Dir, Fault, Store},
    rehearse::{Call, Scenario, VERSION},
    run::Options,
};
use std::path::Path;
fn noop(_: &Path) {}
fn plain(_: &mut Options) {}
fn call(expect: Option<&'static str>) -> Call {
    Call {
        before: noop,
        opts: plain,
        expect,
    }
}
#[cfg(test)]
fn inject(s: &mut Store, outcome: &str, reason: &str) {
    s.script.sbx_smoke.insert(
        "sbx.macos-arm64".into(),
        crate::release::forge_dir::NativeScript {
            outcome: Some(outcome.into()),
            reason_code: Some(reason.into()),
            ..Default::default()
        },
    );
}
fn halted(_: &Path, s: &Store) -> Vec<String> {
    if s.releases.iter().any(|r| !r.draft) {
        vec!["published with incomplete runtime evidence".into()]
    } else {
        vec![]
    }
}
fn freeze(s: &mut Store) {
    s.faults.push(Fault {
        op: "checkpoint:seal".into(),
        nth: 1,
        effect: "crash".into(),
    });
}
fn path(w: &Path, rel: &str) -> std::path::PathBuf {
    w.join(format!("state/{VERSION}/{rel}"))
}
fn count(s: &Store, prefix: &str) -> usize {
    s.calls.iter().filter(|s| s.starts_with(prefix)).count()
}
fn expect(errors: &mut Vec<String>, ok: bool, message: &str) {
    if !ok {
        errors.push(message.into());
    }
}
fn once(_: &Path, s: &Store) -> Vec<String> {
    let mut errors = vec![];
    for id in ["sbx.macos-arm64"] {
        if count(s, &format!("sbx-smoke-run {id}")) != 1 {
            errors.push(format!("{id} reran or was skipped"));
        }
    }
    if !s.releases.iter().any(|r| !r.draft) {
        errors.push("release was not published".into());
    }
    errors
}
pub(crate) fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "runtime-native-supersede-interrupted",
            setup: |s| {
                s.faults.push(Fault {
                    op: "native_run:native.linux-x64-docker".into(),
                    nth: 1,
                    effect: "crash".into(),
                })
            },
            calls: vec![
                call(Some("killed")),
                Call {
                    opts: |o| o.supersede = true,
                    ..call(None)
                },
            ],
            check: |_, s| {
                if count(s, "native-cancel native.linux-x64-docker") == 1 {
                    vec![]
                } else {
                    vec!["supersede discarded unfinished Docker ownership".into()]
                }
            },
        },
        Scenario {
            name: "runtime-native-duplicate-test",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        native_result(w, |v| {
                            let first = v["tests"][0].clone();
                            v["tests"].as_array_mut().unwrap().push(first);
                        })
                    },
                    ..call(Some("native-result-invalid"))
                },
            ],
            check: halted,
        },
        Scenario {
            name: "runtime-native-stale-kit",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        native_result(w, |v| v["kit_sha256"] = serde_json::json!("0".repeat(64)))
                    },
                    ..call(Some("native-result-invalid"))
                },
            ],
            check: halted,
        },
        Scenario {
            name: "runtime-native-stale-asset",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        native_result(w, |v| {
                            v["artifact_sha256"] = serde_json::json!("0".repeat(64))
                        })
                    },
                    ..call(Some("native-result-invalid"))
                },
            ],
            check: halted,
        },
        Scenario {
            name: "runtime-sbx-duplicate-step",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        sbx_result(w, |v| {
                            let first = v["steps"][0].clone();
                            v["steps"].as_array_mut().unwrap().push(first);
                        })
                    },
                    ..call(Some("sbx-smoke-invalid"))
                },
            ],
            check: halted,
        },
        Scenario {
            name: "runtime-sbx-stale-asset",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        sbx_result(w, |v| {
                            v["binding"]["asset_sha256"] = serde_json::json!("0".repeat(64))
                        })
                    },
                    ..call(Some("sbx-smoke-invalid"))
                },
            ],
            check: halted,
        },
        Scenario {
            name: "runtime-sbx-packet-tampered-before-seal",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        let p = w.join(format!(
                            "state/{VERSION}/sbx-smoke/sbx.macos-arm64/report.json"
                        ));
                        let mut v: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                        v["cli_sha256"] = serde_json::json!("0".repeat(64));
                        std::fs::write(p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
                    },
                    ..call(Some("sbx-smoke-invalid"))
                },
            ],
            check: |w, s| {
                let mut e = halted(w, s);
                expect(
                    &mut e,
                    count(s, "sbx-smoke-run sbx.macos-arm64") == 1,
                    "seal-time SBX verification reran the check",
                );
                expect(
                    &mut e,
                    !s.calls.iter().any(|c| c.starts_with("draft-upload ")),
                    "tampered SBX packet reached draft upload",
                );
                e
            },
        },
        Scenario {
            name: "runtime-smokes-pass-and-resume",
            setup: freeze,
            calls: vec![call(Some("killed")), call(None)],
            check: once,
        },
        Scenario {
            name: "runtime-sbx-linux-selected-with-explicit-linux-host",
            setup: |s| {
                s.source
                    .config
                    .insert("awman.release.linuxHost".into(), "build@kvm1".into());
            },
            calls: vec![Call {
                opts: |o| o.linux_host = Some("build@kvm1".into()),
                ..call(None)
            }],
            check: |w, s| {
                if count(s, "sbx-smoke-run sbx.macos-arm64") == 1
                    && count(s, "sbx-smoke-run sbx.linux-x64") == 1
                    && count(s, "native-run native.linux-x64-docker") == 1
                    && s.calls
                        .iter()
                        .position(|c| c.starts_with("native-run native.linux-x64-docker"))
                        < s.calls
                            .iter()
                            .position(|c| c.starts_with("sbx-smoke-run sbx.linux-x64"))
                    && s.releases.iter().any(|r| !r.draft)
                {
                    let evidence: serde_json::Value =
                        crate::release::util::read_json(&path(w, "evidence/release-evidence.json"))
                            .unwrap();
                    if evidence["gates"]["sbx.linux-x64"] == "passed"
                        && evidence["sbx_selection"]["hosts"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|h| h["destination"] == "build@kvm1")
                    {
                        vec![]
                    } else {
                        vec!["Linux SBX selection or outcome missing from sealed evidence".into()]
                    }
                } else {
                    vec!["explicit Linux host omitted SBX or Docker".into()]
                }
            },
        },
        Scenario {
            name: "runtime-sbx-cli-changed",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        Dir { path: w.into() }
                            .with(|s| s.script.sbx_smoke_version = Some("0.54.2".into()))
                    },
                    ..call(None)
                },
            ],
            check: |_, s| {
                if count(s, "sbx-smoke-run sbx.macos-arm64") == 2
                    && count(s, "sbx-smoke-run sbx.linux-x64") == 0
                    && count(s, "native-run ") == 4
                {
                    vec![]
                } else {
                    vec!["CLI change did not rerun only SBX".into()]
                }
            },
        },
        Scenario {
            name: "runtime-apple-missing-test",
            setup: |s| {
                s.script
                    .native
                    .get_mut("native.macos-arm64-apple")
                    .unwrap()
                    .omit_test = true
            },
            calls: vec![call(Some("native-result-invalid"))],
            check: halted,
        },
        Scenario {
            name: "runtime-docker-blocked",
            setup: |s| {
                let n = s.script.native.get_mut("native.linux-x64-docker").unwrap();
                n.outcome = Some("blocked".into());
                n.reason_code = Some("docker-daemon-unavailable".into());
            },
            calls: vec![call(Some("native-blocked"))],
            check: halted,
        },
        Scenario {
            name: "runtime-docker-tampered",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                Call {
                    before: |w| {
                        std::fs::write(
                            path(w, "native/native.linux-x64-docker/runtime-smoke.json"),
                            "{}",
                        )
                        .unwrap();
                    },
                    ..call(Some("native-result-invalid"))
                },
            ],
            check: halted,
        },
    ]
}

// ── Linux SBX release obligation (restored explicit selection, WI 0112) ─────
//
// Default world: saved `awman.release.linuxHost = build@kvm1` only (Mac-only
// SBX). "explicit" = `LINUX_HOST=build@kvm1` on that invocation.
const LINUX: &str = "sbx.linux-x64";
const DOCKER: &str = "native.linux-x64-docker";
fn explicit(o: &mut Options) {
    o.linux_host = Some(crate::release::rehearse::LINUX_HOST.into());
}
fn explicit_b(o: &mut Options) {
    o.linux_host = Some("build@kvm2".into());
}
fn linux(expect: Option<&'static str>) -> Call {
    Call {
        opts: explicit,
        ..call(expect)
    }
}
fn linux_script(s: &mut Store, outcome: &str, reason: &str) {
    s.script.sbx_smoke.insert(
        LINUX.into(),
        crate::release::forge_dir::NativeScript {
            outcome: Some(outcome.into()),
            reason_code: Some(reason.into()),
            ..Default::default()
        },
    );
}
fn crash_linux(s: &mut Store) {
    s.faults.push(Fault {
        op: format!("sbx_smoke:{LINUX}"),
        nth: 1,
        effect: "crash".into(),
    });
}
fn runs(s: &Store, id: &str) -> usize {
    count(s, &format!("sbx-smoke-run {id}"))
}
fn index(s: &Store, prefix: &str, nth: usize) -> Option<usize> {
    s.calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with(prefix))
        .nth(nth)
        .map(|(i, _)| i)
}
fn published(s: &Store) -> bool {
    s.releases.iter().any(|r| !r.draft)
}
fn evidence(w: &Path) -> serde_json::Value {
    crate::release::util::read_json(&path(w, "evidence/release-evidence.json"))
        .unwrap_or(serde_json::Value::Null)
}
fn linux_sealed(w: &Path) -> bool {
    let ev = evidence(w);
    ev["gates"][LINUX] == "passed"
        && ev["sbx_selection"]["hosts"]
            .as_array()
            .is_some_and(|h| h.iter().any(|h| h["destination"] == "build@kvm1"))
}
/// The Linux obligation's failure was reported, never rerun into a pass.
fn failed_once(w: &Path, s: &Store) -> Vec<String> {
    let mut e = halted(w, s);
    expect(
        &mut e,
        runs(s, LINUX) == 1,
        "a FAILED Linux SBX result was rerun",
    );
    expect(
        &mut e,
        !published(s),
        "published over a failed Linux SBX check",
    );
    expect(
        &mut e,
        !s.calls.iter().any(|c| c.starts_with("upload ")),
        "a failed Linux SBX check reached draft upload",
    );
    e
}
/// Published with the six-check Linux-selected inventory, nothing rerun but
/// the named Linux SBX runs.
fn published_linux(w: &Path, s: &Store, linux_runs: usize) -> Vec<String> {
    let mut e = vec![];
    expect(&mut e, published(s), "release was not published");
    expect(
        &mut e,
        runs(s, LINUX) == linux_runs,
        &format!(
            "expected {linux_runs} Linux SBX runs, saw {}",
            runs(s, LINUX)
        ),
    );
    expect(&mut e, runs(s, "sbx.macos-arm64") == 1, "Mac SBX reran");
    expect(&mut e, count(s, "native-run ") == 4, "a native check reran");
    expect(
        &mut e,
        linux_sealed(w),
        "sealed evidence lost the Linux SBX selection",
    );
    e
}

pub(crate) fn linux_scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "runtime-sbx-supersede-interrupted",
            setup: crash_linux,
            calls: vec![
                linux(Some("killed")),
                Call {
                    opts: |o| {
                        explicit(o);
                        o.supersede = true;
                    },
                    ..call(None)
                },
            ],
            check: |w, s| {
                let mut e = vec![];
                expect(&mut e, published(s), "superseded attempt did not publish");
                expect(
                    &mut e,
                    count(s, &format!("sbx-smoke-reconcile {LINUX}")) == 1,
                    "supersede did not reconcile the interrupted Linux SBX ownership",
                );
                expect(
                    &mut e,
                    index(s, &format!("sbx-smoke-reconcile {LINUX}"), 0)
                        < index(s, &format!("sbx-smoke-run {LINUX}"), 1),
                    "the fresh Linux SBX run started before reconciliation",
                );
                expect(
                    &mut e,
                    runs(s, LINUX) == 2,
                    "fresh generation did not rerun Linux SBX",
                );
                expect(
                    &mut e,
                    linux_sealed(w),
                    "sealed evidence lost the Linux SBX selection",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-mac-only-with-saved-linux-host",
            setup: |_| {},
            calls: vec![call(None)],
            check: |w, s| {
                let mut e = vec![];
                expect(&mut e, published(s), "release was not published");
                expect(
                    &mut e,
                    runs(s, LINUX) == 0,
                    "a saved-only host ran Linux SBX",
                );
                expect(
                    &mut e,
                    count(s, &format!("sbx-probe {LINUX}")) == 0 && count(s, "sbx-admit ") == 0,
                    "a saved-only host was probed or admitted for SBX",
                );
                expect(
                    &mut e,
                    count(s, &format!("native-run {DOCKER} on build@kvm1")) == 1,
                    "the saved host did not run KVM/Docker",
                );
                let ev = evidence(w);
                expect(
                    &mut e,
                    ev["gates"][LINUX] == "not-selected",
                    &format!(
                        "Linux SBX gate is {} (want not-selected)",
                        ev["gates"][LINUX]
                    ),
                );
                expect(
                    &mut e,
                    ev["sbx_selection"]["hosts"]
                        .as_array()
                        .is_some_and(|h| h.iter().all(|h| h["host"] != "ssh")),
                    "Mac-only selection recorded an SSH SBX host",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-linux-blocked",
            setup: |s| linux_script(s, "blocked", "sbx-not-signed-in"),
            calls: vec![
                linux(Some("sbx-smoke-blocked")),
                Call {
                    before: |w| {
                        Dir { path: w.into() }.with(|s| {
                            s.script.sbx_smoke.remove(LINUX);
                        })
                    },
                    ..linux(None)
                },
            ],
            check: |w, s| {
                let mut e = published_linux(w, s, 2);
                let retained = std::fs::read_dir(path(w, "sbx-smoke"))
                    .map(|d| {
                        d.flatten().any(|f| {
                            let n = f.file_name().to_string_lossy().to_string();
                            n.starts_with(&format!("{LINUX}-blocked-"))
                        })
                    })
                    .unwrap_or(false);
                expect(
                    &mut e,
                    retained,
                    "the blocked Linux SBX evidence was not retained",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-linux-preflight-blocked",
            setup: |s| {
                s.script.sbx_smoke_unavailable.insert(
                    LINUX.into(),
                    "sbx-cli-too-old: 0.40.0 < 0.53.0 on build@kvm1".into(),
                );
            },
            calls: vec![linux(Some("sbx-smoke-blocked"))],
            check: |w, s| {
                let mut e = vec![];
                expect(
                    &mut e,
                    count(s, "push ") == 0 && count(s, "dispatch ") == 0,
                    "a Linux SBX prerequisite failure pinned or dispatched work",
                );
                expect(
                    &mut e,
                    !path(w, "plan.json").exists(),
                    "a refused admission pinned a plan",
                );
                expect(
                    &mut e,
                    count(s, "sbx-admit ") == 0,
                    "export admitted after a failed probe",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-failed-task",
            setup: |s| linux_script(s, "failed", "readiness"),
            calls: vec![
                linux(Some("sbx-smoke-failed")),
                linux(Some("sbx-smoke-failed")),
            ],
            check: failed_once,
        },
        Scenario {
            name: "runtime-sbx-timeout",
            setup: |s| linux_script(s, "failed", "deadline"),
            calls: vec![
                linux(Some("sbx-smoke-failed")),
                linux(Some("sbx-smoke-failed")),
            ],
            check: failed_once,
        },
        Scenario {
            name: "runtime-sbx-cleanup-failure",
            setup: |s| linux_script(s, "failed", "cleanup"),
            calls: vec![
                linux(Some("sbx-smoke-failed")),
                linux(Some("sbx-smoke-failed")),
            ],
            check: |w, s| {
                let mut e = failed_once(w, s);
                expect(
                    &mut e,
                    path(w, &format!("sbx-smoke/{LINUX}/intent.json")).exists(),
                    "ownership intent was released after an unverified cleanup",
                );
                let complete = crate::release::timing::read_trace(&path(
                    w,
                    &format!("sbx-smoke/{LINUX}/timing.json"),
                ))
                .map(|t| t.complete)
                .unwrap_or(true);
                expect(
                    &mut e,
                    !complete,
                    "a failed cleanup left a complete Linux trace",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-missing-step",
            setup: |s| {
                s.script.sbx_smoke.insert(
                    LINUX.into(),
                    crate::release::forge_dir::NativeScript {
                        omit_test: true,
                        ..Default::default()
                    },
                );
            },
            calls: vec![linux(Some("sbx-smoke-invalid"))],
            check: |w, s| {
                let mut e = halted(w, s);
                expect(
                    &mut e,
                    !published(s),
                    "published with a short Linux SBX report",
                );
                expect(
                    &mut e,
                    !s.calls.iter().any(|c| c.starts_with("upload ")),
                    "short Linux SBX evidence reached draft upload",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-interrupted",
            setup: crash_linux,
            calls: vec![linux(Some("killed")), linux(None)],
            check: |w, s| {
                let mut e = published_linux(w, s, 2);
                expect(
                    &mut e,
                    count(s, &format!("sbx-smoke-reconcile {LINUX}")) == 1
                        && index(s, &format!("sbx-smoke-reconcile {LINUX}"), 0)
                            < index(s, &format!("sbx-smoke-run {LINUX}"), 1),
                    "the interrupted Linux SBX owner was not reconciled before the rerun",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-selection-substitution",
            setup: freeze,
            calls: vec![
                linux(Some("killed")),
                Call {
                    opts: explicit_b,
                    ..call(Some("sbx-selection-changed"))
                },
                linux(None),
            ],
            check: |w, s| {
                let mut e = published_linux(w, s, 1);
                expect(
                    &mut e,
                    !s.calls.iter().any(|c| c.contains("build@kvm2")),
                    "a substituted SBX destination was probed or used",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-selection-drop-unfinished",
            setup: crash_linux,
            calls: vec![
                linux(Some("killed")),
                call(Some("sbx-selection-changed")),
                linux(None),
            ],
            check: |w, s| {
                let mut e = published_linux(w, s, 2);
                expect(
                    &mut e,
                    index(s, "sbx-smoke-run sbx.linux-x64", 1)
                        > index(s, "sbx-smoke-reconcile sbx.linux-x64", 0),
                    "the dropped call removed or replaced unfinished Linux ownership",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-selection-omit-complete",
            setup: freeze,
            calls: vec![linux(Some("killed")), call(None)],
            check: |w, s| published_linux(w, s, 1),
        },
        Scenario {
            name: "runtime-sbx-selection-add",
            setup: freeze,
            calls: vec![
                call(Some("killed")),
                linux(Some("sbx-selection-changed")),
                call(None),
            ],
            check: |w, s| {
                let mut e = vec![];
                expect(&mut e, published(s), "release was not published");
                expect(
                    &mut e,
                    runs(s, LINUX) == 0
                        && count(s, &format!("sbx-probe {LINUX}")) == 0
                        && count(s, "sbx-admit ") == 0,
                    "an expansion request probed or ran Linux SBX",
                );
                expect(
                    &mut e,
                    evidence(w)["gates"][LINUX] == "not-selected",
                    "the Mac-only seal gained a Linux SBX gate",
                );
                expect(&mut e, count(s, "native-run ") == 4, "a native check reran");
                e
            },
        },
        Scenario {
            name: "runtime-sbx-tampered",
            setup: freeze,
            calls: vec![
                linux(Some("killed")),
                Call {
                    before: |w| sbx_raw(w, LINUX, |v| v["outcome"] = serde_json::json!("failed")),
                    ..linux(Some("sbx-smoke-invalid"))
                },
            ],
            check: |w, s| {
                let mut e = halted(w, s);
                expect(
                    &mut e,
                    runs(s, LINUX) == 1,
                    "verification reran the Linux SBX check",
                );
                expect(
                    &mut e,
                    !s.calls.iter().any(|c| c.starts_with("upload ")),
                    "tampered Linux SBX evidence reached draft upload",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-linux-export-blocked",
            setup: |s| {
                s.script.sbx_admit.insert(
                    LINUX.into(),
                    crate::release::forge_dir::NativeScript {
                        outcome: Some("blocked".into()),
                        reason_code: Some("sbx-oci-export-unsupported".into()),
                        ..Default::default()
                    },
                );
            },
            calls: vec![linux(Some("sbx-smoke-blocked")), call(None)],
            check: |w, s| {
                let mut e = vec![];
                expect(
                    &mut e,
                    count(s, &format!("sbx-admit {LINUX}")) == 1,
                    "export admission ran other than once (explicit only)",
                );
                expect(
                    &mut e,
                    index(s, "sbx-admit ", 0) < index(s, "push ", 0)
                        && index(s, "push ", 0).is_some(),
                    "export admission did not precede the pin",
                );
                expect(
                    &mut e,
                    count(s, "dispatch ") == 5,
                    "blocked admission dispatched work",
                );
                expect(&mut e, published(s), "the saved-only rerun did not publish");
                expect(
                    &mut e,
                    runs(s, LINUX) == 0,
                    "the saved-only rerun ran Linux SBX",
                );
                expect(
                    &mut e,
                    evidence(w)["gates"][LINUX] == "not-selected",
                    "the saved-only seal gained a Linux SBX gate",
                );
                e
            },
        },
        Scenario {
            name: "runtime-sbx-legacy-mac-only-plan-not-widened",
            setup: |_| {},
            calls: vec![linux(Some("manifest-stale")), call(None)],
            check: |w, s| {
                let mut e = vec![];
                expect(
                    &mut e,
                    published(s),
                    "the saved-only legacy release did not publish",
                );
                expect(
                    &mut e,
                    runs(s, LINUX) == 0
                        && count(s, &format!("sbx-probe {LINUX}")) == 0
                        && count(s, "sbx-admit ") == 0,
                    "a legacy Mac-only plan was widened to Linux SBX",
                );
                expect(
                    &mut e,
                    count(s, "dispatch ") == 5,
                    "the refused call dispatched work",
                );
                expect(
                    &mut e,
                    evidence(w)["gates"][LINUX] != "passed",
                    "a legacy Mac-only seal claims Linux SBX",
                );
                e
            },
        },
    ]
}

fn native_result(w: &Path, change: fn(&mut serde_json::Value)) {
    let file = path(w, "native/native.linux-x64-docker/result.json");
    let mut v: serde_json::Value = crate::release::util::read_json(&file).unwrap();
    change(&mut v);
    crate::release::util::write_json(&file, &v).unwrap();
}
fn sbx_result(w: &Path, change: fn(&mut serde_json::Value)) {
    sbx_raw(w, "sbx.macos-arm64", change)
}
fn sbx_raw(w: &Path, id: &str, change: fn(&mut serde_json::Value)) {
    let file = path(w, &format!("sbx-smoke/{id}/raw.json"));
    let mut v: serde_json::Value = crate::release::util::read_json(&file).unwrap();
    change(&mut v);
    crate::release::util::write_json(&file, &v).unwrap();
}

#[cfg(test)]
mod timing_tests {
    use super::*;
    use crate::release::{
        rehearse,
        timing::{self, Edge, Event, Verdict},
    };
    use awman_test_support::{TestCase, TestSandbox};

    fn delayed(s: &mut Store) {
        for id in [
            "native.macos-arm64",
            "native.macos-arm64-apple",
            "native.linux-x64",
            "native.linux-x64-docker",
        ] {
            s.script.native.entry(id.into()).or_default().run_s =
                if id.ends_with("docker") { 300 } else { 120 };
        }
    }
    fn run(
        test: &'static str,
        setup: fn(&mut Store),
        stop: Option<&'static str>,
    ) -> (TestSandbox, Vec<Event>) {
        run_with(test, setup, Call { ..call(stop) })
    }
    fn run_with(test: &'static str, setup: fn(&mut Store), c: Call) -> (TestSandbox, Vec<Event>) {
        let s = TestSandbox::for_test(TestCase::component(test));
        let world = s.work().join("timing-world");
        let sc = Scenario {
            name: "runtime-timing",
            setup,
            calls: vec![c],
            check: |_, _| vec![],
        };
        let outcome = rehearse::run_one(&sc, &world, None);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        let ledger = timing::load_ledgers(&[path(&world, "timings.jsonl")]).unwrap();
        assert!(!ledger.events.is_empty());
        (s, ledger.events)
    }
    fn boundary<'a>(events: &'a [Event], id: &str, name: &str, edge: Edge) -> &'a Event {
        events
            .iter()
            .find(|e| {
                e.input.binding.check_id.as_deref() == Some(id)
                    && e.name() == name
                    && e.input.edge == edge
            })
            .unwrap_or_else(|| panic!("missing {id} {name} {edge:?}"))
    }
    #[test]
    fn sbx_slot_wait_covers_both_occupied_mac_slots() {
        let (_s, events) = run("release::runtime_smoke::rehearsal::timing_tests::sbx_slot_wait_covers_both_occupied_mac_slots", delayed, None);
        let begin = boundary(&events, "sbx.macos-arm64", "check.slot-wait", Edge::Begin);
        let end = boundary(&events, "sbx.macos-arm64", "check.slot-wait", Edge::End);
        assert!(
            end.at().unwrap() > begin.at().unwrap(),
            "occupied slots must cost modelled time"
        );
        assert_eq!(begin.input.span_id, end.input.span_id);
        let allocated = boundary(&events, "sbx.macos-arm64", "check", Edge::Begin);
        assert!(matches!(allocated.input.lane.as_deref(), Some("0" | "1")));
        assert!(allocated.at() >= end.at());
    }
    #[test]
    fn fake_cleanup_failure_retains_incomplete_timing_and_no_success_duration() {
        let (s, events) = run("release::runtime_smoke::rehearsal::timing_tests::fake_cleanup_failure_retains_incomplete_timing_and_no_success_duration", |s| inject(s, "failed", "cleanup"), Some("sbx-smoke-failed"));
        let world = s.work().join("timing-world");
        let trace =
            timing::read_trace(&path(&world, "sbx-smoke/sbx.macos-arm64/timing.json")).unwrap();
        assert!(!trace.complete);
        assert_eq!(
            boundary(&events, "sbx.macos-arm64", "check.cleanup", Edge::End)
                .input
                .outcome,
            Some(timing::Outcome::Failed)
        );
        let validation = timing::validate(
            &timing::load_ledgers(&[path(&world, "timings.jsonl")]).unwrap(),
            &Default::default(),
        );
        let sample = &validation.samples[0];
        assert_ne!(sample.breakdown, Verdict::Complete);
        assert!(!sample.percentile_eligible);
        assert!(sample.finish.is_none());
        assert!(sample
            .reasons
            .iter()
            .any(|r| r.message.contains("source trace is incomplete")));
    }
    #[test]
    fn linux_sbx_waits_for_docker_then_a_slot() {
        // Docker on the KVM host is the slowest check (25 min, longer than
        // any hosted chain); Linux SBX runs the same asset and must observe
        // Docker's terminal result before it starts, even though the host's
        // second slot is free.
        let (_s, events) = run_with(
            "release::runtime_smoke::rehearsal::timing_tests::linux_sbx_waits_for_docker_then_a_slot",
            |s| {
                delayed(s);
                s.script.native.get_mut(DOCKER).unwrap().run_s = 1500;
            },
            linux(None),
        );
        let docker_end = boundary(&events, DOCKER, "check", Edge::End).at().unwrap();
        let wait_begin = boundary(&events, LINUX, "check.dependency-wait", Edge::Begin);
        let wait_end = boundary(&events, LINUX, "check.dependency-wait", Edge::End);
        assert_eq!(wait_begin.input.span_id, wait_end.input.span_id);
        assert!(
            wait_end.at().unwrap() >= docker_end,
            "Linux SBX dependency wait ended before Docker finished"
        );
        assert!(
            wait_end.at().unwrap() > wait_begin.at().unwrap(),
            "a delayed Docker check must cost modelled dependency time"
        );
        let started = boundary(&events, LINUX, "check", Edge::Begin);
        assert!(started.at().unwrap() >= wait_end.at().unwrap());
        assert!(matches!(started.input.lane.as_deref(), Some("0" | "1")));
        // The ledger attributes the Linux check to the release lineage's
        // six-check inventory and its critical path.
        let ledger =
            timing::load_ledgers(&[path(&_s.work().join("timing-world"), "timings.jsonl")])
                .unwrap();
        let v = timing::validate(&ledger, &Default::default());
        let sample = &v.samples[0];
        assert_eq!(
            sample.expected.as_ref().map(|e| e.checks.len()),
            Some(6),
            "{:#?}",
            sample.reasons
        );
        let p = timing::critical_path(sample);
        assert!(
            p.segments
                .iter()
                .any(|s| s.binding.check_id.as_deref() == Some(LINUX)),
            "Linux SBX after a slow Docker check is on the critical path: {:#?}",
            p.segments.iter().map(|s| &s.label).collect::<Vec<_>>()
        );
    }
}
