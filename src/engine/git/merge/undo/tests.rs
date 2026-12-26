//! Failures that the public interface can't bring about in a short time.

use std::path::Path;
use std::time::Duration;

use super::super::{has_repository, FastForward};
use super::*;
use crate::data::config::env::EnvSnapshot;
use crate::engine::git::live_commit::LogSink;
use crate::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

/// An environment in which Git does `then` after it has changed the files.
fn env_with_git(s: &TestSandbox, then: &str) -> EnvSnapshot {
    let bin = s.root().join("shim");
    std::fs::create_dir_all(&bin).unwrap();
    let mut env = s.env().clone();
    let path = env.get_str("PATH").unwrap().to_owned();
    env.prepend_path(&bin);
    let body = format!(
        "#!/bin/sh\nPATH='{path}'\ncase \" $* \" in *\" read-tree -m -u \"*) \
         git \"$@\"; {then};; esac\nexec git \"$@\"\n"
    );
    std::fs::write(bin.join("git"), body).unwrap();
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(bin.join("git"), executable).unwrap();
    EnvSnapshot::from_full_env(
        env.iter()
            .map(|(k, v)| (k.to_str().unwrap().into(), v.to_str().unwrap().into()))
            .collect(),
    )
}

/// Git gets ten minutes to write the files. If it needs longer, it is killed.
#[test]
fn a_merge_that_exceeds_its_time_limit_is_taken_back() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::merge::undo::tests::a_merge_that_exceeds_its_time_limit_is_taken_back",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a\n").init();
    repo.create_branch("side").checkout("side");
    repo.write("a", "side\n").write("new/s", "s\n");
    repo.commit("on side");
    repo.checkout("main");

    let env = env_with_git(&s, "sleep 600");
    let engine = GitEngine::with_env(env);
    let mut merge = Merge::open(&engine, repo.path(), "side", "branch")
        .unwrap()
        .unwrap();
    merge.checkout.set_timeout(Duration::from_secs(5));
    let result = merge.commit(FastForward::Allowed, None, &[], true, &mut LogSink);

    let error = result.err().expect("the time limit").to_string();
    assert!(
        error.contains("the tracked files are as they were"),
        "{error}"
    );
    assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"a\n");
    assert!(!repo.path().join("new").exists());
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    s.finish();
}

/// As root, no directory is unreadable, but a file is one in this respect.
#[test]
fn an_unreadable_directory_is_named() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::merge::undo::tests::an_unreadable_directory_is_named",
    ));
    std::fs::write(s.work().join("closed"), "").unwrap();
    let root: &Path = &s.work().canonicalize().unwrap();
    let error = has_repository(root, b"closed", &Default::default()).unwrap_err();
    assert!(error.to_string().contains("merge: closed: "), "{error}");
    s.finish();
}
