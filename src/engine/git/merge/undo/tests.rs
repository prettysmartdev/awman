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

fn kept(at: &Path) -> Kept {
    Kept {
        places: BTreeMap::new(),
        no_directories: BTreeSet::new(),
        directories: BTreeMap::new(),
        merged: at.join("merged"),
        old: OldFiles::new(at, b"reserved").unwrap(),
    }
}

/// Another process can put links into the directory with the old files.
#[test]
fn no_old_file_is_written_or_read_through_a_link() {
    let sandbox = tempfile::tempdir().unwrap();
    let at = sandbox.path().canonicalize().unwrap();
    std::fs::write(at.join("outside"), "outside").unwrap();
    for name in ["root", "merged"] {
        std::fs::create_dir(at.join(name)).unwrap();
        std::fs::write(at.join(name).join("f"), "old").unwrap();
    }
    let root = WorkTree::open(&at.join("root")).unwrap();
    let merged = WorkTree::open(&at.join("merged")).unwrap();
    let link = |kept: &Kept, name: &str| {
        let _ = std::fs::remove_file(kept.old.path.join(name));
        std::os::unix::fs::symlink(at.join("outside"), kept.old.path.join(name)).unwrap();
    };
    let paths = || BTreeSet::from([b"f".to_vec()]);

    let mut at_first = kept(&at);
    link(&at_first, "untracked-0-f");
    assert!(at_first.fill(&root, paths(), &Entries::new()).is_err());
    link(&at_first, RESERVED);
    assert!(at_first.old.reserve(b"reserved").is_err());

    // One in place of a file that awman moves aside is replaced itself.
    let kept = kept(&at);
    link(&kept, "aside-0");
    let removal = remove_written(&root, &kept, &merged, b"f", false, 0);
    assert!(matches!(removal, Removal::Done));
    // One in place of an old file is no old file.
    link(&kept, "0-f");
    let put = kept
        .old
        .tree
        .put_file(Path::new("0-f"), &root, Path::new("f"));
    assert!(put.is_err());
    assert!(!at.join("root/f").exists());
    drop((at_first, kept));
    assert_eq!(std::fs::read(at.join("outside")).unwrap(), b"outside");
    let left = WorkTree::open(&at).unwrap().names(Path::new("")).unwrap();
    assert_eq!(left.len(), 3, "{left:?}");
}

/// The directories of a merge that was killed go, but not one that is in use,
/// and not the only copy of an ignored file.
#[test]
fn leftovers_are_removed_unless_someone_needs_them() {
    let sandbox = tempfile::tempdir().unwrap();
    let at = sandbox.path().canonicalize().unwrap();
    let in_git = |name: &str| at.join(name);
    std::fs::create_dir(in_git("elsewhere")).unwrap();
    std::fs::write(in_git("elsewhere/reserve"), "").unwrap();
    std::os::unix::fs::symlink(in_git("elsewhere"), in_git("awman-merge-link")).unwrap();
    std::fs::write(in_git("ignored"), "ignored").unwrap();
    for (name, files) in [
        ("empty", &[][..]),
        ("killed", &["reserve", "0-f", "aside-0"]),
        ("linked", &["reserve", "untracked-0-ignored"]),
        ("only", &["reserve", "untracked-0-ignored"]),
        ("on-purpose", &["0-f"]),
    ] {
        let directory = in_git(&format!("awman-merge-{name}"));
        std::fs::create_dir(&directory).unwrap();
        for file in files {
            match name {
                "linked" if *file != RESERVED => {
                    std::fs::hard_link(in_git("ignored"), directory.join(file)).unwrap();
                }
                _ => std::fs::write(directory.join(file), "old").unwrap(),
            }
        }
    }
    let used = OldFiles::new(&at, b"reserved").unwrap();
    let only = in_git("awman-merge-only");
    assert_eq!(remove_leftovers(&at).unwrap(), vec![only.clone()]);
    let mut left = WorkTree::open(&at).unwrap().names(Path::new("")).unwrap();
    left.retain(|name| name.to_string_lossy().starts_with(OLD_FILES));
    left.sort();
    let mut expected = vec![
        used.path.file_name().unwrap().to_owned(),
        "awman-merge-link".into(),
        "awman-merge-on-purpose".into(),
        "awman-merge-only".into(),
    ];
    expected.sort();
    assert_eq!(left, expected);
    assert!(in_git("elsewhere/reserve").exists() && in_git("ignored").exists());
    assert_eq!(std::fs::read_dir(only).unwrap().count(), 2);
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
    let kept = kept(&at);
    let root = WorkTree::open(&at.join("root")).unwrap();
    let merged = WorkTree::open(&kept.merged).unwrap();
    let remove = |path: &str, partial| {
        let removal = remove_written(&root, &kept, &merged, path.as_bytes(), partial, 0);
        matches!(removal, Removal::Done)
    };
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
