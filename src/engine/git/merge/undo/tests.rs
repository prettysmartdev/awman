//! Failures that the public interface can't bring about in a short time.

use std::path::Path;
use std::time::Duration;

use super::super::{has_repository, FastForward, Merged};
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
    assert!(error.contains("the files are as they were"), "{error}");
    assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"a\n");
    assert!(!repo.path().join("new").exists());
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    s.finish();
}

/// The message for the commit of a squash belongs to its files and index.
#[test]
fn a_squash_that_cannot_be_taken_back_keeps_its_message() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::merge::undo::tests::a_squash_that_cannot_be_taken_back_keeps_its_message",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a\n").init();
    repo.create_branch("side").checkout("side");
    repo.write("a", "side\n").commit("on side");
    repo.checkout("main");
    let engine = GitEngine::with_env(env_with_git(&s, "exit"));
    let merge = Merge::open(&engine, repo.path(), "side", "branch")
        .unwrap()
        .unwrap();
    let Merged::Staged(squashed) = merge.squash(&mut LogSink).unwrap() else {
        panic!("the squash is staged");
    };
    let (lock, message) = (".git/index.lock", ".git/SQUASH_MSG");
    let reason = EngineError::Git("a reason".into());
    std::fs::write(repo.path().join(lock), "").unwrap();
    let error = merge.undo_squash(&squashed, &reason).to_string();
    assert!(
        error.contains("still have the result of the merge"),
        "{error}"
    );
    assert!(repo.path().join(message).exists());
    assert_eq!(repo.git(&["status", "--porcelain"]), "M  a");

    std::fs::remove_file(repo.path().join(lock)).unwrap();
    let error = merge.undo_squash(&squashed, &reason).to_string();
    assert!(
        error.contains("and the files are as they were: a reason"),
        "{error}"
    );
    assert!(!repo.path().join(message).exists());
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    s.finish();
}

/// A file or link that is saved after the comparison is put back.
#[test]
fn a_file_is_compared_again_before_it_is_removed() {
    let sandbox = tempfile::tempdir().unwrap();
    let at = sandbox.path().canonicalize().unwrap();
    for name in ["root", "merged"] {
        std::fs::create_dir(at.join(name)).unwrap();
        std::fs::write(at.join(name).join("same"), "merged").unwrap();
    }
    for name in ["edited", "begun", "link"] {
        std::fs::write(at.join("merged").join(name), "merged").unwrap();
    }
    std::fs::write(at.join("root/edited"), "mine").unwrap();
    std::fs::write(at.join("root/begun"), "mer").unwrap();
    std::os::unix::fs::symlink("mine", at.join("root/link")).unwrap();
    let kept = Kept {
        places: BTreeMap::new(),
        no_directories: BTreeSet::new(),
        merged: at.join("merged"),
        directory: tempfile::tempdir_in(&at).unwrap(),
    };
    let root = WorkTree::open(&at.join("root")).unwrap();
    let merged = WorkTree::open(&kept.merged).unwrap();
    let remove =
        |path: &str, partial| remove_written(&root, &kept, &merged, path.as_bytes(), partial);
    for name in ["edited", "begun", "link"] {
        assert!(!remove(name, false), "{name}");
    }
    assert!(!remove("edited", true));
    assert_eq!(std::fs::read(at.join("root/edited")).unwrap(), b"mine");
    assert_eq!(std::fs::read(at.join("root/begun")).unwrap(), b"mer");
    let link = std::fs::read_link(at.join("root/link")).unwrap();
    assert_eq!(link, Path::new("mine"));
    assert!(remove("begun", true) && remove("same", false));
    assert!(!at.join("root/begun").exists() && !at.join("root/same").exists());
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
