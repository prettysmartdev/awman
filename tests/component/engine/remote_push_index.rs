//! `engine::remote_push_index` — index and HEAD copy-back from awman's
//! private push-back metadata into a real repository: isolated workflow setup
//! publication and API/worker leftover commits publish through Git's lock and
//! a rename, refuse to overwrite staging done since the private snapshot, and
//! fail cleanly on a held `index.lock`.

use crate::support;
use awman::data::message::RecordingMessageSink;
use awman::engine::git::GitEngine;
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};

fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

fn engine(sandbox: &TestSandbox) -> GitEngine {
    GitEngine::with_env(support::env_snapshot(sandbox))
}

fn bare_remote(sandbox: &TestSandbox) -> String {
    let remote = sandbox.work().join("remote.git");
    sandbox
        .command("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .label("git init --bare")
        .run()
        .assert_success();
    remote.to_string_lossy().into_owned()
}

/// `metadata_dir()` is canonical, so on Windows it carries the verbatim `\\?\`
/// prefix that Git for Windows cannot open as `GIT_DIR`.
fn git_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(plain) if cfg!(windows) => PathBuf::from(plain),
        _ => path.to_path_buf(),
    }
}

/// Stage `file` into the private metadata as an isolated setup step would.
fn stage_privately(sandbox: &TestSandbox, metadata: &Path, repo: &Repo<'_>, file: &str) {
    repo.write(file, "from setup");
    sandbox
        .command("git")
        .args(["add", file])
        .current_dir(repo.path())
        .env("GIT_DIR", git_path(metadata))
        .env("GIT_WORK_TREE", repo.path())
        .label("git add (isolated setup)")
        .run()
        .assert_success();
}

fn status(repo: &Repo<'_>) -> String {
    repo.git(&["status", "--porcelain"])
}

#[test]
fn workflow_setup_staging_is_published_atomically_when_the_live_index_is_unchanged() {
    let sandbox = sandbox(
        "engine::remote_push_index::workflow_setup_staging_is_published_atomically_when_the_live_index_is_unchanged",
    );
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(repo.path()).unwrap();
    let isolated = g
        .isolate_workflow_transport(&source, &bare_remote(&sandbox))
        .unwrap();
    isolated.refresh_workflow_metadata().unwrap();
    stage_privately(&sandbox, isolated.metadata_dir(), &repo, "setup.txt");
    isolated.sync_workflow_metadata().unwrap();
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        std::fs::read(isolated.metadata_dir().join("index")).unwrap()
    );
    assert!(!repo.path().join(".git/index.lock").exists());
    assert!(!repo.path().join(".git/HEAD.lock").exists());
    let status = status(&repo);
    assert!(status.contains("A  setup.txt"), "{status}");
    assert!(!status.contains(" D "), "{status}");
    sandbox.finish();
}

#[test]
fn workflow_setup_publication_refuses_to_overwrite_staging_done_meanwhile() {
    let sandbox = sandbox(
        "engine::remote_push_index::workflow_setup_publication_refuses_to_overwrite_staging_done_meanwhile",
    );
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(repo.path()).unwrap();
    let isolated = g
        .isolate_workflow_transport(&source, &bare_remote(&sandbox))
        .unwrap();
    isolated.refresh_workflow_metadata().unwrap();
    stage_privately(&sandbox, isolated.metadata_dir(), &repo, "setup.txt");
    // The user stages on the host while the setup step runs.
    repo.write("host.txt", "host");
    repo.git(&["add", "host.txt"]);
    let staged = std::fs::read(repo.path().join(".git/index")).unwrap();

    let error = isolated.sync_workflow_metadata().unwrap_err().to_string();
    assert!(error.contains("changed since"), "{error}");
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        staged
    );
    assert!(!repo.path().join(".git/index.lock").exists());
    let status = status(&repo);
    assert!(status.contains("A  host.txt"), "{status}");
    sandbox.finish();
}

#[test]
fn an_unchanged_setup_index_never_replaces_newer_live_staging() {
    let sandbox = sandbox(
        "engine::remote_push_index::an_unchanged_setup_index_never_replaces_newer_live_staging",
    );
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(repo.path()).unwrap();
    let isolated = g
        .isolate_workflow_transport(&source, &bare_remote(&sandbox))
        .unwrap();
    isolated.refresh_workflow_metadata().unwrap();
    repo.write("host.txt", "host");
    repo.git(&["add", "host.txt"]);
    let staged = std::fs::read(repo.path().join(".git/index")).unwrap();
    // The setup step did not touch the index: nothing to publish.
    isolated.sync_workflow_metadata().unwrap();
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        staged
    );
    sandbox.finish();
}

#[test]
fn workflow_setup_publication_fails_cleanly_on_a_held_index_lock() {
    let sandbox = sandbox(
        "engine::remote_push_index::workflow_setup_publication_fails_cleanly_on_a_held_index_lock",
    );
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(repo.path()).unwrap();
    let isolated = g
        .isolate_workflow_transport(&source, &bare_remote(&sandbox))
        .unwrap();
    isolated.refresh_workflow_metadata().unwrap();
    stage_privately(&sandbox, isolated.metadata_dir(), &repo, "setup.txt");
    let live = std::fs::read(repo.path().join(".git/index")).unwrap();
    std::fs::write(repo.path().join(".git/index.lock"), "held").unwrap();

    let error = isolated.sync_workflow_metadata().unwrap_err().to_string();
    assert!(error.contains("index.lock"), "{error}");
    assert_eq!(std::fs::read(repo.path().join(".git/index")).unwrap(), live);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index.lock")).unwrap(),
        b"held"
    );
    sandbox.finish();
}

#[test]
fn leftover_copy_back_refuses_newer_staging_and_a_held_lock_then_publishes() {
    let sandbox = sandbox(
        "engine::remote_push_index::leftover_copy_back_refuses_newer_staging_and_a_held_lock_then_publishes",
    );
    let repo = RepoBuilder::new(&sandbox, "clone")
        .file("a.txt", "a")
        .init();
    let g = engine(&sandbox);
    let url = bare_remote(&sandbox);
    let head = repo.head();
    let mut sink = RecordingMessageSink::new();

    // Staging after the private snapshot is preserved; HEAD does not move.
    let push = g.isolate_remote_push(repo.path(), &url).unwrap();
    repo.write("leftover.txt", "agent work");
    repo.write("host.txt", "host");
    repo.git(&["add", "host.txt"]);
    let staged = std::fs::read(repo.path().join(".git/index")).unwrap();
    let error = push
        .commit_leftovers("lease work", &mut sink)
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed since"), "{error}");
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        staged
    );
    assert_eq!(repo.head(), head);
    assert!(!repo.path().join(".git/index.lock").exists());
    repo.git(&["reset", "-q"]);

    // A held index lock is reported and left alone; nothing moves.
    let push = g.isolate_remote_push(repo.path(), &url).unwrap();
    std::fs::write(repo.path().join(".git/index.lock"), "held").unwrap();
    let error = push
        .commit_leftovers("lease work", &mut sink)
        .unwrap_err()
        .to_string();
    assert!(error.contains("index.lock"), "{error}");
    assert_eq!(
        std::fs::read(repo.path().join(".git/index.lock")).unwrap(),
        b"held"
    );
    assert_eq!(repo.head(), head);
    std::fs::remove_file(repo.path().join(".git/index.lock")).unwrap();

    // Unchanged since the snapshot: the commit and its index are published.
    let push = g.isolate_remote_push(repo.path(), &url).unwrap();
    push.commit_leftovers("lease work", &mut sink).unwrap();
    let committed = push.head(&mut sink).unwrap();
    assert_ne!(committed, head);
    assert_eq!(repo.head(), committed);
    assert!(status(&repo).is_empty(), "{}", status(&repo));
    assert!(!repo.path().join(".git/index.lock").exists());
    sandbox.finish();
}

#[test]
fn setup_index_conflict_does_not_publish_its_commit_ref() {
    let sandbox =
        sandbox("engine::remote_push_index::setup_index_conflict_does_not_publish_its_commit_ref");
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(repo.path()).unwrap();
    let isolated = g
        .isolate_workflow_transport(&source, &bare_remote(&sandbox))
        .unwrap();
    let head = repo.head();
    stage_privately(&sandbox, isolated.metadata_dir(), &repo, "setup.txt");
    sandbox
        .command("git")
        .args(["commit", "-m", "setup"])
        .current_dir(repo.path())
        .env("GIT_DIR", git_path(isolated.metadata_dir()))
        .env("GIT_WORK_TREE", repo.path())
        .label("git commit (isolated setup)")
        .run()
        .assert_success();
    repo.write("host.txt", "host staging");
    repo.git(&["add", "host.txt"]);
    let index = std::fs::read(repo.path().join(".git/index")).unwrap();
    let error = isolated.sync_workflow_metadata().unwrap_err().to_string();
    assert!(error.contains("changed since"), "{error}");
    assert_eq!(
        repo.head(),
        head,
        "a refused index must not advance its branch"
    );
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
}

#[test]
fn leftover_publication_honors_symbolic_head_lock_and_head_snapshot() {
    let sandbox = sandbox("engine::remote_push_index::leftover_publication_honors_symbolic_head_lock_and_head_snapshot");
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let g = engine(&sandbox);
    let url = bare_remote(&sandbox);
    let mut sink = RecordingMessageSink::new();
    let head = repo.head();
    let index = std::fs::read(repo.path().join(".git/index")).unwrap();
    let isolated = g.isolate_remote_push(repo.path(), &url).unwrap();
    repo.write("new.txt", "leftovers");
    std::fs::write(repo.path().join(".git/HEAD.lock"), "foreign lock").unwrap();
    let error = isolated
        .commit_leftovers("leftovers", &mut sink)
        .unwrap_err()
        .to_string();
    assert!(error.contains("HEAD.lock"), "{error}");
    assert_eq!(repo.head(), head);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
    assert_eq!(
        std::fs::read(repo.path().join(".git/HEAD.lock")).unwrap(),
        b"foreign lock"
    );
    std::fs::remove_file(repo.path().join(".git/HEAD.lock")).unwrap();

    let isolated = g.isolate_remote_push(repo.path(), &url).unwrap();
    repo.git(&["branch", "other"]);
    // Switching to an identical-tree branch need not change the index bytes.
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/other"]);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
    let error = isolated
        .commit_leftovers("leftovers", &mut sink)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("HEAD") && error.contains("changed since"),
        "{error}"
    );
    assert_eq!(repo.git(&["rev-parse", "refs/heads/main"]).trim(), head);
    assert_eq!(repo.head(), head);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
}

#[test]
fn repeated_leftover_publication_uses_the_last_published_index_as_baseline() {
    let sandbox = sandbox("engine::remote_push_index::repeated_leftover_publication_uses_the_last_published_index_as_baseline");
    let repo = RepoBuilder::new(&sandbox, "repo").file("a.txt", "a").init();
    let isolated = engine(&sandbox)
        .isolate_remote_push(repo.path(), &bare_remote(&sandbox))
        .unwrap();
    let mut sink = RecordingMessageSink::new();
    repo.write("first.txt", "first");
    isolated.commit_leftovers("first", &mut sink).unwrap();
    let first = repo.head();
    repo.write("second.txt", "second");
    isolated.commit_leftovers("second", &mut sink).unwrap();
    assert_ne!(repo.head(), first);
    assert_eq!(repo.head(), isolated.head(&mut sink).unwrap());
    assert!(status(&repo).is_empty());
}

#[test]
fn two_publishers_share_the_linked_worktree_index_without_touching_the_main_index() {
    let sandbox = sandbox("engine::remote_push_index::two_publishers_share_the_linked_worktree_index_without_touching_the_main_index");
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("a.txt", "base")
        .init();
    let linked = repo.worktree("linked", "linked");
    // Partially staged state belongs to the main worktree, not the linked one.
    repo.write("a.txt", "staged");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "unstaged");
    let main_index = std::fs::read(repo.path().join(".git/index")).unwrap();
    let g = engine(&sandbox);
    let source = g.capture_workflow_git_source(&linked).unwrap();
    let url = bare_remote(&sandbox);
    let first = g.isolate_workflow_transport(&source, &url).unwrap();
    let second = g.isolate_workflow_transport(&source, &url).unwrap();
    for (publication, file) in [(&first, "first.txt"), (&second, "second.txt")] {
        std::fs::write(linked.join(file), file).unwrap();
        sandbox
            .command("git")
            .args(["add", file])
            .current_dir(&linked)
            .env("GIT_DIR", git_path(publication.metadata_dir()))
            .env("GIT_WORK_TREE", &linked)
            .label("git add (shared linked worktree)")
            .run()
            .assert_success();
    }
    first.sync_workflow_metadata().unwrap();
    let published = std::fs::read(first.metadata_dir().join("index")).unwrap();
    let error = second.sync_workflow_metadata().unwrap_err().to_string();
    assert!(error.contains("changed since"), "{error}");
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        main_index
    );
    let status = sandbox
        .command("git")
        .args(["--no-optional-locks", "status", "--porcelain"])
        .current_dir(&linked)
        .label("git status (linked worktree)")
        .run();
    status.assert_success();
    let status_text = status.stdout_text();
    assert!(status_text.contains("A  first.txt"), "{status_text}");
    assert!(status_text.contains("?? second.txt"), "{status_text}");
    // Read the live admin index through Git's layout discovery, not `.git/index`.
    let path = sandbox
        .command("git")
        .args(["rev-parse", "--git-path", "index"])
        .current_dir(&linked)
        .label("git linked index path")
        .run();
    path.assert_success();
    assert_eq!(std::fs::read(path.stdout_text().trim()).unwrap(), published);
}
