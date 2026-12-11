//! Controller wiring at the CLI boundary, using only the registered fault world.
use super::*;
use std::time::Duration;

const DECISION: &str = "2026-10-01T09:57:00.000+00:00";

fn fault(w: &W, value: Value) {
    std::fs::write(
        w.world.join("preflight.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

#[test]
fn exercised_admission_stops_before_push_claim_or_dispatch_and_doctor_shares_it() {
    let w = W::new("pipeline::reliability::admission");
    fault(
        &w,
        json!({"linux.sbx.oci-export":{"outcome":"blocked","code":"sbx-oci-export-unsupported"}}),
    );
    w.release_linux(&[])
        .stopped(2, "BLOCKED", "sbx-oci-export-unsupported");
    for op in ["push", "write_claim", "dispatch"] {
        assert_eq!(w.calls(op), 0, "{op}");
    }
    let out = w.xtask(&[
        "release",
        "doctor",
        "--world",
        w.world.to_str().unwrap(),
        "--linux-host",
        LINUX_HOST,
        "--exercise",
    ]);
    out.stopped(2, "BLOCKED", "sbx-oci-export-unsupported");
    let inspected = w.xtask(&[
        "release",
        "doctor",
        "--world",
        w.world.to_str().unwrap(),
        "--linux-host",
        LINUX_HOST,
    ]);
    inspected.passed();
    assert!(
        inspected.stdout.contains("NOT EXERCISED"),
        "{}",
        inspected.stdout
    );
}

#[test]
fn builder_repair_is_wired_before_dispatch_and_is_bounded_across_invocations() {
    let w = W::new("pipeline::reliability::repair");
    fault(&w, json!({"mac.sbx.kit-build":{"outcome":"readonly"}}));
    let first = w.release_linux(&["--decided-at", DECISION]);
    first.stopped(2, "BLOCKED", "sbx-builder-storage");
    assert!(
        first.stderr.contains(&format!(
            "make release VERSION={VERSION} DECIDED_AT={DECISION} LINUX_HOST={LINUX_HOST}"
        )),
        "{}",
        first.stderr
    );
    assert!(!first.stderr.contains("SUPERSEDE=1"));
    w.release_linux(&[])
        .stopped(2, "BLOCKED", "sbx-builder-storage");
    assert_eq!(
        std::fs::read_to_string(w.world.join("preflight-calls.log"))
            .unwrap()
            .lines()
            .filter(|l| *l == "restart mac.sbx.kit-build")
            .count(),
        1
    );
    assert_eq!(w.calls("dispatch"), 0);
    let restored = W::new("pipeline::reliability::repair-restored");
    fault(
        &restored,
        json!({"mac.sbx.kit-build":{"outcome":"readonly-then-ok"}}),
    );
    restored.release_linux(&[]).passed();
    let report: Value = serde_json::from_slice(
        &std::fs::read(
            restored
                .world
                .join(format!("state/{VERSION}/preflight/report.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "mac.sbx.kit-build" && c["repair"]["result"] == "restored"));
}

#[test]
fn decision_helper_preserves_raw_identity_and_rejects_replacement_before_admission() {
    let w = W::new("pipeline::reliability::decision");
    let state = w.world.join("state");
    w.xtask(&[
        "release",
        "decide",
        "--state",
        state.to_str().unwrap(),
        "--version",
        VERSION,
        "--decided-at",
        DECISION,
    ])
    .passed();
    fault(&w, json!({"mac.sbx.kit-build":{"outcome":"readonly"}}));
    let run = w.release_linux(&[]);
    run.stopped(2, "BLOCKED", "sbx-builder-storage");
    assert!(run.stderr.contains(DECISION));
    let before = std::fs::read(w.world.join("preflight-calls.log")).unwrap();
    w.release_linux(&["--decided-at", "2026-10-01T09:56:00Z"])
        .stopped(2, "BLOCKED", "usage");
    assert_eq!(w.calls("dispatch"), 0);
    assert_eq!(
        std::fs::read(w.world.join("preflight-calls.log")).unwrap(),
        before
    );
}

#[test]
fn unacquired_runner_has_no_fast_queue_and_retry_exhaustion_survives_resume() {
    let w = W::new("pipeline::reliability::unacquired");
    w.edit(|s| {
        s["script"]["builds"]["awman-macos-arm64"] =
            json!({"queue_s":901,"run_s":0,"fail":{"1":"unacquired","2":"unacquired"}});
    });
    w.release(&[]).stopped(2, "BLOCKED", "build-infrastructure");
    let reruns = w.calls("rerun ");
    assert_eq!(reruns, 1);
    let completed = w.journal()["builds"]["awman-linux-amd64"].clone();
    w.release(&[]).stopped(2, "BLOCKED", "build-infrastructure");
    assert_eq!(w.calls("rerun "), reruns);
    assert_eq!(w.journal()["builds"]["awman-linux-amd64"], completed);
    let ledger =
        std::fs::read_to_string(w.world.join(format!("state/{VERSION}/timings.jsonl"))).unwrap();
    let events: Vec<Value> = ledger
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let unacquired: Vec<_> = events
        .iter()
        .filter(|e| {
            e["event"] == "hosted.job.unacquired" || e["input"]["event"] == "hosted.job.unacquired"
        })
        .collect();
    assert!(!unacquired.is_empty(), "no unacquired event in {ledger}");
    assert!(ledger.contains("hosted.job.acquisition-wait"));
}

// The release driver runs on the release Mac and handles SIGINT/SIGTERM only on
// Unix (`release::interrupt_flag`); Windows has no interrupt contract to test.
#[cfg(unix)]
#[test]
fn ctrl_c_acknowledges_while_a_transfer_is_held_and_keeps_completed_work_for_resume() {
    let w = W::new("pipeline::reliability::interrupt");
    w.edit(|s| {
        s["script"]["native"]["native.linux-x64"] = json!({"hold_upload":true});
        s["script"]["builds"]["awman-macos-arm64"]["queue_s"] = 3600.into();
    });
    let mut child = w
        .sandbox
        .command(awman_test_support::cargo_bin!("xtask"))
        .args([
            "release",
            "run",
            "--world",
            w.world.to_str().unwrap(),
            "--linux-host",
            LINUX_HOST,
            "--decided-at",
            DECISION,
        ])
        .deadline(Duration::from_secs(40))
        .spawn();
    child.wait_for_stdout(
        "collect: native native.linux-x64: staging",
        Duration::from_secs(15),
    );
    let at = std::time::Instant::now();
    child.interrupt();
    let text = child.wait_for_stdout("interrupt received; stopping", Duration::from_secs(2));
    assert!(at.elapsed() < Duration::from_secs(2), "ack delayed");
    assert!(text.contains("Completed work is kept"));
    assert_eq!(child.wait(Duration::from_secs(15)), Exit::Code(130));
    assert!(
        at.elapsed() < Duration::from_secs(15),
        "cleanup exceeded bound"
    );
    let stdout = child.stdout_so_far();
    assert!(
        stdout.contains("cleanup:") && stdout.contains("continues on GitHub"),
        "{stdout}"
    );
    let stderr = child.stderr_so_far();
    assert!(
        stderr.contains(&format!(
            "make release VERSION={VERSION} DECIDED_AT={DECISION} LINUX_HOST={LINUX_HOST}"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("SUPERSEDE=1"));
    let j = w.journal();
    let completed = j["builds"]["awman-linux-amd64"].clone();
    assert!(!j["native_stage"]["native.linux-x64"].is_null());
    std::fs::write(w.world.join("release-upload.native.linux-x64"), "").unwrap();
    w.release_linux(&[]).passed();
    assert_eq!(w.journal()["decided_at_raw"], DECISION);
    assert_eq!(w.journal()["builds"]["awman-linux-amd64"], completed);
}

#[test]
fn one_supersede_preserves_decision_and_a_successor_transient_stop_is_a_resume() {
    let w = W::new("pipeline::reliability::supersede");
    w.edit(|s| s["script"]["ci"]["fail"] = json!({"1":"product"}));
    let product = w.release_linux(&["--decided-at", DECISION]);
    product.stopped(1, "FAILED", "ci-failed");
    assert!(product.stderr.contains("start one new attempt"));
    assert!(
        product.stderr.contains(&format!(
            "DECIDED_AT={DECISION} LINUX_HOST={LINUX_HOST} SUPERSEDE=1"
        )),
        "{}",
        product.stderr
    );
    w.edit(|s| {
        s["script"]["ci"]["fail"] = json!({});
        s["script"]["builds"]["awman-macos-arm64"] =
            json!({"queue_s":901,"fail":{"1":"unacquired","2":"unacquired"}});
    });
    let transient = w.release_linux(&["--supersede"]);
    transient.stopped(2, "BLOCKED", "build-infrastructure");
    assert_eq!(w.journal()["generation"], 2);
    assert_eq!(w.journal()["decided_at_raw"], DECISION);
    assert!(transient.stderr.contains(DECISION));
    assert!(
        !transient.stderr.contains("SUPERSEDE=1"),
        "{}",
        transient.stderr
    );
}

#[test]
fn claim_recovery_retains_raw_decision_when_local_decision_and_journal_are_lost() {
    let w = W::new("pipeline::reliability::claim-decision");
    w.edit(|s| s["script"]["confirm"] = false.into());
    w.release_linux(&["--decided-at", DECISION])
        .stopped(2, "BLOCKED", "not-confirmed");
    std::fs::remove_file(w.world.join(format!("state/{VERSION}/state.json"))).unwrap();
    std::fs::remove_file(
        w.world
            .join(format!("state/decisions/production-{VERSION}.json")),
    )
    .unwrap();
    w.edit(|s| s["script"]["confirm"] = true.into());
    w.release_linux(&[]).passed();
    assert_eq!(w.journal()["decided_at_raw"], DECISION);
}
