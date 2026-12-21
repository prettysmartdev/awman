//! Release-contract faults for the lightweight obligations (no service claims).
use crate::release::{
    forge_dir::{Fault, Store},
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
fn once(_: &Path, s: &Store) -> Vec<String> {
    let mut errors = vec![];
    for id in ["native.macos-arm64-apple", "native.linux-x64-docker"] {
        if count(s, &format!("native-run {id}")) != 1 {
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
            name: "runtime-smokes-pass-and-resume",
            setup: freeze,
            calls: vec![call(Some("killed")), call(None)],
            check: once,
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

fn native_result(w: &Path, change: fn(&mut serde_json::Value)) {
    let file = path(w, "native/native.linux-x64-docker/result.json");
    let mut v: serde_json::Value = crate::release::util::read_json(&file).unwrap();
    change(&mut v);
    crate::release::util::write_json(&file, &v).unwrap();
}
