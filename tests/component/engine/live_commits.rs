//! `engine::live_commits`: staging and committing in the user's own checkout
//! and in session worktrees. awman reads the files itself, and host Git never
//! looks into a nested repository.

use super::leftovers::{base, committed, sandbox, show, warnings};
#[cfg(unix)]
use super::leftovers::{script, with_submodule, Marker};
use crate::support;
use awman::data::config::env::EnvSnapshot;
use awman::data::message::RecordingMessageSink;
use awman::engine::error::EngineError;
use awman::engine::git::{CommitAllOutcome, CommitIdentity, GitEngine};
use awman_test_support::fixtures::Repo;
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};

pub(super) fn engine(sandbox: &TestSandbox) -> GitEngine {
    GitEngine::with_env(support::env_snapshot(sandbox))
}

pub(super) fn sink() -> RecordingMessageSink {
    RecordingMessageSink::new()
}

pub(super) fn git(sandbox: &TestSandbox, dir: &Path, args: &[&str]) -> String {
    let output = sandbox.command("git").args(args).current_dir(dir).run();
    output.assert_success();
    output.stdout_text().trim().to_owned()
}

/// Commit everything in `dir` and return the warnings.
pub(super) fn commit_in(sandbox: &TestSandbox, dir: &Path) -> Result<Vec<String>, EngineError> {
    let mut sink = sink();
    engine(sandbox).commit_all_logged(dir, "work", &mut sink)?;
    Ok(warnings(&sink))
}

fn commit(sandbox: &TestSandbox, repo: &Repo<'_>) {
    assert_eq!(
        commit_in(sandbox, repo.path()).unwrap(),
        Vec::<String>::new()
    );
}

/// `ls-files` entries with their stage-independent flags: `H path`, `S path`.
pub(super) fn flags(repo: &Repo<'_>) -> Vec<String> {
    repo.git(&["ls-files", "-t"])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// An engine whose Git is a script, as in `leftovers::private_with_git`.
#[cfg(unix)]
pub(super) fn engine_with_git(sandbox: &TestSandbox, cases: &str) -> GitEngine {
    let bin = sandbox.root().join("shim");
    let mut env = sandbox.env().clone();
    let path = env.get_str("PATH").unwrap().to_owned();
    env.prepend_path(&bin);
    script(
        &bin.join("git"),
        &format!("PATH='{path}'\ncase \" $* \" in\n{cases}\nesac\nexec git \"$@\""),
    );
    let env = env
        .iter()
        .map(|(k, v)| (k.to_str().unwrap().into(), v.to_str().unwrap().into()))
        .collect();
    GitEngine::with_env(
        EnvSnapshot::from_full_env(env).with_invocation(sandbox.work(), vec!["awman".into()]),
    )
}

/// Run `check` in the main checkout and in a linked worktree. In both, `sub` is
/// a submodule with uncommitted work, whose configuration names programs.
#[cfg(unix)]
fn in_both_checkouts(id: &'static str, check: impl Fn(&TestSandbox, &Marker, &Path)) {
    let sandbox = sandbox(id);
    let marker = Marker::new(&sandbox);
    let (repo, _) = with_submodule(&sandbox, &marker);
    let linked = repo.worktree("linked", "linked");
    // The same content and dates as in the main checkout: the same commit.
    let sub = marker.nested(&sandbox, "linked/sub");
    assert!(git(&sandbox, &linked, &["ls-tree", "HEAD", "sub"]).contains(&sub.head()));
    git(&sandbox, &linked, &["add", "-A"]);
    marker.assert_ran_and_reset();
    for dir in [repo.path(), linked.as_path()] {
        let entry = git(&sandbox, dir, &["ls-tree", "HEAD", "sub"]);
        check(&sandbox, &marker, dir);
        marker.assert_not_run();
        assert_eq!(git(&sandbox, dir, &["ls-tree", "HEAD", "sub"]), entry);
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/work.txt")).unwrap(),
            "new"
        );
    }
    sandbox.finish();
}

/// Git that opens the submodule, also without starting a program for it, now
/// fails. `in_both_checkouts` has shown that Git does open it.
#[cfg(unix)]
fn make_unreadable(sandbox: &TestSandbox, dir: &Path) {
    let config = dir.join("sub/.git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[not a section\n");
    std::fs::write(&config, text).unwrap();
    let status = sandbox
        .command("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .run();
    assert!(status.stderr_text().contains("bad config"));
}

#[cfg(unix)]
fn assert_submodule_warning(sink: &RecordingMessageSink) {
    let warnings = warnings(sink);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("submodule sub: awman did not look inside it"));
}

#[cfg(unix)]
#[test]
fn commit_all_starts_nothing_in_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::commit_all_starts_nothing_in_a_submodule",
        |sandbox, marker, dir| {
            std::fs::write(dir.join("new.txt"), "new").unwrap();
            engine(sandbox).commit_all(dir, "work").unwrap();
            assert_eq!(git(sandbox, dir, &["show", "HEAD:new.txt"]), "new");
            marker.assert_not_run();
            // Not opened, either.
            make_unreadable(sandbox, dir);
            let _ = std::fs::remove_file(&marker.file);
            std::fs::write(dir.join("new.txt"), "newer").unwrap();
            engine(sandbox).commit_all(dir, "work").unwrap();
        },
    );
}

#[cfg(unix)]
#[test]
fn commit_all_logged_starts_nothing_in_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::commit_all_logged_starts_nothing_in_a_submodule",
        |sandbox, marker, dir| {
            std::fs::write(dir.join("new.txt"), "new").unwrap();
            let mut sink = sink();
            let git_engine = engine(sandbox);
            git_engine
                .commit_all_logged(dir, "work", &mut sink)
                .unwrap();
            marker.assert_not_run();
            assert_submodule_warning(&sink);
            let head = git_engine.head_sha(dir).unwrap();
            let infos: Vec<_> = sink.all().into_iter().map(|m| m.text).collect();
            assert_eq!(infos.len(), 2, "{infos:?}");
            assert!(infos[1].ends_with("] work"), "{infos:?}");
            assert!(infos[1].contains(&head[..7]), "{infos:?}");

            // Only the submodule has changes, and the warning says so: there
            // is nothing to commit, and that is no error.
            git_engine
                .commit_all_logged(dir, "work", &mut sink)
                .unwrap();
            assert_eq!(warnings(&sink).len(), 2);
            assert_eq!(git_engine.head_sha(dir).unwrap(), head);
        },
    );
}

#[cfg(unix)]
#[test]
fn commit_all_with_identity_starts_nothing_in_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::commit_all_with_identity_starts_nothing_in_a_submodule",
        |sandbox, marker, dir| {
            let identity = CommitIdentity {
                name: "Given".into(),
                email: "given@example.invalid".into(),
                fallback: true,
                overrides: [
                    "-c",
                    "user.name=Given",
                    "-c",
                    "user.email=given@example.invalid",
                ]
                .map(String::from)
                .to_vec(),
            };
            let git_engine = engine(sandbox);
            let mut sink = sink();
            let outcome = git_engine
                .commit_all_with_identity_logged(dir, "work", &identity, &mut sink)
                .unwrap();
            assert_eq!(outcome, CommitAllOutcome::NothingToCommit);
            marker.assert_not_run();
            assert_submodule_warning(&sink);
            std::fs::write(dir.join("new.txt"), "new").unwrap();
            let outcome = git_engine
                .commit_all_with_identity_logged(dir, "work", &identity, &mut sink)
                .unwrap();
            let sha = git_engine.head_sha(dir).unwrap();
            assert_eq!(outcome, CommitAllOutcome::Committed { sha });
            assert_eq!(
                git(sandbox, dir, &["log", "-1", "--format=%an <%ae> %cn <%ce>"]),
                "Given <given@example.invalid> Given <given@example.invalid>"
            );
        },
    );
}

#[cfg(unix)]
#[test]
fn staging_paths_starts_nothing_in_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::staging_paths_starts_nothing_in_a_submodule",
        |sandbox, _, dir| {
            std::fs::write(dir.join("a.txt"), "staged").unwrap();
            std::fs::write(dir.join("b.txt"), "not staged").unwrap();
            let mut sink = sink();
            let paths = ["a.txt", "sub"].map(String::from);
            engine(sandbox)
                .stage_paths_logged(dir, &paths, &mut sink)
                .unwrap();
            assert_submodule_warning(&sink);
            assert_eq!(
                git(sandbox, dir, &["diff", "--cached", "--name-only"]),
                "a.txt"
            );
        },
    );
}

/// Also when nothing is staged.
#[cfg(unix)]
#[test]
fn a_squash_commit_starts_nothing_in_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::a_squash_commit_starts_nothing_in_a_submodule",
        |sandbox, _, dir| {
            let error = engine(sandbox)
                .commit_merge_logged(dir, Some("squash"), &mut sink())
                .unwrap_err();
            assert!(error.to_string().contains("nothing to commit"), "{error}");
        },
    );
}

/// With changes, `git commit` starts no program, but reads the submodule.
#[cfg(unix)]
#[test]
fn a_squash_commit_never_opens_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::a_squash_commit_never_opens_a_submodule",
        |sandbox, _, dir| {
            std::fs::write(dir.join("new.txt"), "new").unwrap();
            git(sandbox, dir, &["update-index", "--add", "new.txt"]);
            make_unreadable(sandbox, dir);
            let git_engine = engine(sandbox);
            git_engine
                .commit_merge_logged(dir, Some("squash"), &mut sink())
                .unwrap();
            assert_eq!(git(sandbox, dir, &["log", "-1", "--format=%s"]), "squash");
        },
    );
}

/// `git merge --squash` has to run first, so the submodule only becomes
/// unreadable when awman starts to commit.
#[cfg(unix)]
#[test]
fn the_commit_of_a_squash_merge_never_opens_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::the_commit_of_a_squash_merge_never_opens_a_submodule",
        |sandbox, _, dir| {
            let config = dir.join("sub/.git/config");
            let readable = std::fs::read_to_string(&config).unwrap();
            let cases = format!("*' commit '*) echo '[broken' >> '{}';;", config.display());
            let git_engine = engine_with_git(sandbox, &cases);
            for (name, logged) in [("one", false), ("two", true)] {
                let branch = format!("{name}-{}", dir.file_name().unwrap().to_str().unwrap());
                let parent = git(sandbox, dir, &["rev-parse", "HEAD"]);
                let start = git(sandbox, dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
                git(sandbox, dir, &["checkout", "-q", "-b", &branch]);
                std::fs::write(dir.join(name), "branch").unwrap();
                git(sandbox, dir, &["update-index", "--add", name]);
                git(sandbox, dir, &["commit", "-q", "-m", "branch work"]);
                git(sandbox, dir, &["checkout", "-q", &start]);
                if logged {
                    git_engine.merge_branch_logged(dir, &branch, dir, true, &mut sink())
                } else {
                    git_engine.merge_branch(dir, &branch, dir)
                }
                .unwrap();
                assert!(std::fs::read_to_string(&config)
                    .unwrap()
                    .contains("[broken"));
                std::fs::write(&config, &readable).unwrap();
                assert_eq!(
                    git(sandbox, dir, &["log", "-1", "--format=%s|%P"]),
                    format!("Implement {branch}|{parent}")
                );
                assert_eq!(
                    git(sandbox, dir, &["show", &format!("HEAD:{name}")]),
                    "branch"
                );
                let state = git(sandbox, dir, &["rev-parse", "--git-path", "SQUASH_MSG"]);
                assert!(!dir.join(state).exists());
            }
        },
    );
}

/// Leave `dir` in a merge with a conflict in `b.txt`.
fn conflict(sandbox: &TestSandbox, dir: &Path) {
    let start = git(sandbox, dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let side = format!("side-{start}");
    git(sandbox, dir, &["checkout", "-q", "-b", &side]);
    std::fs::write(dir.join("b.txt"), "side").unwrap();
    std::fs::write(dir.join("side.txt"), "side").unwrap();
    git(
        sandbox,
        dir,
        &["update-index", "--add", "b.txt", "side.txt"],
    );
    git(sandbox, dir, &["commit", "-q", "-m", "side"]);
    git(sandbox, dir, &["checkout", "-q", &start]);
    std::fs::write(dir.join("b.txt"), "ours").unwrap();
    git(sandbox, dir, &["update-index", "b.txt"]);
    git(sandbox, dir, &["commit", "-q", "-m", "ours"]);
    let merge = sandbox
        .command("git")
        .args(["merge", "-m", "Merge side", &side])
        .current_dir(dir)
        .run();
    assert!(!merge.exit.success());
    assert_ne!(git(sandbox, dir, &["ls-files", "-u"]), "");
}

fn assert_merge_concluded(sandbox: &TestSandbox, dir: &Path) {
    assert_eq!(
        git(sandbox, dir, &["log", "-1", "--format=%P"])
            .split(' ')
            .count(),
        2
    );
    for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE"] {
        let path = git(sandbox, dir, &["rev-parse", "--git-path", name]);
        assert!(!dir.join(path).exists(), "{name}");
    }
    assert_eq!(git(sandbox, dir, &["show", "HEAD:side.txt"]), "side");
    assert_eq!(git(sandbox, dir, &["ls-files", "-u"]), "");
}

#[cfg(unix)]
#[test]
fn concluding_a_merge_never_opens_a_submodule() {
    in_both_checkouts(
        "engine::live_commits::concluding_a_merge_never_opens_a_submodule",
        |sandbox, marker, dir| {
            conflict(sandbox, dir);
            std::fs::write(dir.join("b.txt"), "resolved").unwrap();
            git(sandbox, dir, &["update-index", "b.txt"]);
            make_unreadable(sandbox, dir);
            let _ = std::fs::remove_file(&marker.file);
            engine(sandbox)
                .commit_merge_logged(dir, None, &mut sink())
                .unwrap();
            assert_merge_concluded(sandbox, dir);
            let message = git(sandbox, dir, &["log", "-1", "--format=%s"]);
            assert_eq!(message, "Merge side");
        },
    );
}

#[test]
fn an_unresolved_merge_is_staged_and_concluded() {
    let sandbox = sandbox("engine::live_commits::an_unresolved_merge_is_staged_and_concluded");
    let repo = base(&sandbox);
    let engine = engine(&sandbox);
    conflict(&sandbox, repo.path());
    let error = engine
        .commit_merge_logged(repo.path(), None, &mut sink())
        .unwrap_err();
    assert!(error.to_string().contains("b.txt: unmerged"), "{error}");
    repo.write("b.txt", "resolved").write("a.txt", "not staged");
    engine
        .stage_paths_logged(repo.path(), &["b.txt".into()], &mut sink())
        .unwrap();
    engine
        .commit_merge_logged(repo.path(), None, &mut sink())
        .unwrap();
    assert_merge_concluded(&sandbox, repo.path());
    assert_eq!(show(&sandbox, &repo, "b.txt"), "resolved");
    assert_eq!(repo.git(&["status", "--porcelain"]), "M a.txt");

    // Committing everything concludes a merge, too.
    repo.git(&["checkout", "-q", "-b", "again"]);
    repo.commit("a");
    conflict(&sandbox, repo.path());
    std::fs::remove_file(repo.path().join("b.txt")).unwrap();
    commit(&sandbox, &repo);
    assert_merge_concluded(&sandbox, repo.path());
    assert!(!committed(&repo).contains(&"100644 b.txt".to_owned()));
    assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "work");
    sandbox.finish();
}

/// `git commit` does the same for a commit in the middle of one of these.
#[test]
fn committing_everything_ends_a_cherry_pick() {
    let sandbox = sandbox("engine::live_commits::committing_everything_ends_a_cherry_pick");
    let repo = base(&sandbox);
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("b.txt", "side").commit("side");
    repo.checkout("main");
    repo.write("b.txt", "ours").commit("ours");
    let head = repo.head();
    sandbox
        .command("git")
        .args(["cherry-pick", "side"])
        .current_dir(repo.path())
        .run();
    let state = repo.path().join(".git/CHERRY_PICK_HEAD");
    assert!(state.exists());
    repo.write("b.txt", "resolved");
    commit(&sandbox, &repo);
    assert!(!state.exists());
    assert_eq!(
        repo.git(&["log", "-1", "--format=%P %s"]),
        format!("{head} work")
    );
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    sandbox.finish();
}

/// `git commit` applies these changes to the work tree, which is empty here.
#[test]
fn changes_that_git_set_aside_for_a_merge_stay_in_the_stash_list() {
    let sandbox = sandbox(
        "engine::live_commits::changes_that_git_set_aside_for_a_merge_stay_in_the_stash_list",
    );
    let repo = base(&sandbox);
    repo.git(&["config", "merge.autoStash", "true"]);
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("b.txt", "side").commit("side");
    repo.checkout("main");
    repo.write("b.txt", "ours").commit("ours");
    repo.write("a.txt", "uncommitted");
    sandbox
        .command("git")
        .args(["merge", "side"])
        .current_dir(repo.path())
        .run();
    repo.write("b.txt", "resolved");
    repo.git(&["update-index", "b.txt"]);
    let mut sink = sink();
    engine(&sandbox)
        .commit_merge_logged(repo.path(), None, &mut sink)
        .unwrap();
    let warnings = warnings(&sink);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("git stash pop"));
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    repo.git(&["stash", "pop"]);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "uncommitted"
    );
    sandbox.finish();
}

#[test]
fn rerere_still_learns_how_a_conflict_was_resolved() {
    let sandbox = sandbox("engine::live_commits::rerere_still_learns_how_a_conflict_was_resolved");
    let repo = base(&sandbox);
    repo.git(&["config", "rerere.enabled", "true"]);
    conflict(&sandbox, repo.path());
    repo.write("b.txt", "resolved");
    let engine = engine(&sandbox);
    engine
        .stage_paths_logged(repo.path(), &["b.txt".into()], &mut sink())
        .unwrap();
    engine
        .commit_merge_logged(repo.path(), None, &mut sink())
        .unwrap();
    let mut recorded = std::fs::read_dir(repo.path().join(".git/rr-cache")).unwrap();
    let recorded = recorded.next().unwrap().unwrap().path().join("postimage");
    assert_eq!(std::fs::read_to_string(recorded).unwrap(), "resolved");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_submodule_in_a_conflict_gets_the_commit_that_is_checked_out() {
    let sandbox = sandbox(
        "engine::live_commits::a_submodule_in_a_conflict_gets_the_commit_that_is_checked_out",
    );
    let marker = Marker::new(&sandbox);
    let (repo, sub) = with_submodule(&sandbox, &marker);
    let first = sub.head();
    let mut commits = Vec::new();
    for branch in ["theirs", "ours"] {
        sub.git(&["checkout", "-q", "-f", "-B", "work", &first]);
        sub.git(&["commit", "-q", "--allow-empty", "-m", branch]);
        repo.git(&["checkout", "-q", "-B", branch, "main"]);
        let entry = format!("160000,{},sub", sub.head());
        repo.git(&["update-index", "--cacheinfo", &entry]);
        repo.git(&["commit", "-q", "-m", branch]);
        commits.push(sub.head());
    }
    // Neither side's commit is checked out.
    sub.git(&["commit", "-q", "--allow-empty", "-m", "resolution"]);
    sandbox
        .command("git")
        .args(["merge", "theirs"])
        .current_dir(repo.path())
        .run();
    assert!(repo.git(&["ls-files", "-u"]).contains(&commits[0]));
    let _ = std::fs::remove_file(&marker.file);
    make_unreadable(&sandbox, repo.path());
    let _ = std::fs::remove_file(&marker.file);
    let index = repo.path().join(".git/index");
    let conflicted = std::fs::read(&index).unwrap();
    let resolution = std::fs::read_to_string(sub.path().join(".git/refs/heads/work")).unwrap();
    let resolution = resolution.trim();
    assert!(!commits.iter().any(|commit| commit == resolution));
    // Without a commit that awman can read, this side's stays.
    for (reftable, expected) in [(false, resolution), (true, commits[1].as_str())] {
        std::fs::write(&index, &conflicted).unwrap();
        if reftable {
            std::fs::create_dir(sub.path().join(".git/reftable")).unwrap();
        }
        let mut sink = sink();
        engine(&sandbox)
            .stage_paths_logged(repo.path(), &["sub".into()], &mut sink)
            .unwrap();
        marker.assert_not_run();
        let warnings = warnings(&sink);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("submodule sub was in a merge conflict"));
        assert_eq!(warnings[0].contains("could not read"), reftable);
        let staged = repo.git(&["ls-files", "--stage", "sub"]);
        assert_eq!(staged, format!("160000 {expected} 0\tsub"));
    }
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn untracked_repositories_are_left_out_with_a_warning() {
    let sandbox =
        sandbox("engine::live_commits::untracked_repositories_are_left_out_with_a_warning");
    let marker = Marker::new(&sandbox);
    let repo = base(&sandbox);
    marker.nested(&sandbox, "repo/untracked");
    repo.write("was-file", "f");
    repo.git(&["update-index", "--add", "was-file"]);
    repo.git(&["commit", "-q", "-m", "file"]);
    std::fs::remove_file(repo.path().join("was-file")).unwrap();
    marker.nested(&sandbox, "repo/was-file");
    let warnings = commit_in(&sandbox, repo.path()).unwrap();
    marker.assert_not_run();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("untracked/ is a Git repository of its own"));
    assert!(warnings[1].starts_with("was-file is a Git repository of its own"));
    let files = ["100644 .gitignore", "100644 a.txt", "100644 b.txt"];
    assert_eq!(committed(&repo), files);
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn ordinary_changes_of_every_kind_are_committed() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    let sandbox = sandbox("engine::live_commits::ordinary_changes_of_every_kind_are_committed");
    let repo = base(&sandbox);
    let at = |name: &str| repo.path().join(name);
    let mode = |name: &str, mode: u32| {
        std::fs::set_permissions(at(name), std::fs::Permissions::from_mode(mode)).unwrap()
    };
    repo.write("to-script", "s").write("to-plain", "p");
    repo.write("gone", "g")
        .write("dir/x", "x")
        .write("file", "f");
    mode("to-plain", 0o755);
    symlink("a.txt", at("old-link")).unwrap();
    symlink("a.txt", at("same-link")).unwrap();
    repo.commit("more");

    repo.write("a.txt", "edited")
        .write("new/deep/file", "new")
        .write("empty", "")
        .write("ignored", "no")
        .write("excluded", "no")
        .write("global", "no")
        .write("forced/ignored", "forced")
        .write("intended", "content")
        .write("intended-empty", "");
    repo.git(&["add", "-f", "forced/ignored"]);
    repo.git(&["add", "-N", "intended", "intended-empty"]);
    repo.write(".git/info/exclude", "excluded\n");
    let ignore = sandbox.root().join("global-ignore");
    std::fs::write(&ignore, "global\n").unwrap();
    let ignore = ignore.to_str().unwrap();
    git(
        &sandbox,
        repo.path(),
        &["config", "--global", "core.excludesFile", ignore],
    );
    // Staged and then changed again: what is on disk counts.
    repo.write("staged", "staged");
    repo.git(&["add", "staged"]);
    repo.write("staged", "newer!");
    mode("to-script", 0o755);
    mode("to-plain", 0o644);
    for name in ["gone", "dir/x", "file", "old-link"] {
        std::fs::remove_file(at(name)).unwrap();
    }
    std::fs::remove_dir(at("dir")).unwrap();
    repo.write("dir", "now a file").write("file/x", "x");
    symlink("nowhere", at("old-link")).unwrap();
    symlink("new", at("dir-link")).unwrap();
    let mut odd: Vec<&[u8]> = vec![b"-dash", b"sp ace", b"new\nline"];
    // macOS has only names that are UTF-8.
    let any_bytes = !cfg!(target_os = "macos");
    if any_bytes {
        odd.push(b"b\xffd");
    }
    for name in odd {
        std::fs::write(repo.path().join(std::ffi::OsStr::from_bytes(name)), name).unwrap();
    }
    commit(&sandbox, &repo);

    let mut expected = vec![
        "100644 -dash",
        "100644 .gitignore",
        "100644 a.txt",
        "100644 b.txt",
        "100644 dir",
        "120000 dir-link",
        "100644 empty",
        "100644 file/x",
        "100644 forced/ignored",
        "100644 intended",
        "100644 intended-empty",
        "100644 new\nline",
        "100644 new/deep/file",
        "120000 old-link",
        "120000 same-link",
        "100644 sp ace",
        "100644 staged",
        "100644 to-plain",
        "100755 to-script",
    ];
    if any_bytes {
        expected.push("100644 b\u{fffd}d");
    }
    expected.sort_by_key(|entry| entry[7..].to_owned());
    let mut found = committed(&repo);
    found.sort_by_key(|entry| entry[7..].to_owned());
    assert_eq!(found, expected);
    let show = |path: &str| show(&sandbox, &repo, path);
    assert_eq!(show("a.txt"), "edited");
    assert_eq!(show("staged"), "newer!");
    assert_eq!(show("intended"), "content");
    assert_eq!(show("old-link"), "nowhere");
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    assert_eq!(repo.git(&["reflog", "-1", "--format=%gs"]), "commit: work");

    // A detached HEAD moves itself, and no branch.
    let head = repo.head();
    repo.git(&["checkout", "-q", "--detach"]);
    repo.write("a.txt", "detached");
    commit(&sandbox, &repo);
    assert_eq!(repo.git(&["rev-parse", "HEAD~1"]), head);
    assert_eq!(repo.git(&["rev-parse", "main"]), head);
    sandbox.finish();
}

#[test]
fn the_first_commit_of_a_repository_can_be_made() {
    let sandbox = sandbox("engine::live_commits::the_first_commit_of_a_repository_can_be_made");
    let dir = sandbox.work().join("empty");
    std::fs::create_dir(&dir).unwrap();
    git(&sandbox, &dir, &["init", "-q"]);
    let error = commit_in(&sandbox, &dir).unwrap_err();
    assert!(error.to_string().contains("nothing to commit"), "{error}");
    std::fs::write(dir.join("a"), "a").unwrap();
    commit_in(&sandbox, &dir).unwrap();
    assert_eq!(git(&sandbox, &dir, &["log", "--format=%s %P"]), "work");
    assert_eq!(git(&sandbox, &dir, &["status", "--porcelain"]), "");

    // Not the repository that `dir` is in.
    let below = dir.join("below");
    std::fs::create_dir(&below).unwrap();
    let error = commit_in(&sandbox, &below).unwrap_err();
    assert!(
        error.to_string().contains("not the top directory"),
        "{error}"
    );
    sandbox.finish();
}

#[test]
fn line_endings_follow_attributes_and_the_users_configuration() {
    let sandbox =
        sandbox("engine::live_commits::line_endings_follow_attributes_and_the_users_configuration");
    let repo = base(&sandbox);
    repo.write("dos.txt", "one\r\n").commit("dos");
    repo.write(".gitattributes", "*.bat text eol=crlf\n*.raw -text\n");
    repo.commit("attributes");
    git(
        &sandbox,
        repo.path(),
        &["config", "--global", "core.autocrlf", "true"],
    );
    repo.write("run.bat", "one\r\n")
        .write("new.txt", "auto\r\n")
        .write("dos.txt", "two\r\n")
        .write("x.raw", "raw\r\n");
    commit(&sandbox, &repo);
    let show = |path: &str| show(&sandbox, &repo, path);
    assert_eq!(show("run.bat"), "one\n");
    assert_eq!(show("new.txt"), "auto\n");
    assert_eq!(show("dos.txt"), "two\r\n");
    assert_eq!(show("x.raw"), "raw\r\n");
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    let error = commit_in(&sandbox, repo.path()).unwrap_err();
    assert!(error.to_string().contains("nothing to commit"), "{error}");
    sandbox.finish();
}

/// awman switches filters off. The files that the user's own Git ran them for
/// have other content than their blobs, and are unchanged all the same.
#[cfg(unix)]
#[test]
fn an_unchanged_file_with_a_filter_stays_as_it_is() {
    let sandbox = sandbox("engine::live_commits::an_unchanged_file_with_a_filter_stays_as_it_is");
    let repo = base(&sandbox);
    repo.git(&["config", "filter.upper.clean", "tr a-z A-Z"]);
    repo.git(&["config", "filter.upper.smudge", "tr A-Z a-z"]);
    repo.write(".gitattributes", "*.up filter=upper\n")
        .write("x.up", "content");
    repo.commit("filtered");
    assert_eq!(show(&sandbox, &repo, "x.up"), "CONTENT");
    // Older than the index, as Git requires it to trust the times.
    age(&repo, &["x.up"]);
    repo.write("a.txt", "edited");
    commit(&sandbox, &repo);
    assert_eq!(show(&sandbox, &repo, "x.up"), "CONTENT");
    assert_eq!(show(&sandbox, &repo, "a.txt"), "edited");
    sandbox.finish();
}

/// Set the files' times back by an hour, and let Git record that.
fn age(repo: &Repo<'_>, names: &[&str]) {
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for name in names {
        let file = std::fs::File::options()
            .write(true)
            .open(repo.path().join(name))
            .unwrap();
        file.set_modified(hour_ago).unwrap();
    }
    repo.git(&["update-index", "-q", "--refresh"]);
}

fn recorded_mtime(repo: &Repo<'_>, name: &str) -> String {
    let data = repo.git(&["ls-files", "--debug", "--", name]);
    let mtime = data.lines().find(|line| line.contains("mtime"));
    mtime.unwrap().trim().to_owned()
}

#[test]
fn unchanged_files_keep_their_index_data() {
    let sandbox = sandbox("engine::live_commits::unchanged_files_keep_their_index_data");
    let repo = base(&sandbox);
    age(&repo, &["b.txt", "a.txt"]);
    let before = recorded_mtime(&repo, "b.txt");
    assert_ne!(before, "mtime: 0:0");
    // Written in the same second as the index: Git can't trust its times.
    repo.write("fresh", "1").commit("fresh");
    let written = std::fs::metadata(repo.path().join("fresh")).unwrap();
    let index = std::fs::File::options()
        .write(true)
        .open(repo.path().join(".git/index"))
        .unwrap();
    index.set_modified(written.modified().unwrap()).unwrap();
    // Windows doesn't let awman read a file that is open for writing.
    drop(index);
    repo.write("a.txt", "x");
    let paths = ["a.txt".to_owned()];
    engine(&sandbox)
        .stage_paths_logged(repo.path(), &paths, &mut sink())
        .unwrap();
    assert_eq!(recorded_mtime(&repo, "b.txt"), before);
    assert_eq!(recorded_mtime(&repo, "a.txt"), "mtime: 0:0");
    assert_eq!(recorded_mtime(&repo, "fresh"), "mtime: 0:0");
    assert_eq!(repo.git(&["status", "--porcelain"]), "M  a.txt");
    sandbox.finish();
}

#[test]
fn index_flags_keep_their_meaning() {
    let sandbox = sandbox("engine::live_commits::index_flags_keep_their_meaning");
    let repo = base(&sandbox);
    repo.git(&["update-index", "--skip-worktree", "a.txt"]);
    repo.git(&["update-index", "--assume-unchanged", "b.txt"]);
    repo.write("a.txt", "local").write("new", "new");
    commit(&sandbox, &repo);
    assert_eq!(show(&sandbox, &repo, "a.txt"), "a");
    assert!(flags(&repo).contains(&"S a.txt".to_owned()));
    assert!(repo.git(&["ls-files", "-v"]).contains("h b.txt"));

    // As for `git add`: neither the edit nor a deletion counts, and there is
    // nothing else to commit.
    repo.write("b.txt", "edited");
    let error = commit_in(&sandbox, repo.path()).unwrap_err();
    assert!(error.to_string().contains("nothing to commit"), "{error}");
    std::fs::remove_file(repo.path().join("b.txt")).unwrap();
    repo.write("new", "newer");
    commit(&sandbox, &repo);
    assert_eq!(show(&sandbox, &repo, "new"), "newer");
    assert_eq!(show(&sandbox, &repo, "b.txt"), "b");
    assert!(repo.git(&["ls-files", "-v"]).contains("h b.txt"));

    // Without the mark, the file is an ordinary one again.
    repo.git(&["update-index", "--no-assume-unchanged", "b.txt"]);
    repo.write("b.txt", "edited");
    commit(&sandbox, &repo);
    assert_eq!(show(&sandbox, &repo, "b.txt"), "edited");
    sandbox.finish();
}

#[test]
fn a_split_index_works() {
    let sandbox = sandbox("engine::live_commits::a_split_index_works");
    let repo = base(&sandbox);
    repo.git(&["update-index", "--split-index"]);
    repo.write("staged", "staged");
    repo.git(&["add", "staged"]);
    engine(&sandbox)
        .commit_merge_logged(repo.path(), Some("staged"), &mut sink())
        .unwrap();
    repo.write("a.txt", "edited");
    commit(&sandbox, &repo);
    assert_eq!(show(&sandbox, &repo, "a.txt"), "edited");
    assert_eq!(show(&sandbox, &repo, "staged"), "staged");
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    sandbox.finish();
}

#[test]
fn staging_takes_exactly_the_given_paths() {
    let sandbox = sandbox("engine::live_commits::staging_takes_exactly_the_given_paths");
    let repo = base(&sandbox);
    repo.write("dir/x", "x")
        .write("dir/y", "y")
        .write("dirty", "d");
    repo.commit("directory");
    repo.write("dir/x", "edited")
        .write("dir/new", "new")
        .write("dir/ignored", "no")
        .write("dirty", "edited")
        .write("[d]irty", "a name, not a pattern")
        .write("a.txt", "edited");
    for name in ["dir/y", "b.txt"] {
        std::fs::remove_file(repo.path().join(name)).unwrap();
    }
    repo.git(&["add", "-N", "a.txt"]);
    let engine = engine(&sandbox);
    let stage = |paths: &[&str]| {
        let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        engine.stage_paths_logged(repo.path(), &paths, &mut sink())
    };
    stage(&["dir", "[d]irty", "b.txt"]).unwrap();
    assert_eq!(
        repo.git(&["diff", "--cached", "--name-status"]),
        "A\t[d]irty\nD\tb.txt\nA\tdir/new\nM\tdir/x\nD\tdir/y"
    );
    let before = std::fs::read(repo.path().join(".git/index")).unwrap();
    let error = stage(&["a.txt", "missing"]).unwrap_err();
    assert!(
        error.to_string().contains("'missing' did not match"),
        "{error}"
    );
    let after = std::fs::read(repo.path().join(".git/index")).unwrap();
    assert!(before == after);
    sandbox.finish();
}

/// The script changes the live index each time after awman has read it.
#[cfg(unix)]
#[test]
fn an_index_that_changes_during_the_commit_is_not_replaced() {
    let sandbox =
        sandbox("engine::live_commits::an_index_that_changes_during_the_commit_is_not_replaced");
    let repo = base(&sandbox);
    repo.write("a.txt", "edited");
    let head = repo.head();
    let state = sandbox.root().join("state");
    let (clone, state) = (repo.path().display(), state.display());
    let change = format!(
        "echo x >> '{state}'; n=$(wc -l < '{state}'); (unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE; cd '{clone}'; git update-index --add --cacheinfo 100644,$(git rev-parse HEAD:a.txt),other$((n)))"
    );
    let always = engine_with_git(&sandbox, &format!("*' --others '*) {change};;"));
    let error = always
        .commit_all_logged(repo.path(), "work", &mut sink())
        .unwrap_err();
    assert!(error.to_string().contains("changed since"), "{error}");
    assert_eq!(repo.head(), head);
    assert_eq!(
        repo.git(&["diff", "--cached", "--name-only"]),
        "other1\nother2"
    );
    assert!(!repo.path().join(".git/index.lock").exists());

    // `git status` in an editor does this once in a while.
    let once = engine_with_git(
        &sandbox,
        &format!("*' --others '*) if ! grep -q once '{state}'; then {change}; echo once >> '{state}'; fi;;"),
    );
    once.commit_all_logged(repo.path(), "work", &mut sink())
        .unwrap();
    assert_eq!(show(&sandbox, &repo, "a.txt"), "edited");

    // A lock of another Git command stops it, and stays.
    let head = repo.head();
    repo.write("a.txt", "again").write(".git/index.lock", "");
    let error = commit_in(&sandbox, repo.path()).unwrap_err();
    assert!(error.to_string().contains("another Git process"), "{error}");
    assert_eq!(repo.head(), head);
    assert!(repo.path().join(".git/index.lock").exists());
    sandbox.finish();
}

/// A refused commit leaves the index as it was, too.
#[test]
fn a_commit_that_git_refuses_changes_nothing() {
    let sandbox = sandbox("engine::live_commits::a_commit_that_git_refuses_changes_nothing");
    let repo = base(&sandbox);
    repo.write("a.txt", "edited");
    let head = repo.head();
    let error = engine(&sandbox)
        .commit_all_logged(repo.path(), "", &mut sink())
        .unwrap_err();
    assert!(
        error.to_string().contains("empty commit message"),
        "{error}"
    );
    assert_eq!(repo.head(), head);
    assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
    sandbox.finish();
}

/// The directory becomes a link during the commit.
#[cfg(unix)]
#[test]
fn a_directory_that_becomes_a_link_is_not_followed() {
    let sandbox = sandbox("engine::live_commits::a_directory_that_becomes_a_link_is_not_followed");
    let repo = base(&sandbox);
    let host = sandbox.root().join("host");
    std::fs::create_dir(&host).unwrap();
    for name in ["tracked", "untracked", ".gitattributes"] {
        std::fs::write(host.join(name), "outside").unwrap();
    }
    repo.write("d/tracked", "agent").commit("d");
    repo.write("d/tracked", "agent 2")
        .write("d/untracked", "agent");
    let start = repo.head();
    let saved: PathBuf = sandbox.root().join("saved");
    let (clone, input) = (repo.path().display(), sandbox.root().join("input"));
    let swap = format!(
        "[ -L '{clone}/d' ] || {{ mv '{clone}/d' '{}'; ln -s '{}' '{clone}/d'; }}",
        saved.display(),
        host.display()
    );
    let input = input.display();
    let listed = format!("*' --others '*) git \"$@\"; code=$?; {swap}; exit $code;;");
    let converted = format!("*' --add '*) cat > '{input}'; {swap}; exec git \"$@\" < '{input}';;");
    for (cases, brought) in [(listed, false), (converted, true)] {
        engine_with_git(&sandbox, &cases)
            .commit_all_logged(repo.path(), "work", &mut sink())
            .unwrap();
        assert!(repo.path().join("d").is_symlink(), "the swap happened");
        let found = committed(&repo).contains(&"100644 d/untracked".to_owned());
        assert_eq!(found, brought, "{cases}");
        let objects = ["cat-file", "--batch-all-objects", "--batch"];
        assert!(!repo.git(&objects).contains("outside"));
        std::fs::remove_file(repo.path().join("d")).unwrap();
        std::fs::rename(&saved, repo.path().join("d")).unwrap();
        repo.git(&["reset", "-q", &start]);
    }
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_file_that_becomes_a_repository_during_the_commit_does_no_harm() {
    let sandbox = sandbox(
        "engine::live_commits::a_file_that_becomes_a_repository_during_the_commit_does_no_harm",
    );
    let marker = Marker::new(&sandbox);
    let repo = base(&sandbox);
    marker.nested(&sandbox, "other");
    repo.write("a.txt", "x")
        .write("b.txt", "x")
        .write("fifo", "x");
    let cases = format!(
        "*' --others '*) git \"$@\"; code=$?; cd '{}'; rm fifo a.txt; mkfifo fifo; mv '{}' a.txt; exit $code;;",
        repo.path().display(),
        sandbox.work().join("other").display()
    );
    let mut sink = sink();
    engine_with_git(&sandbox, &cases)
        .commit_all_logged(repo.path(), "work", &mut sink)
        .unwrap();
    marker.assert_not_run();
    assert_eq!(committed(&repo), ["100644 .gitignore", "100644 b.txt"]);
    let warnings = warnings(&sink);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("a.txt is a Git repository of its own"));
    sandbox.finish();
}

/// Most commands of a commit share one reading of the configuration. Neither a
/// later change of it nor another branch makes them start a program.
#[cfg(unix)]
#[test]
fn a_filter_that_is_configured_during_a_commit_does_not_run() {
    let sandbox =
        sandbox("engine::live_commits::a_filter_that_is_configured_during_a_commit_does_not_run");
    let marker = Marker::new(&sandbox);
    let program = sandbox.root().join("programs/record");
    let repo = base(&sandbox);
    repo.write(".gitattributes", "* filter=mark\n");
    repo.commit("attributes");
    repo.create_branch("other");
    // The user's own configuration has the filter on one branch only.
    let included = sandbox.root().join("included");
    let filter = format!("[filter \"mark\"]\n\tclean = '{}'\n", program.display());
    std::fs::write(&included, &filter).unwrap();
    let include = included.display().to_string();
    let key = "includeIf.onbranch:other.path";
    repo.git(&["config", "--global", key, &include]);

    let config = repo.path().join(".git/config");
    let head = repo.path().join(".git/HEAD");
    let original = std::fs::read(&config).unwrap();
    for change in [
        format!("cat '{include}' >> '{}'", config.display()),
        format!("echo 'ref: refs/heads/other' > '{}'", head.display()),
    ] {
        repo.write("a.txt", format!("edited before: {change}"));
        let cases = format!("*' --others '*) git \"$@\"; code=$?; {change}; exit $code;;");
        engine_with_git(&sandbox, &cases)
            .commit_all(repo.path(), "work")
            .unwrap();
        assert_eq!(repo.git(&["branch", "--show-current"]), {
            if change.contains("HEAD") {
                "other"
            } else {
                "main"
            }
        });
        marker.assert_not_run();
        assert!(show(&sandbox, &repo, "a.txt").starts_with("edited"));
        std::fs::write(&config, &original).unwrap();
    }
    // Control: the filter works with plain Git.
    repo.write("a.txt", "again");
    repo.git(&["add", "-A"]);
    marker.assert_ran_and_reset();
    sandbox.finish();
}

/// An index can have an entry that Git itself would never add.
#[test]
fn an_entry_for_a_path_that_git_refuses_is_named_with_its_remedy() {
    let sandbox = sandbox(
        "engine::live_commits::an_entry_for_a_path_that_git_refuses_is_named_with_its_remedy",
    );
    let repo = base(&sandbox);
    let stored = repo.git(&["rev-parse", "HEAD:a.txt"]);
    let config = std::fs::read(repo.path().join(".git/config")).unwrap();
    for (name, refused) in [(".gix/config", ".git/config"), (".gix/gone", ".git/gone")] {
        let entry = format!("100644,{stored},{name}");
        // Without the checksum at its end, Git accepts the edited index.
        repo.git(&[
            "-c",
            "index.skipHash=true",
            "update-index",
            "--add",
            "--cacheinfo",
            &entry,
        ]);
        let index = repo.path().join(".git/index");
        let mut bytes = std::fs::read(&index).unwrap();
        let at = bytes.windows(name.len()).position(|w| w == name.as_bytes());
        let at = at.unwrap();
        bytes[at..at + name.len()].copy_from_slice(refused.as_bytes());
        std::fs::write(&index, bytes).unwrap();

        repo.write("b.txt", refused);
        let head = repo.head();
        let error = commit_in(&sandbox, repo.path()).unwrap_err().to_string();
        assert_eq!(repo.head(), head);
        let remedy = format!("git rm --cached -f -- '{refused}'");
        assert!(
            error.contains(refused) && error.contains(&remedy),
            "{error}"
        );
        repo.git(&["rm", "-q", "--cached", "-f", "--", refused]);
        commit(&sandbox, &repo);
        assert_eq!(show(&sandbox, &repo, "b.txt"), refused);
    }
    let kept = std::fs::read(repo.path().join(".git/config")).unwrap();
    assert_eq!(kept, config);
    sandbox.finish();
}
