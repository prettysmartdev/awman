use super::*;

#[test]
fn decision_commands_preserve_rehearsal_modes_and_reject_ambiguous_modes() {
    let s = sandbox("release_contract::decide_modes");
    let state = s.work().join("state");
    for (flags, expected) in [
        (vec!["--rehearse"], "REHEARSE=1"),
        (
            vec!["--rehearsal-repo", "example/disposable"],
            "REHEARSAL_REPO=example/disposable",
        ),
    ] {
        let mut args = vec![
            "release",
            "decide",
            "--state",
            state.to_str().unwrap(),
            "--version",
            "v1.2.3",
        ];
        args.extend(flags);
        let out = s
            .command(awman_test_support::cargo_bin!("xtask"))
            .args(args)
            .run();
        out.assert_success();
        assert!(out
            .stdout_text()
            .lines()
            .any(|l| l.starts_with("make release ") && l.ends_with(expected)));
    }
    let out = s
        .command(awman_test_support::cargo_bin!("xtask"))
        .args([
            "release",
            "decide",
            "--state",
            state.to_str().unwrap(),
            "--version",
            "v1.2.3",
            "--rehearse",
            "--rehearsal-repo",
            "example/disposable",
        ])
        .run();
    assert_eq!(out.exit, awman_test_support::Exit::Code(2));
}

#[test]
fn doctor_rejects_release_only_flags_and_repair_without_exercise_before_state() {
    let s = sandbox("release_contract::doctor_modes");
    let state = s.work().join("state");
    for flags in [
        vec!["--repair"],
        vec!["--yes"],
        vec!["--supersede"],
        vec!["--takeover", "owner"],
        vec!["--decided-at", "2026-12-10T10:00:00Z"],
        vec!["--rehearsal-repo", "example/rehearsal"],
    ] {
        let mut args = vec!["release", "doctor", "--state", state.to_str().unwrap()];
        args.extend(flags);
        let out = s
            .command(awman_test_support::cargo_bin!("xtask"))
            .args(args)
            .run();
        assert_eq!(
            out.exit,
            awman_test_support::Exit::Code(2),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!state.exists());
    }
}

#[test]
fn decision_helper_captures_original_timestamp_without_creating_an_attempt() {
    let s = sandbox("release_contract::decide");
    let state = s.work().join("state");
    let raw = "2026-12-10T10:00:00.000+00:00";
    let args = [
        "release",
        "decide",
        "--state",
        state.to_str().unwrap(),
        "--version",
        "v1.2.3",
        "--decided-at",
        raw,
    ];
    let out = s
        .command(awman_test_support::cargo_bin!("xtask"))
        .args(args)
        .run();
    out.assert_success();
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("DECIDED_AT={raw}")));
    assert!(state.join("decisions/production-v1.2.3.json").is_file());
    assert!(!state.join("v1.2.3").exists());
    let out = s
        .command(awman_test_support::cargo_bin!("xtask"))
        .args([
            "release",
            "decide",
            "--state",
            state.to_str().unwrap(),
            "--version",
            "v1.2.3",
            "--decided-at",
            "2026-12-10T10:01:00Z",
        ])
        .run();
    assert_eq!(out.exit, awman_test_support::Exit::Code(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("never replaced"));
}
