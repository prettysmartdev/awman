//! Read-only queries against a real, private Git checkout.

use super::*;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

/// Git waits for the other end of a FIFO. A query has to end all the same.
#[test]
fn a_query_ends_when_git_waits_for_a_fifo() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::a_query_ends_when_git_waits_for_a_fifo",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = s
        .env()
        .iter()
        .map(|(k, v)| (k.to_str().unwrap().into(), v.to_str().unwrap().into()))
        .collect();
    let env = EnvSnapshot::from_full_env(env);
    let private = PrivateIndex::open(&env, repo.path()).unwrap();
    let status = ["status", "--porcelain"];
    let short = Duration::from_millis(300);
    assert!(private.output(&status).unwrap().status.success());

    s.command("mkfifo")
        .arg(repo.path().join(".gitignore"))
        .run()
        .assert_success();
    let error = private.output_within(&status, short).unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error}");
    s.finish();
}
