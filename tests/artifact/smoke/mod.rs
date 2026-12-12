use crate::support;
#[test]
fn exact_executable_runs_a_command_in_a_private_repository() {
    let mut s = support::sandbox("smoke::exact_executable_runs_a_command_in_a_private_repository");
    let a = support::artifact(&mut s);
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "app")
        .file("README.md", "artifact smoke\n")
        .init();
    let out = support::run_artifact(&s, &a)
        .current_dir(repo.path())
        .args(["config", "show", "--json"])
        .run();
    out.assert_success();
    let config: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("config show --json");
    assert!(config.is_object(), "{config}");
    support::no_helpers(&s);
}

/// v0.15.0: the hosted macOS smoke job inherited an overlong ambient TMPDIR
/// and every smoke test was BLOCKED before running. The runner now chooses a
/// short private root whatever the ambient TMPDIR (an explicit invalid root
/// is reported instead). This case names that contract on the exact
/// candidate path: the sandbox's guest socket directory fits the platform
/// limit without the fallback, and the candidate runs with an overlong TMPDIR
/// in its own environment.
#[test]
fn guest_sockets_fit_whatever_the_ambient_tmpdir() {
    let mut s = support::sandbox("smoke::guest_sockets_fit_whatever_the_ambient_tmpdir");
    let a = support::artifact(&mut s);
    assert!(
        s.sock_dir().as_os_str().len() + 25 <= awman_test_support::net::MAX_SOCKET_PATH,
        "socket root {} leaves no room for a guest socket",
        s.sock_dir().display()
    );
    let long = s.work().join("T".repeat(120));
    std::fs::create_dir_all(&long).expect("overlong ambient TMPDIR");
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "app")
        .file("README.md", "long tmpdir smoke\n")
        .init();
    let out = support::run_artifact(&s, &a)
        .current_dir(repo.path())
        .env("TMPDIR", &long)
        .args(["config", "show", "--json"])
        .run();
    out.assert_success();
    support::no_helpers(&s);
}
