use crate::support;
#[cfg(target_os = "macos")]
use awman_test_support::capability::PreviousRelease;
#[test]
#[cfg(target_os = "macos")]
fn published_previous_protocol_is_accepted_by_exact_candidate() {
    let mut s = support::sandbox(
        "upgrade_policy::published_previous_protocol_is_accepted_by_exact_candidate",
    );
    let a = support::artifact(&mut s);
    let previous = s.require::<PreviousRelease>();
    s.grant(&previous);
    let old = support::run_exact(&s, &previous.exe)
        .arg("__awman-builtin-info")
        .run();
    old.assert_success();
    let old: serde_json::Value = serde_json::from_slice(&old.stdout).unwrap();
    let current = support::info(&s, &a);
    let protocol = old["worker_protocol"]
        .as_str()
        .expect("published previous protocol");
    assert!(
        current["worker_protocol"] == protocol
            || current["upgradable_from"]
                .as_array()
                .expect("upgrade policy must be retained in artifact")
                .iter()
                .any(|v| v == protocol),
        "candidate does not accept published protocol {protocol}: {current}"
    );
}

/// The first Linux builtin candidate has no published builtin predecessor.
/// Its retained worker protocol policy must still be complete and unambiguous.
#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn linux_candidate_retains_an_unambiguous_worker_protocol_policy() {
    let mut s = support::sandbox(
        "upgrade_policy::linux_candidate_retains_an_unambiguous_worker_protocol_policy",
    );
    let a = support::artifact(&mut s);
    let info = support::info(&s, &a);
    let current = info["worker_protocol"]
        .as_str()
        .expect("worker protocol retained");
    assert!(!current.is_empty());
    let predecessors = info["upgradable_from"]
        .as_array()
        .expect("upgrade policy retained");
    let mut unique = std::collections::BTreeSet::new();
    for value in predecessors {
        let protocol = value.as_str().expect("protocol string");
        assert!(!protocol.is_empty());
        assert_ne!(protocol, current);
        assert!(
            unique.insert(protocol),
            "duplicate upgrade protocol {protocol}"
        );
    }
}

#[test]
#[cfg(any(windows, all(target_os = "linux", not(target_arch = "x86_64"))))]
fn unavailable_builtin_worker_cannot_advertise_or_accept_upgrade_protocol() {
    let mut s = support::sandbox(
        "upgrade_policy::unavailable_builtin_worker_cannot_advertise_or_accept_upgrade_protocol",
    );
    let a = support::artifact(&mut s);
    // Windows and Linux ARM64 ship no builtin worker. They must neither
    // advertise a protocol nor enter a worker supplied with an upgrade's
    // inherited-descriptor argv. Exercise the exact bytes offline with no
    // executable search path, including both metadata routes.
    for args in [
        vec!["__awman-builtin-info"],
        vec!["__awman-builtin-kernel-check"],
        vec!["machine", "--config-fd=96"],
    ] {
        let out = support::run_artifact(&s, &a)
            .args(args)
            .env("PATH", "")
            .run();
        assert_eq!(out.exit, awman_test_support::Exit::Code(70), "{out:?}");
        assert!(
            out.stdout.is_empty(),
            "unsupported worker advertised a protocol: {out:?}"
        );
        assert!(
            out.stderr_text()
                .contains("this build has no builtin runtime worker"),
            "{out:?}"
        );
    }
    support::no_helpers(&s);
    s.finish();
}
