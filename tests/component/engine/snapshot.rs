//! `engine::snapshot`: taking a workspace snapshot without touching the clone,
//! keeping it under a hidden ref (`git-refs`), putting it back and cleaning up.

use crate::support;
use awman::data::message::RecordingMessageSink;
use awman::data::workspace_snapshot::{SnapshotGap, SnapshotId, SnapshotKey, WorkspaceSnapshot};
use awman::engine::error::EngineError;
use awman::engine::git::remote_push::RemotePushGit;
use awman::engine::git::snapshot::{GitRefs, SnapshotMethod};
use awman::engine::git::transport::{CredentialSource, HostGitTransport, TransportGuard};
use awman::engine::git::GitEngine;
use awman_test_support::capability::{LocalGit, Loopback};
use awman_test_support::fakes::FakeGitHttp;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

fn guard() -> TransportGuard {
    TransportGuard::new(CancellationToken::new())
}

fn key() -> SnapshotKey {
    SnapshotKey::new("thread-42")
}

/// A clone with one pushed commit, and the bare repository it came from.
/// `metadata_dir()` is canonical, so on Windows it carries the verbatim `\\?\`
/// prefix, which Git for Windows does not accept as a `--git-dir`.
fn git_dir(dir: &Path) -> String {
    let text = dir.to_str().unwrap();
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

struct World<'a> {
    sandbox: &'a TestSandbox,
    repo: Repo<'a>,
    bare: PathBuf,
}

impl<'a> World<'a> {
    fn new(sandbox: &'a TestSandbox) -> Self {
        let repo = RepoBuilder::new(sandbox, "repo")
            .file("a.txt", "a")
            .file("b.txt", "b")
            .file(".gitignore", "ignored\n")
            .init();
        let bare = repo.bare_remote("origin");
        Self {
            sandbox,
            repo,
            bare,
        }
    }

    fn url(&self) -> &str {
        self.bare.to_str().unwrap()
    }

    fn transport(&self) -> HostGitTransport {
        HostGitTransport::user(CredentialSource::Ambient).allow_local()
    }

    fn method_at(&self, url: &str) -> GitRefs {
        GitRefs {
            engine: GitEngine::with_env(support::env_snapshot(self.sandbox)),
            url: url.into(),
            transport: self.transport(),
        }
    }

    fn method(&self) -> GitRefs {
        self.method_at(self.url())
    }

    fn private_at(&self, clone: &Path, url: &str) -> RemotePushGit {
        self.method()
            .engine
            .isolate_remote_push_guarded(clone, url, self.transport(), guard())
            .unwrap()
    }

    fn private(&self) -> RemotePushGit {
        self.private_at(self.repo.path(), self.url())
    }

    /// A private directory whose Git is a script: `cases` are the arms of a
    /// `case` over its arguments, and anything else goes to the real Git.
    #[cfg(unix)]
    fn private_with_git(&self, cases: &str) -> RemotePushGit {
        use std::os::unix::fs::PermissionsExt;
        let bin = self.sandbox.root().join("shim");
        std::fs::create_dir_all(&bin).unwrap();
        let mut env = self.sandbox.env().clone();
        let path = env.get_str("PATH").unwrap().to_owned();
        env.prepend_path(&bin);
        let script =
            format!("#!/bin/sh\nPATH='{path}'\ncase \" $* \" in\n{cases}\nesac\nexec git \"$@\"\n");
        std::fs::write(bin.join("git"), script).unwrap();
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join("git"), executable).unwrap();
        let env = env
            .iter()
            .map(|(k, v)| (k.to_str().unwrap().into(), v.to_str().unwrap().into()))
            .collect();
        let env = awman::data::config::env::EnvSnapshot::from_full_env(env)
            .with_invocation(self.sandbox.work(), vec!["awman".into()]);
        GitEngine::with_env(env)
            .isolate_remote_push_guarded(self.repo.path(), self.url(), self.transport(), guard())
            .unwrap()
    }

    fn take(&self, git: &mut RemotePushGit, epoch: u64) -> WorkspaceSnapshot {
        git.take_snapshot(&key(), epoch, 1, None, &[], &guard())
            .unwrap()
            .expect("a first snapshot is always new")
    }

    /// Take a snapshot of the clone as it is and store it.
    fn stored(&self, epoch: u64, previous: Option<&WorkspaceSnapshot>) -> WorkspaceSnapshot {
        let mut git = self.private();
        let taken = git
            .take_snapshot(
                &key(),
                epoch,
                next(epoch, previous),
                previous,
                &[],
                &guard(),
            )
            .unwrap()
            .expect("the workspace changed");
        self.store(&git, &taken.id).unwrap();
        taken
    }

    fn store(&self, git: &RemotePushGit, id: &SnapshotId) -> Result<(), EngineError> {
        self.method()
            .store(git, id, &mut RecordingMessageSink::new(), &guard())
    }

    fn is_stored(&self, id: &SnapshotId) -> bool {
        self.method()
            .is_stored(id, &mut RecordingMessageSink::new(), &guard())
            .unwrap()
    }

    fn remove(
        &self,
        epoch: u64,
        keep: Option<&SnapshotId>,
    ) -> Result<Vec<SnapshotId>, EngineError> {
        let done = self.method().remove_older(
            &key(),
            epoch,
            keep,
            &mut |_| Ok(()),
            &mut RecordingMessageSink::new(),
            &guard(),
        )?;
        assert_eq!(done.failed, []);
        Ok(done.removed)
    }

    /// Another machine: a fresh clone of the remote.
    fn other_machine(&self) -> PathBuf {
        let clone = self.sandbox.work().join("other");
        self.repo
            .git(&["clone", "-q", self.url(), clone.to_str().unwrap()]);
        clone
    }

    fn restore(&self, id: &SnapshotId, clone: &Path) -> Result<WorkspaceSnapshot, EngineError> {
        let mut git = self.private_at(clone, self.url());
        self.method()
            .fetch(id, &git, &mut RecordingMessageSink::new(), &guard())?;
        git.restore_snapshot(id, &guard())
    }

    fn git_at(&self, clone: &Path, args: &[&str]) -> String {
        let clone = clone.to_str().unwrap();
        self.repo.git(&[&["-C", clone], args].concat())
    }

    /// The paths in the tree of a commit that only the private directory has.
    fn files(&self, git: &RemotePushGit, commit: &str) -> Vec<String> {
        let dir = &git_dir(git.metadata_dir());
        self.repo
            .git(&["--git-dir", dir, "ls-tree", "-r", "--name-only", commit])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn remote_refs(&self) -> String {
        self.repo.git(&["ls-remote", self.url()])
    }

    fn remote_has(&self, commit: &str) -> bool {
        self.sandbox
            .command("git")
            .args(["--git-dir", self.url(), "cat-file", "-e", commit])
            .run()
            .exit
            .success()
    }
}

/// The number after `previous`, which starts again with each epoch.
fn next(epoch: u64, previous: Option<&WorkspaceSnapshot>) -> u64 {
    let same = previous.filter(|previous| previous.id.epoch() == epoch);
    same.map_or(1, |previous| previous.id.number() + 1)
}

/// Every file of the clone, `.git` included, with its bytes.
fn everything(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(everything(&path));
        } else {
            let bytes = std::fs::read(&path).unwrap_or_default();
            found.push((path, bytes));
        }
    }
    found.sort();
    found
}

/// Nothing may be taken, for this path and reason, and nothing else is left.
#[track_caller]
fn assert_incomplete(world: &World<'_>, path: &str, reason: SnapshotGap) {
    let mut git = world.private();
    let before = std::fs::read_dir(world.sandbox.work()).unwrap().count();
    match git.take_snapshot(&key(), 1, 1, None, &[], &guard()) {
        Err(EngineError::SnapshotIncomplete {
            path: found,
            reason: why,
        }) => assert_eq!((found.as_str(), why), (path, reason)),
        other => panic!("{other:?}"),
    }
    let after = std::fs::read_dir(world.sandbox.work()).unwrap().count();
    assert_eq!(before, after, "a private directory was left behind");
}

fn assert_not_found<T: std::fmt::Debug>(result: Result<T, EngineError>, expected: &SnapshotId) {
    match result {
        Err(EngineError::SnapshotNotFound { id }) => assert_eq!(id, expected.to_string()),
        other => panic!("expected SnapshotNotFound, got {other:?}"),
    }
}

#[test]
fn taking_a_snapshot_changes_nothing_in_the_clone() {
    let sandbox = sandbox("engine::snapshot::taking_a_snapshot_changes_nothing_in_the_clone");
    let world = World::new(&sandbox);
    let repo = &world.repo;
    repo.write("stashed.txt", "stashed");
    repo.git(&["stash", "push", "-q", "-u"]);
    repo.write("a.txt", "staged");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "newer than staged")
        .write("new/untracked.txt", "new");
    let before = everything(repo.path());

    let mut git = world.private();
    let taken = world.take(&mut git, 1);

    // HEAD, index, refs, stash and work tree: not one byte differs.
    assert!(before == everything(repo.path()));
    assert_eq!(taken.head, repo.head());
    assert!(world
        .files(&git, taken.id.commit())
        .contains(&"new/untracked.txt".to_owned()));
    sandbox.finish();
}

#[test]
fn a_snapshot_holds_tracked_and_untracked_files_but_not_ignored_or_placed_ones() {
    let sandbox = sandbox(
        "engine::snapshot::a_snapshot_holds_tracked_and_untracked_files_but_not_ignored_or_placed_ones",
    );
    let world = World::new(&sandbox);
    let repo = &world.repo;
    std::fs::remove_file(repo.path().join("b.txt")).unwrap();
    repo.write("new.txt", "new")
        .write("ignored", "no")
        .write("private.txt", "no")
        .write("Dockerfile.placed", "awman's")
        .write("forced/ignored", "tracked all the same");
    repo.write(".git/info/exclude", "private.txt\n");
    // The agent staged awman's file, and a file despite the ignore rule.
    repo.git(&["add", "-f", "Dockerfile.placed", "forced/ignored"]);

    let mut git = world.private();
    let placed = ["Dockerfile.placed".to_owned(), "not-there".to_owned()];
    let taken = git
        .take_snapshot(&key(), 1, 1, None, &placed, &guard())
        .unwrap()
        .unwrap();
    assert_eq!(
        world.files(&git, taken.id.commit()),
        [".gitignore", "a.txt", "forced/ignored", "new.txt"]
    );
    sandbox.finish();
}

#[test]
fn index_flags_directory_swaps_and_conflicts_do_not_hide_what_is_on_disk() {
    let sandbox = sandbox(
        "engine::snapshot::index_flags_directory_swaps_and_conflicts_do_not_hide_what_is_on_disk",
    );
    let world = World::new(&sandbox);
    let repo = &world.repo;
    repo.write("dir/x", "x").write("file", "f").commit("more");
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("b.txt", "side").commit("side");
    repo.checkout("main");
    repo.write("b.txt", "main").commit("main");
    world
        .sandbox
        .command("git")
        .args(["merge", "side"])
        .current_dir(repo.path())
        .run();
    assert!(repo.git(&["ls-files", "-u"]).contains("b.txt"));
    repo.git(&["update-index", "--assume-unchanged", "a.txt"]);
    repo.write("a.txt", "hidden change");
    // A directory becomes a file, and a file becomes a directory.
    std::fs::remove_file(repo.path().join("dir/x")).unwrap();
    std::fs::remove_dir(repo.path().join("dir")).unwrap();
    std::fs::remove_file(repo.path().join("file")).unwrap();
    repo.write("dir", "now a file").write("file/x", "x");

    let mut git = world.private();
    let commit = world.take(&mut git, 1).id.commit().to_owned();
    assert_eq!(
        world.files(&git, &commit),
        [".gitignore", "a.txt", "b.txt", "dir", "file/x"]
    );
    let dir = &git_dir(git.metadata_dir());
    let show = |path: &str| repo.git(&["--git-dir", dir, "show", &format!("{commit}:{path}")]);
    assert_eq!(show("a.txt"), "hidden change");
    assert!(show("b.txt").contains("<<<<<<<"));
    sandbox.finish();
}

#[test]
fn an_unchanged_workspace_makes_no_new_snapshot() {
    let sandbox = sandbox("engine::snapshot::an_unchanged_workspace_makes_no_new_snapshot");
    let world = World::new(&sandbox);
    let repo = &world.repo;
    repo.write("new.txt", "new");
    let take = |key: &SnapshotKey, epoch, previous: &WorkspaceSnapshot| {
        world
            .private()
            .take_snapshot(key, epoch, 2, Some(previous), &[], &guard())
            .unwrap()
    };
    let first = world.take(&mut world.private(), 3);
    assert_eq!((first.id.epoch(), first.id.number()), (3, 1));
    assert_eq!(take(&key(), 3, &first), None);
    // Another line of work can't use this one's ID.
    let fork = take(&SnapshotKey::new("fork"), 3, &first).unwrap();
    assert_eq!(fork.tree, first.tree);

    // The same files, but the agent committed them.
    repo.commit("agent");
    let second = take(&key(), 3, &first).unwrap();
    assert_eq!((second.id.number(), &second.tree), (2, &first.tree));
    assert_eq!(second.head, repo.head());

    sandbox.finish();
}

#[test]
fn an_empty_repository_and_a_nested_one_are_typed_errors() {
    let sandbox =
        sandbox("engine::snapshot::an_empty_repository_and_a_nested_one_are_typed_errors");
    let world = World::new(&sandbox);
    let empty = RepoBuilder::new(&sandbox, "empty").init();
    empty.write("a", "a");
    let take = |path: &Path| {
        world
            .private_at(path, world.url())
            .take_snapshot(&key(), 1, 1, None, &[], &guard())
    };
    assert!(matches!(
        take(empty.path()),
        Err(EngineError::SnapshotEmptyRepository)
    ));

    let _nested = RepoBuilder::new(&sandbox, "repo/nested")
        .file("f", "f")
        .init();
    match take(world.repo.path()) {
        Err(EngineError::SnapshotIncomplete { path, reason }) => {
            assert_eq!(
                (path.as_str(), reason),
                ("nested/", SnapshotGap::NestedRepository)
            )
        }
        other => panic!("{other:?}"),
    }
    world.repo.write(".gitignore", "nested\n");
    assert!(take(world.repo.path()).is_ok());
    sandbox.finish();
}

/// Swap a directory for a link to a host directory at the two moments that
/// matter. Git is a script here that swaps right after the paths are listed,
/// so before awman reads them, or right after awman has handed over all bytes,
/// so before Git does anything with them.
#[cfg(unix)]
#[test]
fn a_directory_swapped_for_a_link_never_brings_in_a_host_file() {
    let sandbox =
        sandbox("engine::snapshot::a_directory_swapped_for_a_link_never_brings_in_a_host_file");
    let world = World::new(&sandbox);
    let host = sandbox.root().join("host");
    std::fs::create_dir(&host).unwrap();
    let (clone, saved) = (world.repo.path(), sandbox.root().join("saved"));
    for name in ["tracked", "untracked"] {
        std::fs::write(host.join(name), "host secret").unwrap();
    }
    world.repo.write("d/tracked", "agent").commit("d");
    world.repo.write("d/untracked", "agent");

    let swap = format!(
        "mv '{0}/d' '{1}'; ln -s '{2}' '{0}/d'",
        clone.display(),
        saved.display(),
        host.display()
    );
    let input = sandbox.root().join("input");
    let input = input.display();
    for (action, expected) in [
        (
            format!("*' --others '*) git \"$@\"; code=$?; {swap}; exit $code;;"),
            vec![".gitignore", "a.txt", "b.txt"],
        ),
        (
            format!("*' fast-import '*) cat > '{input}'; {swap}; exec git \"$@\" < '{input}';;"),
            vec![".gitignore", "a.txt", "b.txt", "d/tracked", "d/untracked"],
        ),
    ] {
        let mut git = world.private_with_git(&action);
        let taken = world.take(&mut git, 1);
        assert!(clone.join("d").is_symlink(), "the swap happened");
        assert_eq!(world.files(&git, taken.id.commit()), expected);
        let dir = &git_dir(git.metadata_dir());
        let objects = ["cat-file", "--batch-all-objects", "--batch"];
        let objects = world
            .repo
            .git(&[&["--git-dir", dir], &objects[..]].concat());
        assert!(!objects.contains("host secret"));
        std::fs::remove_file(clone.join("d")).unwrap();
        std::fs::rename(&saved, clone.join("d")).unwrap();
    }
    sandbox.finish();
}

/// Git walks the work tree by path. Here the directory is one of the host while
/// Git lists it, and a link to that one before and after: what Git says is the
/// same as when it follows a link that an agent puts there at that moment.
#[cfg(unix)]
#[test]
fn a_directory_swapped_while_it_is_listed_names_nothing_of_the_host() {
    let sandbox = sandbox(
        "engine::snapshot::a_directory_swapped_while_it_is_listed_names_nothing_of_the_host",
    );
    let world = World::new(&sandbox);
    RepoBuilder::new(&sandbox, "../host/secret-project")
        .file("f", "f")
        .init();
    let host = sandbox.root().join("host").display().to_string();
    let d = world.repo.path().join("d").display().to_string();
    world.repo.write("d/x", "agent");
    let listed = sandbox.root().join("listed").display().to_string();
    let swapped = format!(
        "*' --others '*) rm '{d}' 2>&- || mv '{d}' '{d}.saved'; mv '{host}' '{d}'; \
         git \"$@\" | tee '{listed}'; mv '{d}' '{host}'; ln -s '{host}' '{d}'; exit 0;;"
    );
    // Or Git gives up, and says where.
    let refused = format!(
        "*' --others '*) echo \"fatal: Invalid path '{host}/secret-project'\" >&2; exit 128;;"
    );
    for (script, changed) in [(swapped, true), (refused, false)] {
        let error = world
            .private_with_git(&script)
            .take_snapshot(&key(), 1, 1, None, &[], &guard())
            .unwrap_err();
        match &error {
            EngineError::SnapshotWorkspaceChanged { .. } if changed => {}
            EngineError::Git(_) if !changed => {}
            other => panic!("{other:?}"),
        }
        assert!(!format!("{error} {error:?}").contains("secret"), "{error}");
    }
    let listed = std::fs::read_to_string(listed).unwrap();
    assert!(listed.contains("d/secret-project/\0"), "nothing to hide");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_fifo_counts_as_deleted_and_a_split_index_is_read() {
    let sandbox = sandbox("engine::snapshot::a_fifo_counts_as_deleted_and_a_split_index_is_read");
    let world = World::new(&sandbox);
    world.repo.write("ignored", "forced");
    world.repo.git(&["add", "-f", "ignored"]);
    world.repo.git(&["update-index", "--split-index"]);
    std::fs::remove_file(world.repo.path().join("a.txt")).unwrap();
    sandbox
        .command("mkfifo")
        .args(["a.txt"])
        .current_dir(world.repo.path())
        .run()
        .assert_success();
    let mut git = world.private();
    let taken = world.take(&mut git, 1);
    assert_eq!(
        world.files(&git, taken.id.commit()),
        [".gitignore", "b.txt", "ignored"]
    );
    sandbox.finish();
}

/// The script holds up awman by not reading: a file larger than the pipe is
/// then half read, and changes at exactly that point.
#[cfg(unix)]
#[test]
fn a_workspace_that_changes_while_it_is_read_is_read_once_more() {
    let sandbox =
        sandbox("engine::snapshot::a_workspace_that_changes_while_it_is_read_is_read_once_more");
    let world = World::new(&sandbox);
    let content = "x".repeat(1 << 20);
    world.repo.write("d", &content).commit("large");
    let d = world.repo.path().join("d").display().to_string();
    let t = sandbox.root().join("state").display().to_string();
    let start = format!("dd bs=1000 count=1 of='{t}.head' 2>&-");

    // The file gets shorter, once.
    let once = format!(
        "*' fast-import '*) if mkdir '{t}.once' 2>&-; then {start}; : > '{d}'; cat > '{t}.rest'; exit 1; fi;;"
    );
    let mut git = world.private_with_git(&once);
    let taken = world.take(&mut git, 1);
    assert!(Path::new(&format!("{t}.once")).exists());
    assert!(world
        .files(&git, taken.id.commit())
        .contains(&"d".to_owned()));

    // It gets shorter every time.
    world.repo.write("d", &content);
    let always = format!(
        "*' fast-import '*) {start}; cp '{d}' '{t}.d'; : > '{d}'; cat > '{t}.rest'; cp '{t}.d' '{d}'; exit 1;;"
    );
    let changed = |cases: &str| {
        let result = world
            .private_with_git(cases)
            .take_snapshot(&key(), 1, 1, None, &[], &guard());
        match result {
            Err(EngineError::SnapshotWorkspaceChanged { path }) => path,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(changed(&always), "d");

    // A directory when listed, then a file, and then a directory again.
    std::fs::rename(&d, format!("{t}.file")).unwrap();
    world.repo.write("d/x", "x");
    let to_file = format!("mv '{d}' '{t}.dir'; mv '{t}.file' '{d}'");
    let to_dir = format!("mv '{d}' '{t}.file'; mv '{t}.dir' '{d}'");
    let swap = format!(
        "*' --others '*) git \"$@\"; {to_file}; exit 0;;\n\
         *' fast-import '*) {start}; {to_dir}; cat '{t}.head' - | git \"$@\"; exit;;"
    );
    assert_eq!(changed(&swap), "d/x");
    sandbox.finish();
}

#[test]
fn the_host_users_own_ignore_rules_do_not_apply() {
    let sandbox = sandbox("engine::snapshot::the_host_users_own_ignore_rules_do_not_apply");
    let world = World::new(&sandbox);
    let home = PathBuf::from(sandbox.env().get("HOME").unwrap());
    let config = sandbox
        .env()
        .get("XDG_CONFIG_HOME")
        .map_or_else(|| home.join(".config"), PathBuf::from);
    assert!(config.starts_with(sandbox.root()));
    std::fs::create_dir_all(config.join("git")).unwrap();
    std::fs::write(config.join("git/ignore"), "*.log\n").unwrap();
    world.repo.write("x.log", "the agent's");
    assert!(
        !world.repo.git(&["status", "--porcelain"]).contains("x.log"),
        "the rule is in force for Git itself"
    );
    let mut git = world.private();
    let taken = world.take(&mut git, 1);
    assert!(world
        .files(&git, taken.id.commit())
        .contains(&"x.log".to_owned()));
    sandbox.finish();
}

#[test]
fn only_the_index_files_in_use_are_copied_and_their_size_is_bounded() {
    let sandbox = sandbox(
        "engine::snapshot::only_the_index_files_in_use_are_copied_and_their_size_is_bounded",
    );
    let world = World::new(&sandbox);
    let sparse = |name: &str| {
        let file = std::fs::File::create(world.repo.path().join(".git").join(name)).unwrap();
        file.set_len(300 << 20).unwrap();
    };
    let unused = format!("sharedindex.{}", "0".repeat(40));
    sparse(&unused);
    let mut git = world.private();
    world.take(&mut git, 1);
    assert!(!git.metadata_dir().join(&unused).exists());

    let mut git = world.private();
    sparse("index");
    let error = git
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
        .unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
    sandbox.finish();
}

#[test]
fn files_under_a_submodule_entry_without_a_submodule_are_not_lost_silently() {
    let sandbox = sandbox(
        "engine::snapshot::files_under_a_submodule_entry_without_a_submodule_are_not_lost_silently",
    );
    let world = World::new(&sandbox);
    let entry = format!("160000,{},sub", world.repo.head());
    world
        .repo
        .git(&["update-index", "--add", "--cacheinfo", &entry]);
    let sub = world.repo.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let mut git = world.private();
    let taken = world.take(&mut git, 1);
    assert!(world
        .files(&git, taken.id.commit())
        .contains(&"sub".to_owned()));
    std::fs::write(sub.join("work"), "the agent's").unwrap();
    assert_incomplete(&world, "sub", SnapshotGap::NestedRepository);
    sandbox.finish();
}

#[test]
fn a_path_that_git_refuses_fails_the_snapshot() {
    let sandbox = sandbox("engine::snapshot::a_path_that_git_refuses_fails_the_snapshot");
    let world = World::new(&sandbox);
    world.repo.write("git~1", "x");
    let error = world
        .private()
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
        .unwrap_err();
    assert!(error.to_string().contains("git~1"), "{error}");
    sandbox.finish();
}

#[test]
fn a_sha256_repository_works_from_taking_to_removing() {
    let sandbox = sandbox("engine::snapshot::a_sha256_repository_works_from_taking_to_removing");
    // Git keeps the kind of hash when the fixture initializes these again.
    for (dir, bare) in [("work/repo", false), ("remotes/origin.git", true)] {
        let mut init = vec!["init", "-q", "--object-format=sha256"];
        init.extend(bare.then_some("--bare"));
        sandbox
            .command("git")
            .args(init)
            .arg(sandbox.root().join(dir))
            .run()
            .assert_success();
    }
    let world = World::new(&sandbox);
    world.repo.write("new.txt", "new");
    let taken = world.stored(1, None);
    assert_eq!(taken.id.commit().len(), 64);
    let clone = world.other_machine();
    assert_eq!(world.restore(&taken.id, &clone).unwrap(), taken);
    assert_eq!(
        std::fs::read_to_string(clone.join("new.txt")).unwrap(),
        "new"
    );
    let removed = world.remove(1, None).unwrap();
    assert_eq!(removed, std::slice::from_ref(&taken.id));
    assert!(!world.is_stored(&taken.id));
    sandbox.finish();
}

/// The parent is `HEAD`, so an older snapshot is not reachable from a newer.
#[test]
fn removed_snapshots_are_collected_and_the_kept_one_stays() {
    let sandbox =
        sandbox("engine::snapshot::removed_snapshots_are_collected_and_the_kept_one_stays");
    let world = World::new(&sandbox);
    let mut taken: Vec<WorkspaceSnapshot> = Vec::new();
    for n in 0..4 {
        world.repo.write("new.txt", format!("version {n}"));
        taken.push(world.stored(1, taken.last()));
    }
    let keep = &taken[3].id;
    let parents = world.repo.git(&[
        "--git-dir",
        world.url(),
        "log",
        "-1",
        "--format=%P",
        keep.commit(),
    ]);
    assert_eq!(parents, world.repo.head());

    let removed = world.remove(1, Some(keep)).unwrap();
    assert_eq!(removed.len(), 3);
    world
        .repo
        .git(&["--git-dir", world.url(), "gc", "-q", "--prune=now"]);
    for old in &taken[..3] {
        assert!(!world.is_stored(&old.id));
        assert!(!world.remote_has(old.id.commit()));
    }
    assert!(world.is_stored(keep) && world.remote_has(keep.commit()));
    sandbox.finish();
}

#[test]
fn a_ref_is_created_once_and_never_moved() {
    let sandbox = sandbox("engine::snapshot::a_ref_is_created_once_and_never_moved");
    let world = World::new(&sandbox);
    world.repo.write("new.txt", "new");
    let mut git = world.private();
    let taken = world.take(&mut git, 1);
    assert!(!world.is_stored(&taken.id));
    world.store(&git, &taken.id).unwrap();
    world.store(&git, &taken.id).unwrap();
    assert!(world.is_stored(&taken.id));
    let refs = world.remote_refs();
    assert!(refs.contains(&taken.id.ref_name()) && !refs.contains("thread-42"));

    // The same name at the snapshot's own parent: a plain push would
    // fast-forward it.
    let head = world.repo.head();
    world.repo.git(&[
        "--git-dir",
        world.url(),
        "update-ref",
        &taken.id.ref_name(),
        &head,
    ]);
    let before = world.remote_refs();
    assert!(!world.is_stored(&taken.id));
    let refused = world.store(&git, &taken.id);
    assert!(
        matches!(refused, Err(EngineError::GitRejected { .. })),
        "{refused:?}"
    );
    assert_eq!(world.remote_refs(), before);
    sandbox.finish();
}

#[test]
fn a_missing_or_mismatching_ref_is_not_found_and_changes_nothing() {
    let sandbox =
        sandbox("engine::snapshot::a_missing_or_mismatching_ref_is_not_found_and_changes_nothing");
    let world = World::new(&sandbox);
    world.repo.write("new.txt", "new");
    let taken = world.take(&mut world.private(), 1);
    let clone = world.other_machine();
    let before = everything(&clone);
    assert_not_found(world.restore(&taken.id, &clone), &taken.id);

    world.repo.git(&[
        "--git-dir",
        world.url(),
        "update-ref",
        &taken.id.ref_name(),
        &world.repo.head(),
    ]);
    assert_not_found(world.restore(&taken.id, &clone), &taken.id);
    // Also where the commit itself is at hand: the ref has to be right.
    let mut git = world.private();
    world.take(&mut git, 1);
    let (sink, guard) = (&mut RecordingMessageSink::new(), &guard());
    let fetched = world.method().fetch(&taken.id, &git, sink, guard);
    assert_not_found(fetched, &taken.id);
    assert!(before == everything(&clone));
    sandbox.finish();
}

#[test]
fn restoring_gives_the_files_the_agents_commit_and_unstaged_changes() {
    let sandbox = sandbox(
        "engine::snapshot::restoring_gives_the_files_the_agents_commit_and_unstaged_changes",
    );
    let world = World::new(&sandbox);
    let repo = &world.repo;
    // This commit exists only on the first machine.
    let agent = repo.write("committed.txt", "agent").commit("agent");
    repo.write("a.txt", "staged")
        .write("forced/ignored", "forced");
    repo.git(&["add", "-f", "a.txt", "forced/ignored"]);
    repo.write("committed.txt", "changed")
        .write("new.txt", "new");
    std::fs::remove_file(repo.path().join("b.txt")).unwrap();
    let taken = world.stored(1, None);

    let clone = world.other_machine();
    // A branch that Git has packed has no file of its own to copy back.
    world.git_at(&clone, &["pack-refs", "--all"]);
    let restored = world.restore(&taken.id, &clone).unwrap();
    assert_eq!(restored, taken);
    assert_eq!(world.git_at(&clone, &["rev-parse", "HEAD"]), agent);
    assert_eq!(world.git_at(&clone, &["branch", "--show-current"]), "main");
    assert_eq!(
        world.git_at(&clone, &["diff", "--cached", "--name-only"]),
        ""
    );
    let status = world.git_at(&clone, &["status", "--porcelain", "-uall"]);
    let mut status: Vec<_> = status.lines().map(str::trim).collect();
    status.sort_unstable();
    assert_eq!(
        status,
        [
            "?? new.txt",
            "A forced/ignored",
            "D b.txt",
            "M a.txt",
            "M committed.txt"
        ]
    );
    for (path, content) in [
        ("a.txt", "staged"),
        ("committed.txt", "changed"),
        ("new.txt", "new"),
        ("forced/ignored", "forced"),
    ] {
        assert_eq!(
            std::fs::read_to_string(clone.join(path)).unwrap(),
            content,
            "{path}"
        );
    }
    // No snapshot commit or ref got into the clone's own history.
    assert!(!world
        .git_at(&clone, &["rev-list", "--all", "HEAD"])
        .contains(taken.id.commit()));
    // And the second machine sees nothing new to save.
    let again = world
        .private_at(&clone, world.url())
        .take_snapshot(&key(), 2, 1, Some(&restored), &[], &guard())
        .unwrap();
    assert_eq!(again, None);

    // The branch at its present commit, still packed, also works.
    world.git_at(&clone, &["pack-refs", "--all"]);
    assert_eq!(world.restore(&taken.id, &clone).unwrap(), taken);
    sandbox.finish();
}

#[test]
fn removal_respects_epoch_and_keep() {
    let sandbox = sandbox("engine::snapshot::removal_respects_epoch_and_keep");
    let world = World::new(&sandbox);
    let mut taken: Vec<WorkspaceSnapshot> = Vec::new();
    for (n, epoch) in [1, 2, 2, 2, 3].into_iter().enumerate() {
        world.repo.write("new.txt", format!("version {n}"));
        taken.push(world.stored(epoch, taken.last()));
    }
    let stored = || -> Vec<bool> { taken.iter().map(|t| world.is_stored(&t.id)).collect() };
    // Another key, and a ref that awman didn't name, are never touched.
    let mut git = world.private();
    let other = git
        .take_snapshot(&SnapshotKey::new("other"), 1, 1, None, &[], &guard())
        .unwrap()
        .unwrap();
    world.store(&git, &other.id).unwrap();
    let name = taken[0].id.ref_name();
    let foreign = format!("{}/foreign", name.rsplit_once('/').unwrap().0);
    let head = world.repo.head();
    world
        .repo
        .git(&["--git-dir", world.url(), "update-ref", &foreign, &head]);

    // The length of a name says nothing of the repository's kind of hash.
    let long = SnapshotId::new(key(), 1, 9, &"b".repeat(64)).unwrap();
    world.repo.git(&[
        "--git-dir",
        world.url(),
        "update-ref",
        &long.ref_name(),
        &head,
    ]);

    // `keep` isn't on the remote: nothing goes.
    world.repo.write("new.txt", "never stored");
    let absent = world.take(&mut world.private(), 3).id;
    assert_not_found(world.remove(3, Some(&absent)), &absent);
    // Nor for another key's snapshot, though that one is stored.
    assert_not_found(world.remove(3, Some(&other.id)), &other.id);
    assert_eq!(stored(), [true; 5]);

    // A late owner of epoch 1 can only remove what epoch 1 made.
    assert_eq!(
        world.remove(1, Some(&taken[2].id)).unwrap(),
        [taken[0].id.clone(), long]
    );
    assert_eq!(world.remove(1, None).unwrap(), []);
    assert_eq!(
        world.remove(3, Some(&taken[2].id)).unwrap(),
        [taken[1].id.clone()]
    );
    assert_eq!(stored(), [false, false, true, true, true]);
    assert_eq!(world.remove(2, None).unwrap().len(), 2);
    assert_eq!(stored(), [false, false, false, false, true]);
    assert_eq!(world.remove(3, None).unwrap(), [taken[4].id.clone()]);
    assert!(world.is_stored(&other.id));
    assert!(world.remote_refs().contains(&foreign));
    sandbox.finish();
}

#[test]
fn transport_and_credential_failures_keep_their_types() {
    let sandbox = sandbox("engine::snapshot::transport_and_credential_failures_keep_their_types");
    sandbox.require::<Loopback>();
    let world = World::new(&sandbox);
    world.repo.write("new.txt", "new");
    let root = world.bare.parent().unwrap();
    let down = FakeGitHttp::builder(&sandbox, root)
        .fail_before_response(usize::MAX)
        .start();
    let locked = FakeGitHttp::builder(&sandbox, root)
        .basic_auth("runner", "test-secret-snapshot-password")
        .start();
    for (server, auth) in [(&down, false), (&locked, true)] {
        let url = server.url("origin.git");
        let method = world.method_at(&url);
        let mut git = world.private_at(world.repo.path(), &url);
        let id = world.take(&mut git, 1).id;
        let (sink, guard) = (&mut RecordingMessageSink::new(), &guard());
        for error in [
            method.store(&git, &id, sink, guard).unwrap_err(),
            method.is_stored(&id, sink, guard).unwrap_err(),
            method.fetch(&id, &git, sink, guard).unwrap_err(),
            method
                .remove_older(&key(), 1, None, &mut |_| Ok(()), sink, guard)
                .unwrap_err(),
        ] {
            let typed = match error {
                EngineError::GitAuth { .. } => auth,
                EngineError::GitTransport { .. } => !auth,
                _ => false,
            };
            assert!(typed, "auth {auth}: {error:?}");
        }
    }
    drop((down, locked));
    sandbox.finish();
}

#[test]
fn storing_fetching_and_removing_work_over_http() {
    let sandbox = sandbox("engine::snapshot::storing_fetching_and_removing_work_over_http");
    sandbox.require::<Loopback>();
    let world = World::new(&sandbox);
    world.repo.git(&[
        "--git-dir",
        world.url(),
        "config",
        "http.receivepack",
        "true",
    ]);
    world.repo.write("new.txt", "new");
    let server = FakeGitHttp::start(&sandbox, world.bare.parent().unwrap());
    let url = server.url("origin.git");
    let method = world.method_at(&url);
    let mut git = world.private_at(world.repo.path(), &url);
    let id = world.take(&mut git, 1).id;
    let (sink, guard) = (&mut RecordingMessageSink::new(), &guard());
    method.store(&git, &id, sink, guard).unwrap();
    assert!(method.is_stored(&id, sink, guard).unwrap());
    let clone = world.other_machine();
    let mut target = world.private_at(&clone, &url);
    method.fetch(&id, &target, sink, guard).unwrap();
    target.restore_snapshot(&id, guard).unwrap();
    assert_eq!(
        std::fs::read_to_string(clone.join("new.txt")).unwrap(),
        "new"
    );
    let done = method
        .remove_older(&key(), 1, None, &mut |_| Ok(()), sink, guard)
        .unwrap();
    assert_eq!(done.removed, std::slice::from_ref(&id));
    assert!(!method.is_stored(&id, sink, guard).unwrap());
    drop(server);
    sandbox.finish();
}

#[test]
fn a_removal_spares_every_ref_with_a_similar_name() {
    let sandbox = sandbox("engine::snapshot::a_removal_spares_every_ref_with_a_similar_name");
    let world = World::new(&sandbox);
    let ids = [1, 2, 3, 4].map(|n| {
        world.repo.write("new.txt", format!("version {n}"));
        world.stored(n, None).id
    });
    let lookalikes = [
        format!("refs/heads/{}", ids[0].ref_name()),
        format!("refs/tags/{}", ids[3].ref_name()),
        ids[1].ref_name() + "x",
    ];
    for name in &lookalikes {
        let head = world.repo.head();
        world
            .repo
            .git(&["--git-dir", world.url(), "update-ref", name, &head]);
    }
    let sink = &mut RecordingMessageSink::new();
    let done = world
        .method()
        .remove_older(&key(), 4, None, &mut |_| Ok(()), sink, &guard())
        .unwrap();
    assert_eq!(done.removed, [ids[2].clone()]);
    // Git would refuse the push over HTTP, or the pattern of the second one
    // would match the longer name too.
    let failed = [&ids[0], &ids[1], &ids[3]].map(Clone::clone);
    assert_eq!(done.failed, failed);
    for id in &failed {
        assert!(world.is_stored(id));
    }
    for name in &lookalikes {
        assert!(world.remote_refs().contains(name), "{name}");
    }
    sandbox.finish();
}

#[test]
fn file_bytes_survive_the_repositorys_own_attributes() {
    let sandbox = sandbox("engine::snapshot::file_bytes_survive_the_repositorys_own_attributes");
    let world = World::new(&sandbox);
    let text = "one\r\n$Id: x$\r\n";
    world
        .repo
        .write(
            ".gitattributes",
            "* text=auto ident filter=lfs working-tree-encoding=UTF-16\n",
        )
        .write("crlf.txt", text);
    let taken = world.stored(1, None);
    let clone = world.other_machine();
    world.restore(&taken.id, &clone).unwrap();
    assert_eq!(
        std::fs::read_to_string(clone.join("crlf.txt")).unwrap(),
        text
    );
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn links_and_submodule_entries_round_trip_without_running_agent_programs() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let sandbox = sandbox(
        "engine::snapshot::links_and_submodule_entries_round_trip_without_running_agent_programs",
    );
    let world = World::new(&sandbox);
    let repo = &world.repo;
    let submodule = RepoBuilder::new(&sandbox, "repo/sub")
        .file("f", "f")
        .file(".gitattributes", "* filter=agent\n")
        .init();
    let entry = format!("160000,{},sub", submodule.head());
    repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
    repo.write("dir/x", "x");
    repo.git(&["add", "dir"]);
    repo.git(&["commit", "-q", "-m", "submodule and directory"]);
    // The submodule is the agent's too, and so is its configuration.
    let canary = sandbox.root().join("canary");
    let program = sandbox.root().join("filter");
    std::fs::write(
        &program,
        format!("#!/bin/sh\n: > '{}'\ncat\n", canary.display()),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    for name in ["filter.agent.clean", "core.fsmonitor"] {
        submodule.git(&["config", name, program.to_str().unwrap()]);
    }
    submodule.write("f", "changed in the submodule");
    assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    assert!(!canary.exists(), "a program of the submodule ran");
    submodule.write("f", "f");
    // Links to a file, to nothing, outside the clone, and in a directory's place.
    std::fs::remove_file(repo.path().join("dir/x")).unwrap();
    std::fs::remove_dir(repo.path().join("dir")).unwrap();
    let outside = sandbox.root().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("x"), "not the agent's").unwrap();
    let links = [
        ("link", Path::new("a.txt")),
        ("dangling", Path::new("nowhere")),
        ("dir", outside.as_path()),
    ];
    for (name, target) in links {
        symlink(target, repo.path().join(name)).unwrap();
    }
    std::fs::set_permissions(
        repo.path().join("a.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let taken = world.stored(1, None);
    let clone = world.other_machine();
    world.restore(&taken.id, &clone).unwrap();
    assert!(!canary.exists(), "a program of the agent ran on the host");
    for (name, target) in links {
        assert_eq!(std::fs::read_link(clone.join(name)).unwrap(), target);
    }
    let mode = std::fs::metadata(clone.join("a.txt"))
        .unwrap()
        .permissions();
    assert_ne!(mode.mode() & 0o111, 0);
    // The commit of the submodule is kept; its own files are not.
    assert_eq!(
        world.git_at(&clone, &["ls-files", "--stage", "sub"]),
        format!("160000 {} 0\tsub", submodule.head())
    );
    assert_eq!(std::fs::read_dir(clone.join("sub")).unwrap().count(), 0);
    sandbox.finish();
}

/// Also not while its files are listed, and not when a snapshot is put into a
/// clone that already has the submodule, at another commit and with changes.
#[cfg(unix)]
#[test]
fn a_submodules_configuration_starts_nothing_in_a_clone_that_has_it() {
    let sandbox = sandbox(
        "engine::snapshot::a_submodules_configuration_starts_nothing_in_a_clone_that_has_it",
    );
    let world = World::new(&sandbox);
    let repo = &world.repo;
    let marker = super::leftovers::Marker::new(&sandbox);
    let sub = marker.nested(&sandbox, "repo/sub");
    marker.record(repo, "sub", &sub);
    let old = sub.head();
    // A new commit, the unfiltered content, and a file that is only known
    // despite an ignore rule: a restore handles each in its own way.
    sub.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
    let new = sub.head();
    let entry = format!("160000,{new},sub");
    repo.git(&["update-index", "--cacheinfo", &entry]);
    sub.write("work.txt", "old");
    repo.write("ignored", "known").write("new.txt", "new");
    repo.git(&["add", "-f", "ignored"]);
    let _ = std::fs::remove_file(&marker.file);

    let mut git = world.private();
    let taken = world.take(&mut git, 1);
    marker.assert_not_run();
    sub.write("work.txt", "new");
    repo.write("a.txt", "later").write("later.txt", "later");
    assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    marker.assert_not_run();

    let mut listed = world
        .method()
        .engine
        .untracked_files(repo.path())
        .expect("the files of the clone");
    listed.sort();
    assert_eq!(listed, ["later.txt", "new.txt"]);
    marker.assert_not_run();

    git.restore_snapshot(&taken.id, &guard()).unwrap();
    marker.assert_not_run();
    let read = |path: &str| std::fs::read_to_string(repo.path().join(path)).unwrap();
    assert_eq!(
        (read("a.txt"), read("sub/work.txt")),
        ("a".into(), "new".into())
    );
    let staged = repo.git(&["ls-files", "--stage", "sub"]);
    assert_eq!(staged, format!("160000 {new} 0\tsub"));
    assert_ne!(old, new);

    // The settings do name a program that would run.
    sub.git(&["status", "--porcelain"]);
    marker.assert_ran_and_reset();
    sandbox.finish();
}

/// A clone with a submodule `sub` made by Git, which has one of its own.
fn with_submodule(world: &World<'_>) -> PathBuf {
    let inner = RepoBuilder::new(world.sandbox, "inner")
        .file("deep", "deep")
        .init();
    let inner = inner.bare_remote("inner");
    let library = RepoBuilder::new(world.sandbox, "library")
        .file("f", "f")
        .file(".gitignore", "ignored\n")
        .init();
    let add = |repo: &Repo<'_>, url: &Path, name: &str| {
        let allow = "protocol.file.allow=always";
        let url = url.to_str().unwrap();
        repo.git(&["-c", allow, "submodule", "add", "-q", url, name]);
        repo.git(&["commit", "-q", "-m", "submodule"]);
    };
    add(&library, &inner, "inner");
    let library = library.bare_remote("library");
    add(&world.repo, &library, "sub");
    let allow = "protocol.file.allow=always";
    world.repo.git(&[
        "-c",
        allow,
        "submodule",
        "update",
        "-q",
        "--init",
        "--recursive",
    ]);
    let sub = world.repo.path().join("sub");
    assert!(sub.join(".git").is_file() && sub.join("inner/deep").is_file());
    sub
}

#[test]
fn a_clean_submodule_is_accepted_and_any_change_in_it_is_refused() {
    let sandbox =
        sandbox("engine::snapshot::a_clean_submodule_is_accepted_and_any_change_in_it_is_refused");
    let world = World::new(&sandbox);
    let sub = with_submodule(&world);
    // What Git ignores is no change, also if only the submodule ignores it.
    std::fs::write(sub.join("ignored"), "x").unwrap();
    let before = everything(world.repo.path());
    let taken = world.stored(1, None);
    assert_eq!(everything(world.repo.path()), before);
    let clone = world.other_machine();
    world.restore(&taken.id, &clone).unwrap();
    let entry = world.repo.git(&["ls-files", "--stage", "sub"]);
    assert_eq!(world.git_at(&clone, &["ls-files", "--stage", "sub"]), entry);

    let git = |args: &[&str]| world.git_at(&sub, args);
    let refused = |path: &str| assert_incomplete(&world, path, SnapshotGap::SubmoduleChanges);
    let accepted = || drop(world.take(&mut world.private(), 1));
    // Changed, also when an index flag or a staged copy hides it.
    std::fs::write(sub.join("f"), "changed").unwrap();
    refused("sub");
    git(&["update-index", "--assume-unchanged", "f"]);
    refused("sub");
    git(&["update-index", "--no-assume-unchanged", "f"]);
    git(&["add", "f"]);
    refused("sub");
    git(&["reset", "-q", "--hard"]);
    accepted();
    std::fs::write(sub.join("untracked"), "x").unwrap();
    refused("sub");
    std::fs::remove_file(sub.join("untracked")).unwrap();
    std::fs::remove_file(sub.join("f")).unwrap();
    refused("sub");
    git(&["reset", "-q", "--hard"]);
    std::fs::write(sub.join("inner/deep"), "changed").unwrap();
    refused("sub/inner");
    std::fs::write(sub.join("inner/deep"), "deep").unwrap();
    accepted();
    // The same files, but another commit than the index records.
    let id = ["-c", "user.name=t", "-c", "user.email=t@awman.invalid"];
    git(&[&id[..], &["commit", "-q", "--allow-empty", "-m", "next"]].concat());
    refused("sub");
    // awman does not ask whether another machine could get that commit.
    world.repo.git(&["add", "sub"]);
    accepted();
    sandbox.finish();
}

#[test]
fn a_moved_or_new_submodule_is_there_after_a_restore() {
    let sandbox = sandbox("engine::snapshot::a_moved_or_new_submodule_is_there_after_a_restore");
    let world = World::new(&sandbox);
    let old = world.repo.head();
    let set = |path: &str, commit: &str| {
        let entry = format!("160000,{commit},{path}");
        let git = &world.repo;
        git.git(&["update-index", "--add", "--cacheinfo", &entry]);
    };
    for path in ["same", "moved", "gone"] {
        set(path, &old);
        std::fs::create_dir(world.repo.path().join(path)).unwrap();
    }
    world.repo.git(&["commit", "-q", "-m", "submodules"]);
    let new = world.repo.head();
    set("moved", &new);
    set("new", &new);
    std::fs::create_dir(world.repo.path().join("new")).unwrap();
    std::fs::remove_dir(world.repo.path().join("gone")).unwrap();
    let taken = world.stored(1, None);
    let clone = world.other_machine();
    world.restore(&taken.id, &clone).unwrap();
    assert_eq!(
        world.git_at(&clone, &["status", "--porcelain", "--no-renames"]),
        "D gone\nM  moved\nA  new"
    );
    let next = world
        .private_at(&clone, world.url())
        .take_snapshot(&key(), 2, 1, None, &[], &guard())
        .unwrap()
        .unwrap();
    assert_eq!(next.tree, taken.tree);
    sandbox.finish();
}

#[test]
fn only_what_a_submodule_ignores_itself_is_no_change_in_it() {
    let sandbox =
        sandbox("engine::snapshot::only_what_a_submodule_ignores_itself_is_no_change_in_it");
    let world = World::new(&sandbox);
    let library = RepoBuilder::new(&sandbox, "repo/sub")
        .file(".gitignore", "*.o\n!keep.o\nbuild/\n:odd\n")
        .file("src/.gitignore", "/local\n")
        .file("src/deep/f", "f")
        .init();
    let entry = format!("160000,{},sub", library.head());
    world
        .repo
        .git(&["update-index", "--add", "--cacheinfo", &entry]);
    library.write(".git/info/exclude", "private\n");
    for ignored in [
        "x.o",
        "src/deep/x.o",
        "build/any/file",
        "src/build/f",
        ":odd",
        "src/local",
        "src/deep/private",
    ] {
        // Not all of these are names that Windows allows.
        if cfg!(unix) || !ignored.starts_with(':') {
            library.write(ignored, "x");
        }
    }
    std::fs::create_dir_all(library.path().join("empty/dir")).unwrap();
    world.take(&mut world.private(), 1);
    for change in ["keep.o", "src/deep/build", "local", "src/deep/local", "a/b"] {
        library.write(change, "x");
        assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
        std::fs::remove_file(library.path().join(change)).unwrap();
    }
    // A repository in it, without any other file.
    library.write("nested/.git", "gitdir: elsewhere");
    assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_directory_swapped_for_a_link_shows_nothing_of_the_host() {
    let sandbox =
        sandbox("engine::snapshot::a_directory_swapped_for_a_link_shows_nothing_of_the_host");
    let world = World::new(&sandbox);
    let sub = with_submodule(&world);
    let host = sandbox.root().join("host");
    RepoBuilder::new(&sandbox, "../host/secret-project")
        .file("f", "f")
        .init();
    std::fs::copy(sub.join("f"), host.join("f")).unwrap();
    std::fs::copy(sub.join(".git"), host.join(".git")).unwrap();
    let away = sandbox.root().join("away");
    // Swapped once Git stored the submodule's files, before the rest is listed.
    let swap = format!(
        "*' --git-dir='*' fast-import '*) git \"$@\"; code=$?; mv '{0}' '{1}'; ln -s '{2}' '{0}'; exit $code;;",
        sub.display(),
        away.display(),
        host.display()
    );
    let mut git = world.private_with_git(&swap);
    let error = git
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
        .unwrap_err();
    assert!(away.is_dir(), "nothing was swapped");
    let gap = SnapshotGap::SubmoduleChanges;
    assert!(
        matches!(&error, EngineError::SnapshotIncomplete { path, reason } if path == "sub" && *reason == gap),
        "{error:?}"
    );
    for (path, bytes) in everything(git.metadata_dir()) {
        let found = [path.to_string_lossy().as_bytes(), &bytes].concat();
        assert!(!found.windows(6).any(|part| part == b"secret"), "{path:?}");
    }
    sandbox.finish();
}

#[test]
fn a_submodule_that_costs_too_much_is_refused() {
    let sandbox = sandbox("engine::snapshot::a_submodule_that_costs_too_much_is_refused");
    let world = World::new(&sandbox);
    let sub = with_submodule(&world);
    let modules = world.repo.path().join(".git/modules/sub");
    let big = modules.join("objects/pack/pack-big.pack");
    std::fs::create_dir_all(big.parent().unwrap()).unwrap();
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(2 << 30).unwrap();
    assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    std::fs::remove_file(&big).unwrap();
    world.take(&mut world.private(), 1);
    // The metadata of another one would have to be copied again for each.
    let second = world.repo.path().join("second");
    std::fs::create_dir(&second).unwrap();
    for name in [".git", "f", ".gitignore", ".gitmodules"] {
        std::fs::copy(sub.join(name), second.join(name)).unwrap();
    }
    std::fs::create_dir(second.join("inner")).unwrap();
    let commit = world.git_at(&sub, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{commit},second");
    world
        .repo
        .git(&["update-index", "--add", "--cacheinfo", &entry]);
    let gap = SnapshotGap::SubmoduleChanges;
    match world
        .private()
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
    {
        Err(EngineError::SnapshotIncomplete { reason, .. }) => assert_eq!(reason, gap),
        other => panic!("{other:?}"),
    }
    sandbox.finish();
}

/// The files that it tracks count as well, and before they are read.
#[cfg(unix)]
#[test]
fn a_large_file_in_a_submodule_is_not_read() {
    let sandbox = sandbox("engine::snapshot::a_large_file_in_a_submodule_is_not_read");
    let world = World::new(&sandbox);
    let sub = with_submodule(&world);
    let file = std::fs::OpenOptions::new().write(true).open(sub.join("f"));
    file.unwrap().set_len(2 << 30).unwrap();
    let count = sandbox.root().join("count");
    let script = format!(
        "*' --git-dir='*' fast-import '*) wc -c > '{}'; exit 1;;",
        count.display()
    );
    let error = world
        .private_with_git(&script)
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
        .unwrap_err();
    let gap = SnapshotGap::SubmoduleChanges;
    assert!(
        matches!(&error, EngineError::SnapshotIncomplete { path, reason } if path == "sub" && *reason == gap),
        "{error:?}"
    );
    let count = std::fs::read_to_string(count).unwrap();
    assert!(count.trim().parse::<u64>().unwrap() < 1 << 20, "{count}");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_fault_of_this_machine_is_no_change_in_a_submodule() {
    let sandbox = sandbox("engine::snapshot::a_fault_of_this_machine_is_no_change_in_a_submodule");
    let world = World::new(&sandbox);
    with_submodule(&world);
    let full = "*' --git-dir='*' fast-import '*) echo 'No space left on device' >&2; exit 128;;";
    let error = world
        .private_with_git(full)
        .take_snapshot(&key(), 1, 1, None, &[], &guard())
        .unwrap_err();
    assert!(matches!(&error, EngineError::Git(_)), "{error:?}");
    sandbox.finish();
}

#[test]
fn a_submodule_whose_git_directory_is_elsewhere_is_refused() {
    let sandbox =
        sandbox("engine::snapshot::a_submodule_whose_git_directory_is_elsewhere_is_refused");
    let world = World::new(&sandbox);
    let sub = with_submodule(&world);
    // The same metadata, but outside the clone: an agent could name any path.
    let modules = world.repo.path().join(".git/modules/sub");
    let outside = sandbox.work().join("outside");
    std::fs::rename(&modules, &outside).unwrap();
    for pointer in [
        "gitdir: ../../outside".to_owned(),
        format!("gitdir: {}", outside.display()),
    ] {
        std::fs::write(sub.join(".git"), pointer).unwrap();
        assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    }
    #[cfg(unix)]
    {
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub").unwrap();
        std::os::unix::fs::symlink(&outside, &modules).unwrap();
        assert_incomplete(&world, "sub", SnapshotGap::SubmoduleChanges);
    }
    sandbox.finish();
}

#[test]
fn a_sparse_checkout_is_refused_only_when_it_leaves_files_out() {
    let sandbox =
        sandbox("engine::snapshot::a_sparse_checkout_is_refused_only_when_it_leaves_files_out");
    let world = World::new(&sandbox);
    let repo = &world.repo;
    repo.write("in/f", "in").write("out/deep/f", "out");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "directories"]);
    let sparse = |args: &[&str]| repo.git(&[&["sparse-checkout"], args].concat());

    sparse(&["set", "--cone", "in"]);
    assert_incomplete(&world, "out/deep/f", SnapshotGap::SparseCheckout);
    // Here the index has only the directory.
    sparse(&["set", "--cone", "--sparse-index", "in"]);
    assert_incomplete(&world, "out/deep/f", SnapshotGap::SparseCheckout);
    sparse(&["set", "--no-cone", "--no-sparse-index", "/*", "!/a.txt"]);
    assert_incomplete(&world, "a.txt", SnapshotGap::SparseCheckout);

    sparse(&["set", "--cone", "in", "out"]);
    repo.write("in/f", "changed");
    let taken = world.stored(1, None);
    let clone = world.other_machine();
    world.restore(&taken.id, &clone).unwrap();
    for (path, content) in [("in/f", "changed"), ("out/deep/f", "out"), ("a.txt", "a")] {
        assert_eq!(std::fs::read_to_string(clone.join(path)).unwrap(), content);
    }
    sandbox.finish();
}

#[test]
#[cfg(unix)] // It removes an object, which is read-only.
fn a_kept_directory_gives_the_objects_that_were_copied_before() {
    let sandbox =
        sandbox("engine::snapshot::a_kept_directory_gives_the_objects_that_were_copied_before");
    let world = World::new(&sandbox);
    let isolate = |kept: Option<&RemotePushGit>| {
        let (url, transport) = (world.url(), world.transport());
        let engine = world.method().engine;
        let git = engine.isolate_snapshot(world.repo.path(), url, transport, guard(), kept);
        git.unwrap()
    };
    let mut git = isolate(None);
    let first = world.take(&mut git, 1);
    // The agent breaks an object that awman has already.
    let object = world.repo.git(&["rev-parse", "HEAD:a.txt"]);
    let (directory, name) = object.trim().split_at(2);
    let objects = world.repo.path().join(".git/objects");
    let loose = objects.join(directory).join(name);
    std::fs::remove_file(&loose).unwrap();
    std::fs::write(&loose, "broken").unwrap();
    // And names a directory outside the clone.
    let alternates = sandbox.root().join("elsewhere");
    let alternates = format!("{}\n", alternates.display());
    std::fs::write(objects.join("info/alternates"), alternates).unwrap();
    // A half-written pack is nobody's object yet.
    std::fs::create_dir_all(objects.join("pack")).unwrap();
    std::fs::write(objects.join("pack/tmp_pack_x"), "half").unwrap();
    world.repo.write("b.txt", "newer");
    let mut next = isolate(Some(&git));
    // What it needs doesn't go with the directory that it came from.
    drop(git);
    let private = next.metadata_dir().join("objects");
    assert!(!private.join("info/alternates").exists());
    assert!(!private.join("pack/tmp_pack_x").exists());
    let second = next
        .take_snapshot(&key(), 1, 2, Some(&first), &[], &guard())
        .unwrap()
        .unwrap();
    world.store(&next, &second.id).unwrap();
    assert!(world.is_stored(&second.id));
    drop(next);
    sandbox.finish();
}

/// Sparse files, so that they take no space here. A copy would.
#[test]
#[cfg(unix)]
fn copying_objects_is_bounded_and_can_be_cancelled() {
    let sandbox = sandbox("engine::snapshot::copying_objects_is_bounded_and_can_be_cancelled");
    let world = World::new(&sandbox);
    let pack = world.repo.path().join(".git/objects/pack");
    std::fs::create_dir_all(&pack).unwrap();
    let file = std::fs::File::create(pack.join("pack-x.pack")).unwrap();
    let (clone, url) = (world.repo.path().to_path_buf(), world.url().to_owned());
    let (engine, transport) = (world.method().engine, world.transport());
    let isolate = |guard: &TransportGuard| {
        let transport = transport.clone();
        let git = engine.isolate_snapshot(&clone, &url, transport, guard.clone(), None);
        git.map(drop)
    };
    let copies = || {
        let entries = std::fs::read_dir(sandbox.work()).unwrap();
        let entries = entries.map(|entry| entry.unwrap().path());
        entries
            .filter(|path| path.to_string_lossy().contains("awman-push-"))
            .collect::<Vec<_>>()
    };

    file.set_len(11 << 30).unwrap();
    let error = isolate(&guard()).unwrap_err().to_string();
    assert!(error.contains("10 GiB"), "{error}");

    file.set_len(8 << 30).unwrap();
    let guard = guard();
    std::thread::scope(|scope| {
        let copying = scope.spawn(|| isolate(&guard));
        let limit = std::time::Duration::from_secs(5);
        awman_test_support::wait_for("the copy begins", limit, || {
            let copy = copies().pop()?.join("objects/pack/pack-x.pack");
            (std::fs::metadata(copy).ok()?.len() > 0).then_some(())
        });
        guard.cancel.cancel();
        awman_test_support::wait_for("the copy ends", limit, || {
            copying.is_finished().then_some(())
        });
        assert!(copying.join().unwrap().is_err());
    });
    assert_eq!(
        copies(),
        [""; 0].map(PathBuf::from),
        "a copy was left behind"
    );
    sandbox.finish();
}

/// Or the directory could grow by the limit with each snapshot. Sparse files,
/// which are linked.
#[test]
#[cfg(unix)]
fn linked_objects_count_as_much_as_copied_ones() {
    let sandbox = sandbox("engine::snapshot::linked_objects_count_as_much_as_copied_ones");
    let world = World::new(&sandbox);
    let isolate = |kept: Option<&RemotePushGit>| {
        let (url, transport) = (world.url(), world.transport());
        let engine = world.method().engine;
        engine.isolate_snapshot(world.repo.path(), url, transport, guard(), kept)
    };
    let kept = isolate(None).unwrap();
    let packs = kept.metadata_dir().join("objects/pack");
    std::fs::create_dir_all(&packs).unwrap();
    let pack = |name: &str| {
        let file = std::fs::File::create(packs.join(name)).unwrap();
        file.set_len(6 << 30).unwrap();
        let clone = format!(".git/objects/pack/{name}");
        world.repo.write(&clone, "the kept one is used");
    };
    pack("pack-1.pack");
    drop(isolate(Some(&kept)).unwrap());
    pack("pack-2.pack");
    let error = isolate(Some(&kept)).map(drop).unwrap_err().to_string();
    assert!(error.contains("10 GiB"), "{error}");
    drop(kept);
    sandbox.finish();
}

/// Files, because the tests may run as root, which can delete any directory.
#[test]
fn what_cannot_be_deleted_does_not_keep_the_other_private_directories() {
    let sandbox = sandbox(
        "engine::snapshot::what_cannot_be_deleted_does_not_keep_the_other_private_directories",
    );
    let world = World::new(&sandbox);
    let parent = sandbox.root().join("left");
    let at = |name: &str| parent.join(format!("awman-push-{name}"));
    // Around them, in whatever order they are listed.
    std::fs::create_dir_all(at("first")).unwrap();
    for number in 0..20 {
        std::fs::write(at(&number.to_string()), "").unwrap();
    }
    std::fs::create_dir_all(at("last/objects")).unwrap();
    let engine = world.method().engine;
    engine
        .delete_private_directories(&parent.join("clone"))
        .unwrap();
    assert!(!at("first").exists() && !at("last").exists());
    sandbox.finish();
}

/// Git finds everything without it, and it can name packs that are gone.
#[test]
fn an_index_over_several_packs_is_left_out() {
    let sandbox = sandbox("engine::snapshot::an_index_over_several_packs_is_left_out");
    let world = World::new(&sandbox);
    world.repo.git(&["repack", "-q", "-a", "-d"]);
    world.repo.git(&["multi-pack-index", "write"]);
    world
        .repo
        .write(".git/objects/pack/multi-pack-index.d/chain", "x");
    let (url, transport) = (world.url(), world.transport());
    let engine = world.method().engine;
    let mut git = engine
        .isolate_snapshot(world.repo.path(), url, transport, guard(), None)
        .unwrap();
    let packs = std::fs::read_dir(git.metadata_dir().join("objects/pack")).unwrap();
    for pack in packs {
        let name = pack.unwrap().file_name();
        assert!(name.to_string_lossy().starts_with("pack-"), "{name:?}");
    }
    world.repo.write("new.txt", "new");
    let taken = world.take(&mut git, 1);
    world.store(&git, &taken.id).unwrap();
    assert!(world.is_stored(&taken.id));
    drop(git);
    sandbox.finish();
}

/// A sparse file costs an agent nothing, and its copy costs the host all of it.
#[cfg(unix)]
#[test]
fn a_ref_that_is_too_large_is_not_copied() {
    let s = sandbox("engine::snapshot::a_ref_that_is_too_large_is_not_copied");
    let world = World::new(&s);
    let refs = world.repo.path().join(".git/refs/heads");
    std::fs::create_dir_all(refs.join("deep/er")).unwrap();
    std::fs::write(refs.join("deep/er/one"), world.repo.head()).unwrap();
    let isolate = || {
        let engine = world.method().engine;
        engine.isolate_snapshot(
            world.repo.path(),
            world.url(),
            world.transport(),
            guard(),
            None,
        )
    };
    let git = isolate().unwrap();
    assert!(git.metadata_dir().join("refs/heads/deep/er/one").is_file());
    let large = std::fs::File::create(refs.join("large")).unwrap();
    large.set_len(200 << 20).unwrap();
    let error = isolate().err().expect("copied").to_string();
    assert!(error.contains("ref is too large"), "{error}");
    drop((git, world));
    s.finish();
}
