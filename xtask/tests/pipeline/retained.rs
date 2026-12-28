//! Cross-process version transitions through the same local store and remote
//! claim surface used after a controller crash.
use super::*;
const DECISION: &str = "2026-10-01T09:57:00.000+00:00";
const MAC: &str = include_str!("../release_contract/fixtures/release-plan-mac-only-legacy.json");
const LINUX: &str = include_str!("../release_contract/fixtures/release-plan-linux-legacy.json");
// The five-check plan that also pinned the optional Mac SBX provider check.
const WITH_SBX: &str = include_str!("../release_contract/fixtures/release-plan-with-sbx.json");

fn state(w: &W) -> PathBuf {
    w.world.join(format!("state/{VERSION}"))
}
fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn write(path: &Path, v: &Value) {
    std::fs::write(path, serde_json::to_vec(v).unwrap()).unwrap()
}
fn command(w: &W, name: &str) -> Run {
    w.xtask(&[
        "release",
        name,
        "--version",
        VERSION,
        "--world",
        w.world.to_str().unwrap(),
    ])
}
fn claim(w: &W) -> Value {
    serde_json::from_str(
        w.store()["claims"][VERSION][1]["claim.json"]
            .as_str()
            .unwrap(),
    )
    .unwrap()
}
fn pin(w: &W) {
    w.edit(|s| s["faults"] = json!([{"op":"checkpoint:push","nth":1,"effect":"crash"}]));
    w.release(&["--decided-at", DECISION])
        .stopped(137, "KILLED", "killed");
}
fn legacy(w: &W, bytes: &str, sealed: bool) {
    if sealed {
        w.edit(|s| s["script"]["confirm"] = false.into());
        w.release(&["--decided-at", DECISION])
            .stopped(2, "BLOCKED", "not-confirmed");
    } else {
        pin(w);
    }
    let dir = state(w);
    let plan: Value = serde_json::from_str(bytes).unwrap();
    std::fs::write(dir.join("plan.json"), bytes).unwrap();
    let digest = sha(bytes.as_bytes());
    let op = sha(format!("42\0production\0{VERSION}\0{}\0{digest}\0{}", r(), 1).as_bytes());
    let mut hosts = vec![json!({"id":"sbx.macos-arm64","host":"local","destination":null})];
    if bytes != MAC {
        hosts.push(json!({"id":"sbx.linux-x64","host":"ssh","destination":LINUX_HOST}));
    }
    let mut selection = json!({"schema":1,"hosts":hosts});
    selection["sha256"] = sha(&serde_json::to_vec(&selection).unwrap()).into();
    let mut j = w.journal();
    let mut c = claim(w);
    for v in [&mut j, &mut c] {
        v["schema"] = 1.into();
        v["sbx_selection"] = selection.clone();
        v["plan_sha256"] = digest.clone().into();
        v["policy_sha256"] = plan["policy_sha256"].clone();
        v["operation"] = op.clone().into();
    }
    j["manifest_sha256"] = plan["manifest_sha256"].clone();
    j["sbx_smoke"] = json!({});
    if sealed {
        let evidence = dir.join("evidence/release-evidence.json");
        let mut ev = read(&evidence);
        ev["schema"] = 1.into();
        ev["sbx_selection"] = selection;
        ev["plan_sha256"] = digest.clone().into();
        ev["policy_sha256"] = plan["policy_sha256"].clone();
        write(&evidence, &ev);
        let path = dir.join("evidence/seal.json");
        let mut seal = read(&path);
        seal["plan_sha256"] = digest.into();
        seal["policy_sha256"] = plan["policy_sha256"].clone();
        write(&path, &seal);
        let hash = sha_file(&path);
        j["release"]["seal_sha256"] = hash.clone().into();
        c["seal_sha256"] = hash.into();
        w.edit(|s| s["claims"][VERSION][1]["seal.json"] = seal.to_string().into());
    }
    write(&dir.join("state.json"), &j);
    w.edit(|s| {
        s["claims"][VERSION][1]["plan.json"] = bytes.into();
        s["claims"][VERSION][1]["claim.json"] = c.to_string().into();
    });
}

#[test]
fn legacy_unsealed_requires_supersede_and_archives_original_bytes() {
    let w = W::new("pipeline::retained::archive");
    legacy(&w, MAC, false);
    let before = w.journal();
    let old_ledger = sha_file(&state(&w).join("timings.jsonl"));
    let stop = w.release(&[]);
    stop.stopped(2, "BLOCKED", "legacy-unsealed");
    assert!(stop.stderr.contains("SUPERSEDE=1") && stop.stderr.contains(DECISION));
    assert_eq!(w.journal(), before);
    assert_eq!(w.calls("dispatch "), 0);
    w.release(&["--supersede", "--decided-at", "2026-10-01T09:58:00Z"])
        .stopped(2, "BLOCKED", "usage");
    w.release(&["--supersede"]).passed();
    let archive = w
        .world
        .join(format!("state/superseded-{VERSION}-22222222-g1"));
    assert_eq!(read(&archive.join("state.json")), before);
    assert_eq!(sha_file(&archive.join("timings.jsonl")), old_ledger);
    assert_eq!(
        std::fs::read_to_string(archive.join("plan.json")).unwrap(),
        MAC
    );
    assert_eq!(w.journal()["generation"], 2);
    assert_eq!(w.journal()["decided_at_raw"], DECISION);
    assert_eq!(claim(&w)["schema"], 2);
    assert_eq!(w.calls("native-run "), 4);
}

#[test]
fn a_legacy_plan_with_the_sbx_provider_check_never_runs_it_and_archives_it() {
    let w = W::new("pipeline::retained::provider");
    legacy(&w, WITH_SBX, false);
    w.release(&[]).stopped(2, "BLOCKED", "legacy-unsealed");
    let before = w.journal();
    let mut unfinished = before.clone();
    unfinished["native"]["native.macos-arm64-sbx"] = json!({"outcome":"failed"});
    write(&state(&w).join("state.json"), &unfinished);
    for stop in [w.release(&["--supersede"]), command(&w, "abandon")] {
        stop.stopped(2, "BLOCKED", "legacy-ownership");
    }
    write(&state(&w).join("state.json"), &before);
    w.release(&["--supersede"]).passed();
    let archive = w
        .world
        .join(format!("state/superseded-{VERSION}-22222222-g1"));
    assert_eq!(
        std::fs::read_to_string(archive.join("plan.json")).unwrap(),
        WITH_SBX
    );
    assert_eq!(claim(&w)["schema"], 2);
    assert!(w.calls("native-run ") == 4 && !w.store()["calls"].to_string().contains("sbx"));
}

#[test]
fn unresolved_legacy_ownership_refuses_supersede_and_abandon() {
    let w = W::new("pipeline::retained::ownership");
    legacy(&w, LINUX, false);
    let before = w.journal();
    let remote = claim(&w);
    for path in [
        "sbx-smoke/sbx.linux-x64",
        "preflight/linux.sbx.oci-export",
        "preflight/mac.sbx.kit-build",
        "sbx-admission/sbx.linux-x64",
    ] {
        let dir = state(&w).join(path);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir.join("intent.json"), &json!({"schema":1}));
        for stop in [w.release(&["--supersede"]), command(&w, "abandon")] {
            stop.stopped(2, "BLOCKED", "legacy-ownership");
            assert!(stop.stderr.contains("original pinned tooling"));
        }
        assert!(dir.join("intent.json").exists());
        assert_eq!(w.journal(), before);
        assert_eq!(claim(&w), remote);
        std::fs::remove_dir_all(dir).unwrap();
    }
    let mut broken = before;
    broken["sbx_smoke"]["sbx.linux-x64"] = json!({"outcome":"failed","reason_code":"cleanup"});
    write(&state(&w).join("state.json"), &broken);
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "legacy-ownership");
    assert_eq!(w.calls("dispatch "), 0);
}

#[test]
fn sealed_legacy_and_remote_only_seal_are_read_only() {
    let w = W::new("pipeline::retained::sealed");
    legacy(&w, LINUX, true);
    let original = claim(&w);
    for lost in [false, true] {
        if lost {
            std::fs::remove_dir_all(state(&w)).unwrap();
        }
        let status = command(&w, "status");
        status.passed();
        assert!(status.stdout.contains("read-only") && status.stdout.contains("sealed"));
        for stop in [
            w.release(&[]),
            w.release(&["--supersede"]),
            command(&w, "abandon"),
        ] {
            stop.stopped(2, "BLOCKED", "legacy-read-only");
        }
        assert_eq!(claim(&w), original);
        assert_eq!(w.calls("publish "), 0);
        assert_eq!(w.ci_and_build_dispatches(), 5);
    }
}

#[test]
fn legacy_tag_or_publication_blocks_even_without_a_local_seal() {
    let w = W::new("pipeline::retained::published");
    legacy(&w, MAC, false);
    w.edit(|s| s["tags"][VERSION] = json!({"commit":r(),"annotated":true,"message":"legacy"}));
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "legacy-read-only");
    w.edit(|s|{
        s["tags"]=json!({});
        s["releases"]=json!([{"id":7,"tag":VERSION,"name":VERSION,"target":r(),"body":"","draft":false,"assets":[]}]);
    });
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "legacy-read-only");
    command(&w, "abandon").stopped(2, "BLOCKED", "legacy-read-only");
    assert!(command(&w, "status").stdout.contains("published"));
}

#[test]
fn legacy_status_never_reports_an_unreachable_forge_as_unpublished() {
    let w = W::new("pipeline::retained::forge-unknown");
    legacy(&w, MAC, false);
    for op in ["tag", "releases"] {
        w.edit(|s| {
            if op == "tag" {
                s["tags"][VERSION] = json!({"commit":r(),"annotated":true,"message":"legacy"});
            } else {
                s["tags"] = json!({});
                s["releases"] = json!([{"id":7,"tag":VERSION,"name":VERSION,"target":r(),"body":"","draft":false,"assets":[]}]);
            }
            s["counters"] = json!({});
            s["faults"] = json!([{"op":op,"nth":1,"effect":"error"}]);
        });
        let status = command(&w, "status");
        status.passed();
        assert!(
            status.stdout.contains("publication state unavailable")
                && !status.stdout.contains("SUPERSEDE=1 with"),
            "{op}: {}",
            status.stdout
        );
    }
    w.edit(|s| {
        s["counters"] = json!({});
        s["faults"] = json!([]);
    });
    let status = command(&w, "status");
    assert!(status.stdout.contains("published"), "{}", status.stdout);
}

#[test]
fn lost_legacy_journal_requires_supersede_and_recovers_after_pin_crash() {
    let w = W::new("pipeline::retained::lost");
    legacy(&w, LINUX, false);
    std::fs::remove_dir_all(state(&w)).unwrap();
    std::fs::remove_dir_all(w.world.join("state/decisions")).unwrap();
    w.release(&[]).stopped(2, "BLOCKED", "legacy-unsealed");
    assert!(!state(&w).join("state.json").exists());
    w.edit(|s| s["faults"] = json!([{"op":"checkpoint:pin","nth":1,"effect":"crash"}]));
    w.release(&["--supersede"]).stopped(137, "KILLED", "killed");
    assert_eq!(claim(&w)["schema"], 1);
    assert_eq!(w.journal()["schema"], 2);
    let path = state(&w).join("superseding.json");
    let marker = read(&path);
    let mut tampered = marker.clone();
    tampered["draft_id"] = 123.into();
    write(&path, &tampered);
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "state-corrupt");
    write(&path, &marker);
    let oid = w.store()["claims"][VERSION][0].clone();
    w.edit(|s| s["claims"][VERSION][0] = "c".repeat(40).into());
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "state-foreign");
    assert_eq!(w.calls("dispatch "), 0);
    w.edit(|s| s["claims"][VERSION][0] = oid);
    w.release(&[]).passed();
    assert_eq!(claim(&w)["generation"], 2);
    assert_eq!(w.journal()["decided_at_raw"], DECISION);
}

#[test]
fn unknown_schema_and_retired_fields_never_replace_retained_state() {
    let w = W::new("pipeline::retained::invalid");
    pin(&w);
    let j = w.journal();
    let c = claim(&w);
    for (key, value) in [
        ("schema", json!(23)),
        ("schema", Value::Null),
        ("sbx_selection", Value::Null),
    ] {
        let mut bad = j.clone();
        bad[key] = value.clone();
        write(&state(&w).join("state.json"), &bad);
        w.release(&["--supersede"])
            .stopped(2, "BLOCKED", "state-corrupt");
        command(&w, "abandon").stopped(2, "BLOCKED", "state-corrupt");
        assert_eq!(w.journal(), bad);
        write(&state(&w).join("state.json"), &j);
        let mut remote = c.clone();
        remote[key] = value;
        w.edit(|s| s["claims"][VERSION][1]["claim.json"] = remote.to_string().into());
        w.release(&[]).stopped(2, "BLOCKED", "state-corrupt");
        assert_eq!(claim(&w), remote);
        w.edit(|s| s["claims"][VERSION][1]["claim.json"] = c.to_string().into());
    }
    write(&state(&w).join("superseding.json"), &json!({"schema":99}));
    w.release(&[]).stopped(2, "BLOCKED", "state-corrupt");
    assert_eq!(w.calls("dispatch "), 0);
}

#[test]
fn lost_journal_never_overwrites_unknown_plan_or_evidence() {
    let w = W::new("pipeline::retained::orphan");
    pin(&w);
    let dir = state(&w);
    std::fs::remove_file(dir.join("state.json")).unwrap();
    let path = dir.join("plan.json");
    let original = std::fs::read(&path).unwrap();
    let future = json!({"schema":34});
    write(&path, &future);
    w.release(&[]).stopped(2, "BLOCKED", "state-corrupt");
    assert_eq!(read(&path), future);
    std::fs::write(path, original).unwrap();
    let path = dir.join("evidence/release-evidence.json");
    write(&path, &future);
    w.release(&["--supersede"])
        .stopped(2, "BLOCKED", "state-corrupt");
    assert_eq!(read(&path), future);
    assert!(!dir.join("state.json").exists());
    assert_eq!(w.calls("dispatch "), 0);
}

#[test]
fn explicit_destination_and_saved_destination_pin_identical_obligations() {
    let w = W::new("pipeline::retained::linux");
    pin(&w);
    let pinned = w.journal()["plan_sha256"].clone();
    w.release(&["--linux-host", "build@other"])
        .stopped(2, "BLOCKED", "linux-host-changed");
    w.release_linux(&[]).passed();
    assert_eq!(w.journal()["plan_sha256"], pinned);
    let ev = read(&state(&w).join("evidence/release-evidence.json"));
    for v in [
        ev.clone(),
        claim(&w),
        w.journal(),
        read(&state(&w).join("plan.json")),
    ] {
        assert_eq!(v["schema"], 2);
        assert!(!v.to_string().contains("sbx"));
    }
    assert_eq!(ev["native"].as_object().unwrap().len(), 4);
    assert_eq!(ev["assets"].as_array().unwrap().len(), 4);
    assert_eq!(w.calls("native-run "), 4);
    // A fresh attempt whose destination comes only from LINUX_HOST (nothing
    // saved in Git) pins exactly the same obligations, hosts and plan bytes.
    let explicit = W::new("pipeline::retained::linux-explicit");
    explicit.edit(|s| {
        s["source"]["config"]
            .as_object_mut()
            .unwrap()
            .remove("awman.release.linuxHost");
    });
    explicit.release_linux(&["--decided-at", DECISION]).passed();
    let obligations = |w: &W| {
        let ev = read(&state(w).join("evidence/release-evidence.json"));
        let j = w.journal();
        (
            std::fs::read(state(w).join("plan.json")).unwrap(),
            j["linux_host"].clone(),
            j["native"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ev["native"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ev["linux_host"].clone(),
            w.calls("native-run "),
        )
    };
    assert_eq!(obligations(&explicit), obligations(&w));
    assert_eq!(explicit.journal()["linux_host"], LINUX_HOST);
    let mut tampered = ev;
    tampered["sbx_limits"] = Value::Null;
    write(&state(&w).join("evidence/release-evidence.json"), &tampered);
    w.release(&[]).stopped(2, "BLOCKED", "state-corrupt");
}

#[test]
fn export_cleanup_must_match_the_owned_root_before_archival() {
    let w = W::new("pipeline::retained::reconciled");
    legacy(&w, LINUX, false);
    let path = state(&w).join("preflight/linux.sbx.oci-export");
    std::fs::create_dir_all(&path).unwrap();
    write(
        &path.join("intent.json"),
        &json!({"schema":1,"destination":LINUX_HOST,"remote_root":"/old/root"}),
    );
    let mut record =
        json!({"schema":1,"destination":LINUX_HOST,"root":"/other","cleanup_verified":true});
    write(&path.join("reconcile.json"), &record);
    command(&w, "abandon").stopped(2, "BLOCKED", "legacy-ownership");
    record["root"] = "/old/root".into();
    write(&path.join("reconcile.json"), &record);
    command(&w, "abandon").passed();
    assert!(!state(&w).exists());
    assert!(w
        .world
        .join(format!(
            "state/superseded-{VERSION}-22222222-g1/preflight/linux.sbx.oci-export/reconcile.json"
        ))
        .is_file());
}

#[test]
fn unfinished_native_cleanup_requires_the_frozen_destination() {
    let w = W::new("pipeline::retained::native");
    w.edit(|s| {
        s["faults"] = json!([{"op":"native_run:native.linux-x64-docker","nth":1,"effect":"crash"}])
    });
    w.release(&[]).stopped(137, "KILLED", "killed");
    let path = state(&w).join("native/native.linux-x64-docker/lease.json");
    let mut lease = read(&path);
    lease["host"] = "build@other".into();
    write(&path, &lease);
    command(&w, "abandon").stopped(2, "BLOCKED", "state-corrupt");
    assert!(path.exists());
    assert_eq!(w.calls("native-cancel native.linux-x64-docker"), 0);
    lease["host"] = LINUX_HOST.into();
    write(&path, &lease);
    command(&w, "abandon").passed();
    assert_eq!(w.calls("native-cancel native.linux-x64-docker"), 1);
}

#[test]
fn pinned_cleanup_must_name_both_legacy_objects_and_finish_the_repair() {
    let w = W::new("pipeline::retained::sweep");
    legacy(&w, MAC, false);
    let dir = state(&w).join("sbx-smoke/sbx.macos-arm64");
    std::fs::create_dir_all(&dir).unwrap();
    let mut sweep = json!({"schema":1,"sandbox":"old","ready_sandbox":"wrong","root":null,
                          "removed":[],"at":"2026-10-01T10:10:00Z"});
    write(
        &dir.join("intent.json"),
        &json!({"schema":2,"sandbox":"old","ready_sandbox":"ready",
           "obligation":"sbx.macos-arm64","started":"2026-10-01T10:05:00Z"}),
    );
    write(&dir.join("resume-reconcile.json"), &sweep);
    command(&w, "abandon").stopped(2, "BLOCKED", "legacy-ownership");
    sweep["ready_sandbox"] = "ready".into();
    write(&dir.join("resume-reconcile.json"), &sweep);
    let repair = state(&w).join("preflight/mac.sbx.kit-build.repair.json");
    write(&repair, &json!({"schema":1,"result":null}));
    command(&w, "abandon").stopped(2, "BLOCKED", "legacy-ownership");
    write(&repair, &json!({"schema":1,"result":"restored"}));
    command(&w, "abandon").passed();
    assert!(w
        .world
        .join(format!(
            "state/superseded-{VERSION}-22222222-g1/sbx-smoke/sbx.macos-arm64/intent.json"
        ))
        .exists());
}

#[test]
fn archived_legacy_marker_cannot_resume_as_a_fresh_attempt() {
    let w = W::new("pipeline::retained::old_marker");
    legacy(&w, MAC, false);
    let dir = state(&w);
    let archive = dir.with_file_name(format!("superseded-{VERSION}-22222222-g1"));
    std::fs::rename(&dir, &archive).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("superseding.json"),
        &json!({"schema":1,"version":VERSION,"commit":r(),
        "generation":1,"archive":archive,"timing":read(&archive.join("state.json"))["timing"]}),
    );
    w.release(&[]).stopped(2, "BLOCKED", "legacy-unsealed");
    assert_eq!(claim(&w)["generation"], 1);
    assert_eq!(w.calls("dispatch "), 0);
    w.release(&["--supersede"]).passed();
    assert_eq!(claim(&w)["generation"], 2);
    assert_eq!(claim(&w)["decided_at_raw"], DECISION);
    assert_eq!(read(&archive.join("state.json"))["schema"], 1);
}
