//! Worktree teardown against real, private Git worktrees.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use awman_test_support::fixtures::ReadOnlyDir;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::{TestCase, TestSandbox};

use crate::data::checkout_paths::teardown::{TeardownStore, TreeSnapshot};
use crate::data::cleanup::NodeIdentity;
use crate::data::config::env::EnvSnapshot;
use crate::engine::git::{GitEngine, TeardownMode};

fn sandbox(id: &'static str) -> TestSandbox {
    #[cfg(windows)]
    crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
    TestSandbox::for_test(TestCase::component(id))
}

fn env(s: &TestSandbox) -> EnvSnapshot {
    let env: std::collections::BTreeMap<String, String> = s
        .env()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    EnvSnapshot::from_full_env(env)
}

/// A worktree holding a read-only directory with a file in it, the way a Go
/// module cache or a locked-down dependency tree leaves one.
#[cfg(unix)]
fn with_read_only_tree(repo: &Repo<'_>, name: &str) -> PathBuf {
    let path = repo.worktree(name, &format!("awman/{name}"));
    let cache = path.join("cache/mod");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("dep.go"), "package dep\n").unwrap();
    set_mode(&cache, 0o555);
    path
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn registered(git: &GitEngine, repo: &Path, path: &Path) -> bool {
    git.list_worktree_entries(repo)
        .unwrap()
        .iter()
        .any(|entry| entry.path == path)
}

/// The leak: `git worktree remove --force` unregisters the worktree although
/// it could not delete the directory, which then stays on disk forever.
#[cfg(unix)]
#[test]
fn teardown_removes_a_directory_git_unregisters_but_cannot_delete() {
    let s = sandbox(
        "engine::git::teardown::tests::teardown_removes_a_directory_git_unregisters_but_cannot_delete",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let path = with_read_only_tree(&repo, "leak");
    let git = GitEngine::with_env(env(&s));

    let removed = git.remove_worktree(repo.path(), &path);

    assert!(
        !registered(&git, repo.path(), &path),
        "the registration is gone either way"
    );
    assert!(
        !path.exists(),
        "teardown unregistered the worktree but left {} ({removed:?})",
        path.display()
    );
    removed.unwrap();
}

/// The directory outcome is reported apart from the registration, and enough
/// is recorded to recognise the leftover later.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_deleted_is_reported_and_recorded() {
    let s = sandbox(
        "engine::git::teardown::tests::a_directory_that_cannot_be_deleted_is_reported_and_recorded",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let parent = s.work().join("trees");
    std::fs::create_dir(&parent).unwrap();
    let path = repo.worktree("trees/stuck", "awman/stuck");
    let git = GitEngine::with_env(env(&s));
    // Its contents can go, but nothing can be unlinked from the parent, by
    // root either.
    let held = ReadOnlyDir::new(&parent);

    let outcome = git
        .teardown_worktree(repo.path(), &path, TeardownMode::Discard, None)
        .unwrap();
    let record = TeardownStore::from_env(git.env())
        .unwrap()
        .load(&path)
        .unwrap()
        .expect("the leftover keeps its cleanup identity");
    held.restore();

    assert!(!outcome.is_complete());
    let reason = outcome.incomplete_reason().unwrap();
    assert!(reason.contains(&path.display().to_string()), "{reason}");
    assert!(!registered(&git, repo.path(), &path));
    assert!(path.is_dir());
    assert_eq!(record.repo_root, repo.path());
    assert_eq!(
        record.node,
        NodeIdentity::from_metadata(&std::fs::symlink_metadata(&path).unwrap())
    );
    let left = TreeSnapshot::read(&path, &mut || Ok(())).unwrap();
    assert_eq!(record.leftover, Some(left.fingerprint()));
}

#[test]
fn a_refused_teardown_keeps_registration_and_directory() {
    let s = sandbox(
        "engine::git::teardown::tests::a_refused_teardown_keeps_registration_and_directory",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let git = GitEngine::with_env(env(&s));

    let dirty = repo.worktree("dirty", "awman/dirty");
    std::fs::write(dirty.join("new.txt"), "work").unwrap();
    git.teardown_worktree(repo.path(), &dirty, TeardownMode::CleanOnly, None)
        .unwrap_err();

    let locked = repo.worktree("locked", "awman/locked");
    repo.git(&["worktree", "lock", locked.to_str().unwrap()]);
    git.teardown_worktree(repo.path(), &locked, TeardownMode::Discard, None)
        .unwrap_err();

    for path in [&dirty, &locked] {
        assert!(registered(&git, repo.path(), path));
        assert!(path.join("a").exists());
    }
    assert!(dirty.join("new.txt").exists());

    // Nothing awman or Git knows about is ever deleted.
    let foreign = s.work().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    git.teardown_worktree(repo.path(), &foreign, TeardownMode::Discard, None)
        .unwrap_err();
    assert!(foreign.is_dir());
}

#[cfg(unix)]
#[test]
fn a_link_at_the_worktree_path_is_refused_and_its_target_kept() {
    let s = sandbox(
        "engine::git::teardown::tests::a_link_at_the_worktree_path_is_refused_and_its_target_kept",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let git = GitEngine::with_env(env(&s));
    let path = repo.worktree("wt", "awman/wt");
    let moved = s.work().join("moved");
    std::fs::rename(&path, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &path).unwrap();

    git.teardown_worktree(repo.path(), &path, TeardownMode::Discard, None)
        .unwrap_err();

    assert!(moved.join("a").exists());
}

/// In `CleanOnly` mode the leftover is deleted only when every file in it was
/// there, unchanged, when Git found the worktree clean.
#[cfg(unix)]
#[test]
fn clean_only_finishes_a_known_leftover() {
    let s = sandbox("engine::git::teardown::tests::clean_only_finishes_a_known_leftover");
    let repo = RepoBuilder::new(&s, "app")
        .file("a", "a")
        .file(".gitignore", "cache/\n")
        .init();
    let path = with_read_only_tree(&repo, "clean");
    let git = GitEngine::with_env(env(&s));

    git.remove_clean_worktree(repo.path(), &path).unwrap();
    assert!(!path.exists());

    let known = s.work().join("known");
    std::fs::create_dir(&known).unwrap();
    std::fs::write(known.join("old"), "old").unwrap();
    let before = TreeSnapshot::read(&known, &mut || Ok(())).unwrap();
    assert!(before.is_remainder_of(&before));
    std::fs::write(known.join("late"), "written meanwhile").unwrap();
    let after = TreeSnapshot::read(&known, &mut || Ok(())).unwrap();
    assert!(!after.is_remainder_of(&before));
}
