use super::*;
use awman_test_support::{TestCase, TestSandbox};
use std::time::Duration;

#[cfg(target_os = "linux")]
fn install_linux_ssh_fixture(s: &mut TestSandbox, transport_interrupted: bool) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let state = s.work().join("fake-ssh-state");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("calls"), b"").unwrap();
    fs::write(state.join("consume-stdin"), b"").unwrap();
    let sbx = s.bin().join("sbx");
    fs::write(
        &sbx,
        format!(
            r#"#!/bin/sh
if test "$1" = --version; then printf 'sbx version 0.54.1\n'; exit 0; fi
test "$1" = --no-input && shift
phase=$1
shift
printf '%s\n' "$phase" >> '{}'
case "$phase" in
  ls) test ! -f '{1}'/consume-stdin || cat >/dev/null; printf '[]\n' ;;
  create) test ! -f '{1}'/fail-create || exit 1 ;;
  inspect) printf '{{}}\n' ;;
  exec|run) cp .host-probe .guest-probe ;;
esac
"#,
            state.join("calls").display(),
            state.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&sbx, fs::Permissions::from_mode(0o755)).unwrap();
    s.register_exe("sbx", &sbx);

    let ssh = s.bin().join("ssh");
    fs::write(
        &ssh,
        format!(
            r#"#!/bin/bash
set -o pipefail
D='{}'
while test "$#" -gt 0; do
    case "$1" in -T) shift ;; -o) shift 2 ;; *) break ;; esac
done
shift
PATH='{}':$PATH
TMPDIR='{}'
export PATH TMPDIR
export AWMAN_SBX_FAKE_CALLS="$D/calls"
remote=$*
test ! -f "$D/hang-ssh" || exec sleep 5
tee "$D/received.sh" | sh -c "$remote"
code=$?
{}
exit "$code"
"#,
            state.display(),
            s.bin().display(),
            s.tmp().display(),
            if transport_interrupted {
                "exit 255"
            } else {
                ":"
            },
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    s.register_exe("ssh", &ssh);
    ssh
}

fn response(step: &str, workspace: &Path) -> Vec<u8> {
    match step {
        "version" => b"sbx version 0.54.1".to_vec(),
        "session" | "cleanup" => b"[]".to_vec(),
        "inspect" => br#"{"name":"awman-validate-test"}"#.to_vec(),
        "exec" | "run" => {
            fs::copy(
                workspace.join(".host-probe"),
                workspace.join(".guest-probe"),
            )
            .unwrap();
            vec![]
        }
        _ => vec![],
    }
}

#[test]
fn host_selection_runs_mac_only_unless_linux_was_requested_and_preserves_failures() {
    for (destination, expected) in [
        (None, vec![ValidationHost::Mac]),
        (
            Some("user@host"),
            vec![ValidationHost::Mac, ValidationHost::Linux("user@host")],
        ),
    ] {
        let mut visited = Vec::new();
        run_selected_hosts(destination, |host| {
            visited.push(host);
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, expected);
    }
    let mut visited = Vec::new();
    assert!(run_selected_hosts(Some("user@host"), |host| {
        visited.push(host);
        anyhow::bail!("Mac failed")
    })
    .is_err());
    assert_eq!(
        visited,
        vec![ValidationHost::Mac],
        "Mac failure must not attempt SSH"
    );
    assert!(
        run_selected_hosts(Some("user@host"), |host| {
            ensure!(host == ValidationHost::Mac, "Linux failed");
            Ok(())
        })
        .is_err(),
        "a Linux failure must fail the combined run"
    );
}

#[test]
fn logged_in_smoke_uses_no_credential_setup_and_checks_both_guest_entry_points() {
    let s = TestSandbox::for_test(TestCase::component("sbx_validation::tests::logged_in_smoke_uses_no_credential_setup_and_checks_both_guest_entry_points"));
    let mut calls = Vec::new();
    let version = smoke("awman-validate-test", &s.work(), "nonce", |step, args| {
        calls.push((
            step.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        ));
        if step == "run" {
            assert!(
                !s.work().join(".guest-probe").exists(),
                "exec witness must not satisfy run"
            );
        }
        Ok(response(step, &s.work()))
    })
    .unwrap();
    assert_eq!(version, "0.54.1");
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        STEPS
    );
    let create = &calls.iter().find(|c| c.0 == "create").unwrap().1;
    assert_eq!(
        create,
        &[
            "--no-input",
            "create",
            "--name",
            "awman-validate-test",
            "shell",
            s.work().to_str().unwrap()
        ]
    );
    assert!(calls.iter().all(|(_, args)| !args
        .iter()
        .any(|a| ["secret", "login", "--cloud"].contains(&a.as_str()))));
    let c = command(Path::new("/installed/sbx"), &s.work(), &["--version"]);
    assert_eq!(c.get_current_dir(), Some(s.work().as_path()));
    assert_eq!(
        c.get_envs().count(),
        0,
        "do not override the logged-in session with test inputs"
    );
    s.finish();
}

#[test]
fn every_partial_launch_failure_still_removes_only_the_owned_sandbox() {
    let s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::every_partial_launch_failure_still_removes_only_the_owned_sandbox",
    ));
    for fault in ["create", "inspect", "exec", "run", "stop", "restart"] {
        let workspace = s.work().join(fault);
        fs::create_dir(&workspace).unwrap();
        let mut calls = Vec::new();
        let error = smoke("awman-validate-test", &workspace, "nonce", |step, args| {
            calls.push(step.to_owned());
            if step == "remove" {
                assert_eq!(
                    args,
                    &["--no-input", "rm", "--force", "awman-validate-test"]
                );
            }
            ensure!(step != fault, "injected {fault} failure");
            Ok(response(step, &workspace))
        })
        .unwrap_err();
        assert!(error.to_string().contains(fault), "{error}");
        assert_eq!(&calls[calls.len() - 2..], &["remove", "cleanup"]);
    }
    s.finish();
}

#[test]
fn bad_session_version_and_name_collision_never_mutate_existing_sandboxes() {
    let s = TestSandbox::for_test(TestCase::component("sbx_validation::tests::bad_session_version_and_name_collision_never_mutate_existing_sandboxes"));
    for (version, listing) in [
        ("0.53.0", "[]"),
        ("unknown", "[]"),
        ("0.54.1", "{}"),
        ("0.54.1", r#"[{"name":"awman-validate-test"}]"#),
        ("0.54.1", r#"[{"name":"other"},{"unknown":"row"}]"#),
    ] {
        assert!(smoke("awman-validate-test", &s.work(), "nonce", |step, _| {
            Ok(match step {
                "version" => version.as_bytes().to_vec(),
                "session" => listing.as_bytes().to_vec(),
                _ => panic!("must refuse before {step}"),
            })
        })
        .is_err());
    }
    s.finish();
}

#[test]
fn failed_removal_partial_listing_and_leaks_never_count_as_cleaned_up() {
    let s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::failed_removal_partial_listing_and_leaks_never_count_as_cleaned_up",
    ));
    for (i, (remove_ok, listing)) in [
        (false, "[]"),
        (true, "{}"),
        (true, r#"[{"name":"other"},{"unknown":"row"}]"#),
        (true, r#"[{"name":"awman-validate-test"}]"#),
    ]
    .iter()
    .enumerate()
    {
        let workspace = s.work().join(format!("attempt-{i}"));
        fs::create_dir(&workspace).unwrap();
        assert!(
            smoke("awman-validate-test", &workspace, "nonce", |step, _| {
                ensure!(step != "remove" || *remove_ok, "remove failed");
                if step == "cleanup" {
                    return Ok(listing.as_bytes().to_vec());
                }
                Ok(response(step, &workspace))
            })
            .is_err()
        );
    }
    s.finish();
}

#[test]
fn passing_exit_without_guest_witness_is_a_failure_and_still_cleans_up() {
    let s = TestSandbox::for_test(TestCase::component("sbx_validation::tests::passing_exit_without_guest_witness_is_a_failure_and_still_cleans_up"));
    let mut removed = false;
    assert!(smoke("awman-validate-test", &s.work(), "nonce", |step, _| {
        removed |= step == "remove";
        if step == "exec" {
            return Ok(vec![]);
        }
        Ok(response(step, &s.work()))
    })
    .is_err());
    assert!(removed);
    s.finish();
}

#[test]
fn retained_report_rejects_missing_failed_or_modified_evidence() {
    let s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::retained_report_rejects_missing_failed_or_modified_evidence",
    ));
    let workspace = s.work().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut steps = BTreeMap::new();
    let version = smoke("awman-validate-test", &workspace, "nonce", |step, _| {
        let bytes = response(step, &workspace);
        fs::write(s.work().join(format!("{step}.stdout")), &bytes)?;
        fs::write(s.work().join(format!("{step}.stderr")), b"")?;
        steps.insert(step.into(), 0);
        Ok(bytes)
    })
    .unwrap();
    let mut proof = Proof {
        schema: 2,
        outcome: Outcome::Passed,
        target: TARGET.into(),
        sandbox: "awman-validate-test".into(),
        linux_host: None,
        cli_version: Some(version),
        cli_sha256: Some("a".repeat(64)),
        steps,
        files: files(&s.work()).unwrap(),
        error: None,
    };
    proof.verify(&s.work()).unwrap();
    proof.steps.remove("run");
    assert!(proof.verify(&s.work()).is_err());
    proof.steps.insert("run".into(), 1);
    assert!(proof.verify(&s.work()).is_err());
    proof.steps.insert("run".into(), 0);
    fs::write(workspace.join(".guest-probe"), b"fake").unwrap();
    assert!(proof.verify(&s.work()).is_err());
    proof.files = files(&s.work()).unwrap();
    assert!(proof.verify(&s.work()).is_err());
    fs::copy(
        workspace.join(".host-probe"),
        workspace.join(".guest-probe"),
    )
    .unwrap();
    fs::write(
        s.work().join("cleanup.stdout"),
        br#"[{"name":"awman-validate-test"}]"#,
    )
    .unwrap();
    proof.files = files(&s.work()).unwrap();
    assert!(proof.verify(&s.work()).is_err());
    fs::write(s.work().join("cleanup.stdout"), b"[]").unwrap();
    fs::remove_file(s.work().join("run.stdout")).unwrap();
    proof.files = files(&s.work()).unwrap();
    assert!(proof.verify(&s.work()).is_err());
    s.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn diagnostic_ssh_child_cannot_consume_script_and_cleanup_is_recorded() {
    let mut s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::diagnostic_ssh_child_cannot_consume_script_and_cleanup_is_recorded",
    ));
    let ssh = install_linux_ssh_fixture(&mut s, false);
    let out = s.work().join("linux-run");
    linux::run_with_ssh(
        &out,
        "user@host",
        "awman-validate-test",
        "abc123",
        &ssh,
        Duration::from_secs(10),
    )
    .unwrap();

    let received = fs::read(s.work().join("fake-ssh-state/received.sh")).unwrap();
    assert_eq!(
        received,
        linux::SCRIPT.as_bytes(),
        "SSH must receive the full script"
    );
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(out.join("receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt["exit"], 0);
    assert_eq!(receipt["steps"]["cleanup"], 0);
    assert!(fs::read_to_string(s.work().join("fake-ssh-state/calls"))
        .unwrap()
        .ends_with("ls\n"));
    assert!(fs::read_dir(s.tmp()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("awman-sbx-validation.")));
    s.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn ssh_transport_interruption_overrides_successful_remote_script_status() {
    let mut s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::ssh_transport_interruption_overrides_successful_remote_script_status",
    ));
    let ssh = install_linux_ssh_fixture(&mut s, true);
    let out = s.work().join("linux-run");
    let error = linux::run_with_ssh(
        &out,
        "user@host",
        "awman-validate-test",
        "abc123",
        &ssh,
        Duration::from_secs(10),
    )
    .unwrap_err();

    let stop = error
        .downcast_ref::<crate::release::error::Stop>()
        .expect("transport interruption is a typed stop");
    assert_eq!(stop.code, "linux-host-unreachable");
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(out.join("receipt.json")).unwrap()).unwrap();
    assert_eq!(
        receipt["exit"], 0,
        "remote script itself completed successfully"
    );
    assert_eq!(fs::read_to_string(out.join("ssh-exit.txt")).unwrap(), "255");
    s.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn diagnostic_failed_create_still_removes_its_claimed_name() {
    let mut s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::diagnostic_failed_create_still_removes_its_claimed_name",
    ));
    let ssh = install_linux_ssh_fixture(&mut s, false);
    fs::write(s.work().join("fake-ssh-state/fail-create"), b"").unwrap();
    let out = s.work().join("linux-run");
    linux::run_with_ssh(
        &out,
        "user@host",
        "awman-validate-test",
        "abc123",
        &ssh,
        Duration::from_secs(10),
    )
    .unwrap_err();
    let calls = fs::read_to_string(s.work().join("fake-ssh-state/calls")).unwrap();
    let phases: Vec<&str> = calls.lines().collect();
    let create = phases.iter().position(|p| *p == "create").unwrap();
    assert!(
        phases[create..].contains(&"rm"),
        "a create that failed after claiming its absent name must be cleaned: {phases:?}"
    );
    s.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn diagnostic_controller_deadline_bounds_a_hung_remote_step() {
    let mut s = TestSandbox::for_test(TestCase::component(
        "sbx_validation::tests::diagnostic_controller_deadline_bounds_a_hung_remote_step",
    ));
    let ssh = install_linux_ssh_fixture(&mut s, false);
    let state = s.work().join("fake-ssh-state");
    fs::write(state.join("hang-ssh"), b"").unwrap();
    let out = s.work().join("linux-run");
    let started = std::time::Instant::now();
    let error = linux::run_with_ssh(
        &out,
        "user@host",
        "awman-validate-test",
        "abc123",
        &ssh,
        Duration::from_millis(1500),
    )
    .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    s.finish();
}
