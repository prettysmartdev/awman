//! Git metadata publication through the production `GitMetadataCopy` API:
//! Git's `<name>.lock` protocol (exclusive create, complete write, rename),
//! refusal of a foreign lock, of links and of a destination changed since the
//! private snapshot, and cleanup of only the lock this process created.
use crate::support;
use awman::data::fs::git_metadata::{GitMetadataCopy, MetadataPublishError, MetadataSnapshot};
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::RepoBuilder;
use std::io::Read;
use std::path::Path;

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A reader that yields `good` bytes and then fails, as an interrupted copy.
struct FailingReader {
    good: Vec<u8>,
}
impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.good.is_empty() {
            return Err(std::io::Error::other("injected write failure"));
        }
        let n = buf.len().min(self.good.len());
        buf[..n].copy_from_slice(&self.good[..n]);
        self.good.drain(..n);
        Ok(n)
    }
}

#[test]
fn an_existing_lock_fails_cleanly_and_leaves_lock_and_index_untouched() {
    let s = support::sandbox(
        "data::index_publication::an_existing_lock_fails_cleanly_and_leaves_lock_and_index_untouched",
    );
    let git = s.work().join("git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("index"), "live index").unwrap();
    std::fs::write(git.join("index.lock"), "held by git").unwrap();
    let source = s.work().join("private-index");
    std::fs::write(&source, "replacement").unwrap();
    let expected = GitMetadataCopy::snapshot(&git.join("index")).unwrap();

    let error = GitMetadataCopy::publish(&source, &git.join("index"), &expected).unwrap_err();
    assert!(
        matches!(&error, MetadataPublishError::Locked(lock) if lock.ends_with("index.lock")),
        "{error:?}"
    );
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"live index");
    assert_eq!(
        std::fs::read(git.join("index.lock")).unwrap(),
        b"held by git"
    );
    // The generic copy honours the same lock.
    let copy = GitMetadataCopy::copy(&source, &git.join("index")).unwrap_err();
    assert_eq!(copy.kind(), std::io::ErrorKind::AlreadyExists, "{copy}");
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"live index");
    assert_eq!(dir_names(&git), ["index", "index.lock"]);
    s.finish();
}

#[test]
fn an_interrupted_write_keeps_the_previous_index_and_removes_only_its_own_lock() {
    let s = support::sandbox(
        "data::index_publication::an_interrupted_write_keeps_the_previous_index_and_removes_only_its_own_lock",
    );
    let git = s.work().join("git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("index"), "previous complete index").unwrap();
    let expected = GitMetadataCopy::snapshot(&git.join("index")).unwrap();
    let mut input = FailingReader {
        good: b"partial".to_vec(),
    };
    let error = GitMetadataCopy::prepare_from(&mut input, &git.join("index"), Some(&expected))
        .err()
        .expect("injected failure");
    assert!(
        matches!(error, MetadataPublishError::Io { .. }),
        "{error:?}"
    );
    assert!(
        input.good.is_empty(),
        "the read failure must follow a partial copy"
    );
    assert!(
        error.to_string().contains("injected write failure"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(git.join("index")).unwrap(),
        b"previous complete index"
    );
    assert_eq!(dir_names(&git), ["index"]);

    // A prepared publication holds complete bytes only in the lock; the live
    // name is untouched until commit, and dropping it removes the lock.
    let pending = GitMetadataCopy::prepare_from(
        &mut b"complete replacement".as_slice(),
        &git.join("index"),
        Some(&expected),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(git.join("index.lock")).unwrap(),
        b"complete replacement"
    );
    assert_eq!(
        std::fs::read(git.join("index")).unwrap(),
        b"previous complete index"
    );
    drop(pending);
    assert_eq!(dir_names(&git), ["index"]);
    s.finish();
}

#[test]
fn a_destination_changed_since_the_snapshot_is_refused_not_overwritten() {
    let s = support::sandbox(
        "data::index_publication::a_destination_changed_since_the_snapshot_is_refused_not_overwritten",
    );
    let git = s.work().join("git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("index"), "snapshot").unwrap();
    let expected = GitMetadataCopy::snapshot(&git.join("index")).unwrap();
    let source = s.work().join("private-index");
    std::fs::write(&source, "private result").unwrap();
    std::fs::write(git.join("index"), "staged after the snapshot").unwrap();

    let error = GitMetadataCopy::publish(&source, &git.join("index"), &expected).unwrap_err();
    assert!(
        matches!(error, MetadataPublishError::Changed(_)),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read(git.join("index")).unwrap(),
        b"staged after the snapshot"
    );
    assert_eq!(dir_names(&git), ["index"]);

    // An index created since an absent snapshot is also newer state.
    std::fs::remove_file(git.join("index")).unwrap();
    let absent = GitMetadataCopy::snapshot(&git.join("index")).unwrap();
    assert!(absent.is_absent());
    std::fs::write(git.join("index"), "created meanwhile").unwrap();
    let error = GitMetadataCopy::publish(&source, &git.join("index"), &absent).unwrap_err();
    assert!(
        matches!(error, MetadataPublishError::Changed(_)),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read(git.join("index")).unwrap(),
        b"created meanwhile"
    );

    // With a matching snapshot the publication replaces it.
    let expected = MetadataSnapshot::of_bytes(b"created meanwhile");
    GitMetadataCopy::publish(&source, &git.join("index"), &expected).unwrap();
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"private result");
    assert_eq!(dir_names(&git), ["index"]);
    s.finish();
}

#[test]
fn publication_replaces_the_entry_with_a_complete_git_valid_index() {
    let s = support::sandbox(
        "data::index_publication::publication_replaces_the_entry_with_a_complete_git_valid_index",
    );
    s.require::<LocalGit>();
    let repo = RepoBuilder::new(&s, "repo").file("a.txt", "a").init();
    let index = repo.path().join(".git/index");
    // Private snapshot, then a private staging result built by real Git.
    let private = s.work().join("private-index");
    let expected = GitMetadataCopy::mirror(&index, &private).unwrap();
    assert_eq!(expected, GitMetadataCopy::snapshot(&index).unwrap());
    repo.write("staged.txt", "new");
    let added = s
        .command("git")
        .args(["add", "staged.txt"])
        .current_dir(repo.path())
        .env("GIT_INDEX_FILE", &private)
        .label("git add (private index)")
        .run();
    added.assert_success();
    // A hard link to the old entry proves replacement, not in-place writes.
    let witness = s.work().join("old-index-witness");
    std::fs::hard_link(&index, &witness).unwrap();
    let before = std::fs::read(&witness).unwrap();

    GitMetadataCopy::publish(&private, &index, &expected).unwrap();
    assert_eq!(
        std::fs::read(&index).unwrap(),
        std::fs::read(&private).unwrap()
    );
    assert_eq!(std::fs::read(&witness).unwrap(), before);
    assert!(!repo.path().join(".git/index.lock").exists());
    let status = repo.git(&["status", "--porcelain"]);
    assert!(status.contains("A  staged.txt"), "{status}");
    assert!(!status.contains(" D "), "{status}");
    s.finish();
}

#[cfg(unix)]
#[test]
fn symlinked_index_and_lock_paths_are_refused() {
    let s = support::sandbox("data::index_publication::symlinked_index_and_lock_paths_are_refused");
    let git = s.work().join("git");
    std::fs::create_dir(&git).unwrap();
    let outside = s.work().join("outside");
    std::fs::write(&outside, "must stay unchanged").unwrap();
    let source = s.work().join("private-index");
    std::fs::write(&source, "replacement").unwrap();

    // Index is a symlink: refused, neither the link nor its target changes.
    std::os::unix::fs::symlink(&outside, git.join("index")).unwrap();
    assert!(GitMetadataCopy::snapshot(&git.join("index")).is_err());
    let error = GitMetadataCopy::publish(&source, &git.join("index"), &MetadataSnapshot::absent())
        .unwrap_err();
    assert!(
        matches!(error, MetadataPublishError::Unsafe { .. }),
        "{error:?}"
    );
    assert!(GitMetadataCopy::copy(&source, &git.join("index")).is_err());
    assert!(std::fs::symlink_metadata(git.join("index"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read(&outside).unwrap(), b"must stay unchanged");
    std::fs::remove_file(git.join("index")).unwrap();

    // Lock is a (dangling or live) symlink: treated as held, never followed
    // or removed.
    std::fs::write(git.join("index"), "live").unwrap();
    let expected = GitMetadataCopy::snapshot(&git.join("index")).unwrap();
    std::os::unix::fs::symlink(&outside, git.join("index.lock")).unwrap();
    let error = GitMetadataCopy::publish(&source, &git.join("index"), &expected).unwrap_err();
    assert!(
        matches!(error, MetadataPublishError::Locked(_)),
        "{error:?}"
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"must stay unchanged");
    assert!(std::fs::symlink_metadata(git.join("index.lock"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"live");

    // A symlinked source is refused too.
    let linked_source = s.work().join("linked-source");
    std::os::unix::fs::symlink(&source, &linked_source).unwrap();
    std::fs::remove_file(git.join("index.lock")).unwrap();
    assert!(GitMetadataCopy::publish(&linked_source, &git.join("index"), &expected).is_err());
    assert_eq!(dir_names(&git), ["index"]);
    s.finish();
}

#[test]
fn tree_copies_skip_foreign_locks_and_mirrors_drop_stale_copies() {
    let s = support::sandbox(
        "data::index_publication::tree_copies_skip_foreign_locks_and_mirrors_drop_stale_copies",
    );
    let source = s.work().join("source");
    std::fs::create_dir_all(source.join("refs/heads")).unwrap();
    std::fs::write(source.join("refs/heads/main"), "sha\n").unwrap();
    std::fs::write(source.join("refs/heads/main.lock"), "in progress\n").unwrap();
    let destination = s.work().join("destination");
    GitMetadataCopy::copy(&source.join("refs"), &destination.join("refs")).unwrap();
    assert_eq!(dir_names(&destination.join("refs/heads")), ["main"]);

    let private = s.work().join("private-index");
    std::fs::write(&private, "stale").unwrap();
    let snapshot = GitMetadataCopy::mirror(&source.join("index"), &private).unwrap();
    assert!(snapshot.is_absent());
    assert!(!private.exists());
    s.finish();
}

/// Git replaces `ORIG_HEAD` and others by a rename while awman holds the lock
/// of the index next to them. Windows refuses that as long as a directory on the
/// way is open without write sharing.
#[test]
fn other_files_can_be_replaced_next_to_a_lock_with_released_directories() {
    let s = support::sandbox(
        "data::index_publication::other_files_can_be_replaced_next_to_a_lock_with_released_directories",
    );
    let git = s.work().join("git");
    let moved = s.work().join("moved");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("index"), "old").unwrap();
    for (commit, expected) in [(false, "old"), (true, "new")] {
        let mut pending =
            GitMetadataCopy::prepare_from(&mut b"new".as_slice(), &git.join("index"), None)
                .unwrap();
        pending.release_directories();
        for content in ["first", "second"] {
            std::fs::write(git.join("ORIG_HEAD.lock"), content).unwrap();
            std::fs::rename(git.join("ORIG_HEAD.lock"), git.join("ORIG_HEAD")).unwrap();
            let replaced = std::fs::read_to_string(git.join("ORIG_HEAD")).unwrap();
            assert_eq!(replaced, content);
        }
        // The lock is still there, and on Windows it keeps the directory.
        assert_eq!(dir_names(&git), ["ORIG_HEAD", "index", "index.lock"]);
        if cfg!(windows) {
            assert!(std::fs::rename(&git, &moved).is_err());
            assert!(std::fs::remove_file(git.join("index.lock")).is_err());
        }
        match commit {
            true => pending.commit().unwrap(),
            false => drop(pending),
        }
        assert_eq!(dir_names(&git), ["ORIG_HEAD", "index"]);
        let index = std::fs::read_to_string(git.join("index")).unwrap();
        assert_eq!(index, expected);
    }
    s.finish();
}

#[cfg(unix)]
#[test]
fn a_replaced_lock_is_never_published_or_removed_as_ours() {
    let s = support::sandbox(
        "data::index_publication::a_replaced_lock_is_never_published_or_removed_as_ours",
    );
    let index = s.work().join("index");
    let lock = s.work().join("index.lock");
    std::fs::write(&index, "previous valid index").unwrap();
    for commit in [false, true] {
        let pending =
            GitMetadataCopy::prepare_from(&mut b"replacement".as_slice(), &index, None).unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::fs::write(&lock, "foreign lock").unwrap();
        if commit {
            let error = pending.commit().unwrap_err();
            assert!(
                matches!(error, MetadataPublishError::Unsafe { .. }),
                "{error}"
            );
        } else {
            drop(pending);
        }
        assert_eq!(std::fs::read(&lock).unwrap(), b"foreign lock");
        assert_eq!(std::fs::read(&index).unwrap(), b"previous valid index");
        std::fs::remove_file(&lock).unwrap();
    }
}

#[test]
fn unwinding_a_prepared_publication_removes_its_lock_and_preserves_the_index() {
    let s = support::sandbox("data::index_publication::unwinding_a_prepared_publication_removes_its_lock_and_preserves_the_index");
    let index = s.work().join("index");
    let lock = s.work().join("index.lock");
    std::fs::write(&index, "previous valid index").unwrap();
    let unwind = std::panic::catch_unwind(|| {
        let _pending =
            GitMetadataCopy::prepare_from(&mut b"replacement".as_slice(), &index, None).unwrap();
        assert_eq!(std::fs::read(&lock).unwrap(), b"replacement");
        panic!("injected cancellation by unwind");
    });
    let panic = unwind.expect_err("injected unwind must occur");
    assert_eq!(
        panic.downcast_ref::<&str>().copied(),
        Some("injected cancellation by unwind")
    );
    assert_eq!(std::fs::read(&index).unwrap(), b"previous valid index");
    assert!(!lock.exists());
}

#[cfg(unix)]
#[test]
fn publication_retains_the_checked_parent_during_a_path_replacement() {
    let s = support::sandbox(
        "data::index_publication::publication_retains_the_checked_parent_during_a_path_replacement",
    );
    let original = s.work().join("metadata");
    let moved = s.work().join("moved-metadata");
    std::fs::create_dir(&original).unwrap();
    std::fs::write(original.join("index"), "old").unwrap();
    struct MoveOnRead<'a> {
        original: &'a Path,
        moved: &'a Path,
        bytes: &'a [u8],
        moved_once: bool,
    }
    impl Read for MoveOnRead<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.moved_once {
                self.moved_once = true;
                std::fs::rename(self.original, self.moved)?;
                std::fs::create_dir(self.original)?;
                std::fs::write(self.original.join("index"), "foreign index")?;
                std::fs::write(self.original.join("index.lock"), "foreign lock")?;
            }
            self.bytes.read(buffer)
        }
    }
    let mut input = MoveOnRead {
        original: &original,
        moved: &moved,
        bytes: b"new",
        moved_once: false,
    };
    let pending = GitMetadataCopy::prepare_from(&mut input, &original.join("index"), None).unwrap();
    assert!(input.moved_once, "path replacement injection must run");
    pending.commit().unwrap();
    assert_eq!(std::fs::read(moved.join("index")).unwrap(), b"new");
    assert!(!moved.join("index.lock").exists());
    assert_eq!(
        std::fs::read(original.join("index")).unwrap(),
        b"foreign index"
    );
    assert_eq!(
        std::fs::read(original.join("index.lock")).unwrap(),
        b"foreign lock"
    );
}
