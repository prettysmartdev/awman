//! Read-only Git observation must not refresh and replace a checkout's index.

use crate::support;
use awman::engine::git::{GitEngine, GitFileChangeType};
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

fn engine(sandbox: &TestSandbox) -> GitEngine {
    GitEngine::with_env(support::env_snapshot(sandbox))
}

fn repo(sandbox: &TestSandbox) -> Repo<'_> {
    RepoBuilder::new(sandbox, "observation")
        .file("tracked.txt", "original\n")
        .file("staged.txt", "base\n")
        .branch("main")
        .init()
}

fn git_output(sandbox: &TestSandbox, cwd: &Path, args: &[&str]) -> String {
    let output = sandbox.command("git").args(args).current_dir(cwd).run();
    output.assert_success();
    output.stdout_text().trim().to_string()
}

fn index_path(sandbox: &TestSandbox, working_tree: &Path) -> PathBuf {
    PathBuf::from(git_output(
        sandbox,
        working_tree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct IndexSnapshot {
    bytes: Vec<u8>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

fn snapshot_index(path: &Path) -> IndexSnapshot {
    let metadata = std::fs::metadata(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        IndexSnapshot {
            bytes: std::fs::read(path).unwrap(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        IndexSnapshot {
            bytes: std::fs::read(path).unwrap(),
        }
    }
}

fn touch_without_changing_bytes(path: &Path) {
    let before = std::fs::read(path).unwrap();
    // Windows needs write-attribute access to set times; nothing is written.
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let future = SystemTime::now() + Duration::from_secs(10);
    file.set_times(std::fs::FileTimes::new().set_modified(future))
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn diff_summary_does_not_refresh_index_after_stat_only_change() {
    let sandbox = sandbox(
        "engine::git_observation::diff_summary_does_not_refresh_index_after_stat_only_change",
    );
    let repo = repo(&sandbox);
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&repo.path().join("tracked.txt"));

    let summary = engine(&sandbox).diff_summary(repo.path()).unwrap();

    assert!(
        summary.files.is_empty(),
        "a stat-only change is still clean"
    );
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

#[test]
fn uncommitted_files_and_is_clean_do_not_refresh_index_after_stat_only_change() {
    let sandbox = sandbox(
        "engine::git_observation::uncommitted_files_and_is_clean_do_not_refresh_index_after_stat_only_change",
    );
    let repo = repo(&sandbox);
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&repo.path().join("tracked.txt"));
    let git = engine(&sandbox);

    assert!(git.uncommitted_files(repo.path()).unwrap().is_empty());
    assert!(git.is_clean(repo.path()).unwrap());
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

#[test]
fn observation_reports_content_changes_without_changing_staged_state_or_index() {
    let sandbox = sandbox(
        "engine::git_observation::observation_reports_content_changes_without_changing_staged_state_or_index",
    );
    let repo = repo(&sandbox);
    repo.write("staged.txt", "staged change\n");
    repo.git(&["add", "staged.txt"]);
    repo.write("tracked.txt", "changed content\n");
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    let git = engine(&sandbox);

    let files = git.uncommitted_files(repo.path()).unwrap();
    assert!(files.iter().any(|line| line.ends_with("tracked.txt")));
    assert!(files.iter().any(|line| line.ends_with("staged.txt")));
    let summary = git.diff_summary(repo.path()).unwrap();
    assert!(summary
        .files
        .iter()
        .any(|file| { file.path == "tracked.txt" && file.change == GitFileChangeType::Modified }));
    assert!(summary.files.iter().any(|file| file.path == "staged.txt"));
    assert_eq!(
        git_output(&sandbox, repo.path(), &["diff", "--cached", "--name-only"]),
        "staged.txt"
    );
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

#[test]
fn linked_worktree_observation_does_not_refresh_its_private_index() {
    let sandbox = sandbox(
        "engine::git_observation::linked_worktree_observation_does_not_refresh_its_private_index",
    );
    let repo = repo(&sandbox);
    let worktree = repo.worktree("linked", "linked-observation");
    let path = index_path(&sandbox, &worktree);
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&worktree.join("tracked.txt"));

    let summary = engine(&sandbox).diff_summary(&worktree).unwrap();

    assert!(summary.files.is_empty());
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

/// A same-size change with the time of the original is only visible because
/// the index is not newer than the file. The private copy must not hide it.
#[test]
fn a_change_made_in_the_same_clock_tick_as_the_index_is_reported() {
    let sandbox = sandbox(
        "engine::git_observation::a_change_made_in_the_same_clock_tick_as_the_index_is_reported",
    );
    let repo = repo(&sandbox);
    // A change time cannot be set, so Git must not compare it here.
    repo.git(&["config", "core.trustctime", "false"]);
    let tracked = repo.path().join("tracked.txt");
    let index = index_path(&sandbox, repo.path());
    let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let set_time = |path: &Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(tick)
            .unwrap();
    };
    set_time(&tracked);
    repo.git(&["update-index", "--refresh"]);
    set_time(&index);
    std::fs::write(&tracked, "modified\n").unwrap();
    set_time(&tracked);

    let summary = engine(&sandbox).diff_summary(repo.path()).unwrap();

    assert_eq!((summary.added, summary.removed), (1, 1));
    sandbox.finish();
}

/// Porcelain Git without the protection really does replace the index after
/// the same stat-only change, so the assertions above are not vacuous on the
/// Git version under test.
#[test]
fn unprotected_porcelain_diff_replaces_the_index_after_stat_only_change() {
    let sandbox = sandbox(
        "engine::git_observation::unprotected_porcelain_diff_replaces_the_index_after_stat_only_change",
    );
    let repo = repo(&sandbox);
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&repo.path().join("tracked.txt"));

    let output = sandbox
        .command("git")
        .args(["diff", "--numstat", "HEAD"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(repo.path())
        .run();
    output.assert_success();

    assert_ne!(
        snapshot_index(&path),
        expected,
        "control: porcelain diff refreshes the index despite GIT_OPTIONAL_LOCKS=0"
    );
    sandbox.finish();
}

#[test]
fn command_result_does_not_refresh_index_and_reports_only_real_changes() {
    let sandbox = sandbox(
        "engine::git_observation::command_result_does_not_refresh_index_and_reports_only_real_changes",
    );
    let repo = repo(&sandbox);
    let base = repo.head();
    repo.write("staged.txt", "staged change\n");
    repo.git(&["add", "staged.txt"]);
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&repo.path().join("tracked.txt"));
    let git = engine(&sandbox);

    let result = git
        .command_result(repo.path(), Some(&base))
        .unwrap()
        .expect("a Git checkout has a result");

    let paths: Vec<&str> = result
        .changed_files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(paths, ["staged.txt"], "a stat-only change is not reported");
    assert!(result.dirty);
    assert_eq!(snapshot_index(&path), expected);
    assert_eq!(
        git_output(&sandbox, repo.path(), &["diff", "--cached", "--name-only"]),
        "staged.txt",
        "staged state survives the observation"
    );
    sandbox.finish();
}

#[test]
fn logged_observers_do_not_refresh_index_after_stat_only_change() {
    let sandbox = sandbox(
        "engine::git_observation::logged_observers_do_not_refresh_index_after_stat_only_change",
    );
    let repo = repo(&sandbox);
    repo.write("staged.txt", "staged change\n");
    repo.git(&["add", "staged.txt"]);
    let path = index_path(&sandbox, repo.path());
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&repo.path().join("tracked.txt"));
    let git = engine(&sandbox);
    let mut sink = awman::data::message::RecordingMessageSink::new();

    let files = git
        .uncommitted_files_logged(repo.path(), &mut sink)
        .unwrap();
    assert_eq!(
        files.len(),
        1,
        "only the staged file is uncommitted: {files:?}"
    );
    assert!(git
        .has_staged_changes_logged(repo.path(), &mut sink)
        .unwrap());
    assert_eq!(
        git.staged_paths_logged(repo.path(), &mut sink).unwrap(),
        ["staged.txt"]
    );
    assert!(git
        .unmerged_paths_logged(repo.path(), &mut sink)
        .unwrap()
        .is_empty());
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

#[test]
fn unused_worktree_inspection_does_not_refresh_its_index() {
    let sandbox =
        sandbox("engine::git_observation::unused_worktree_inspection_does_not_refresh_its_index");
    let repo = repo(&sandbox);
    let worktree = repo.worktree("unused", "unused-observation");
    let created_at = git_output(&sandbox, &worktree, &["rev-parse", "HEAD"]);
    let path = index_path(&sandbox, &worktree);
    let expected = snapshot_index(&path);
    touch_without_changing_bytes(&worktree.join("tracked.txt"));

    let changes = engine(&sandbox)
        .inspect_unused_worktree(&worktree, "unused-observation", Some(&created_at))
        .unwrap();

    assert!(!changes.dirty && !changes.head_moved);
    assert_eq!(snapshot_index(&path), expected);
    sandbox.finish();
}

/// Reading a FIFO would wait for ever for its other end.
#[cfg(unix)]
#[test]
fn an_index_that_is_no_file_is_an_error_and_never_waited_for() {
    let sandbox = sandbox(
        "engine::git_observation::an_index_that_is_no_file_is_an_error_and_never_waited_for",
    );
    let repo = repo(&sandbox);
    let index = index_path(&sandbox, repo.path());
    std::fs::remove_file(&index).unwrap();
    sandbox.command("mkfifo").arg(&index).run().assert_success();
    let (send, results) = std::sync::mpsc::channel();
    let (git, root) = (engine(&sandbox), repo.path().to_path_buf());
    std::thread::spawn(move || {
        let mut sink = awman::data::message::RecordingMessageSink::new();
        let results = [
            git.uncommitted_files(&root).err(),
            git.uncommitted_files_logged(&root, &mut sink).err(),
            git.uncommitted_paths(&root, &["a".into()]).err(),
            git.diff_summary(&root).err(),
            git.command_result(&root, None).err(),
            git.unpublished_work(&root).err(),
            git.commit_all_logged(&root, "work", &mut sink).err(),
        ];
        let _ = send.send(results.map(|error| error.map(|error| error.to_string())));
    });
    let errors = results.recv_timeout(Duration::from_secs(30));
    for (number, error) in errors.expect("it waits").into_iter().enumerate() {
        let error = error.unwrap_or_else(|| panic!("{number} succeeded"));
        assert!(error.contains("not a"), "{number}: {error}");
    }
    sandbox.finish();
}
