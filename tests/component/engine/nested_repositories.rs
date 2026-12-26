//! Host Git queries in a work tree that holds submodules or other
//! repositories: they start nothing inside those, still report a submodule at
//! another commit, and `nested_repositories` names what was not looked into.

use crate::support;
use awman::data::message::{MessageLevel, RecordingMessageSink};
use awman::engine::error::EngineError;
use awman::engine::git::{GitEngine, WorktreeUpdate};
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

/// A repository `top` with a commit that records the repository `nest`, whose
/// own configuration names a content filter that creates `marker`.
pub(super) struct World<'a> {
    pub top: Repo<'a>,
    pub nest: Repo<'a>,
    pub base: String,
    marker: PathBuf,
}

impl<'a> World<'a> {
    fn new(sandbox: &'a TestSandbox) -> Self {
        Self::at(sandbox, "top")
    }

    pub fn at(sandbox: &'a TestSandbox, name: &str) -> Self {
        let top = RepoBuilder::new(sandbox, name).file("a", "a\n").init();
        let nest = RepoBuilder::at(sandbox, top.path().join("nest"))
            .file("f", "aaaa")
            .init();
        let base = top.commit("record nest");
        let marker = sandbox.root().join("marker");
        let world = Self {
            top,
            nest,
            base,
            marker,
        };
        let marker = world.marker.display().to_string().replace('\\', "/");
        let filter = format!("echo ran >> '{marker}'; cat");
        world.nest.git(&["config", "filter.mark.clean", &filter]);
        std::fs::write(
            world.nest.path().join(".git/info/attributes"),
            "* filter=mark\n",
        )
        .unwrap();
        world
    }

    /// Change the nested file without changing its size, so that Git has to
    /// read it, through the filter, to know that it changed.
    pub fn edit_inside(&self) {
        self.nest.write("f", "bbbb");
    }

    fn path(&self) -> &Path {
        self.top.path()
    }

    pub fn filter_ran(&self) -> bool {
        self.marker.exists()
    }

    pub fn forget(&self) {
        let _ = std::fs::remove_file(&self.marker);
    }
}

/// Repository settings that ask Git to look inside.
const INSIDE: &[(&str, &str)] = &[
    ("submodule.nest.path", "nest"),
    ("submodule.nest.ignore", "none"),
    ("submodule.nest.active", "true"),
    ("submodule.recurse", "true"),
    ("diff.ignoreSubmodules", "none"),
    ("diff.submodule", "log"),
    ("status.submoduleSummary", "true"),
];

/// Each query, with whether it reports `nest` as changed.
type Query = fn(&GitEngine, &World) -> bool;
const QUERIES: &[(&str, Query)] = &[
    ("uncommitted_files", |git, w| {
        let files = git.uncommitted_files(w.path()).unwrap();
        files.iter().any(|line| line == " M nest")
    }),
    ("is_clean", |git, w| !git.is_clean(w.path()).unwrap()),
    ("uncommitted_files_logged", |git, w| {
        let mut sink = RecordingMessageSink::new();
        let files = git.uncommitted_files_logged(w.path(), &mut sink).unwrap();
        files.iter().any(|line| line == " M nest")
    }),
    ("uncommitted_paths", |git, w| {
        let paths = ["a".to_string(), "nest".to_string()];
        let changed = git.uncommitted_paths(w.path(), &paths).unwrap();
        changed.contains("nest")
    }),
    ("diff_summary", |git, w| {
        let summary = git.diff_summary(w.path()).unwrap();
        summary.files.iter().any(|file| file.path == "nest")
    }),
    ("command_result", |git, w| {
        let result = git.command_result(w.path(), Some(&w.base)).unwrap();
        let result = result.expect("a Git checkout has a result");
        assert_eq!(result.changed_files_error, None);
        let listed = result.changed_files.iter().any(|file| file.path == "nest");
        assert_eq!(result.dirty, listed);
        listed
    }),
    ("fast_forward_worktree", |git, w| {
        let update = git.fast_forward_worktree(w.path(), "main", &w.base);
        update.unwrap() == WorktreeUpdate::Dirty
    }),
    ("inspect_unused_worktree", |git, w| {
        let changes = git.inspect_unused_worktree(w.path(), "main", Some(&w.base));
        let changes = changes.unwrap();
        assert!(changes.nested && !changes.head_moved);
        changes.dirty
    }),
    ("unpublished_work", |git, w| {
        let reason = git.unpublished_work(w.path()).unwrap().unwrap();
        reason == "it has uncommitted or untracked files"
    }),
    // Lists only unmerged paths.
    ("unmerged_paths_logged", |git, w| {
        let mut sink = RecordingMessageSink::new();
        !git.unmerged_paths_logged(w.path(), &mut sink)
            .unwrap()
            .is_empty()
    }),
];

#[test]
fn queries_neither_run_nor_report_anything_inside_a_nested_repository() {
    let sandbox = sandbox(
        "engine::nested_repositories::queries_neither_run_nor_report_anything_inside_a_nested_repository",
    );
    let w = World::new(&sandbox);
    w.edit_inside();
    let git = engine(&sandbox);
    let mut wrong = Vec::new();
    for configured in [false, true] {
        if configured {
            for (key, value) in INSIDE {
                w.top.git(&["config", key, value]);
            }
        }
        for (name, query) in QUERIES {
            let reported = query(&git, &w);
            if reported || w.filter_ran() {
                wrong.push(format!(
                    "{name} (configured: {configured}): reported {reported}, filter ran {}",
                    w.filter_ran()
                ));
            }
            let _ = std::fs::remove_file(&w.marker);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // Control: plain Git does run the filter here.
    w.top.git(&["status", "--porcelain"]);
    assert!(w.filter_ran());
    sandbox.finish();
}

/// The comparison of an orphaned directory with a commit stops at a submodule
/// that has files, also when its name is no UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn comparing_an_orphaned_directory_runs_nothing_inside_a_submodule() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = sandbox(
        "engine::nested_repositories::comparing_an_orphaned_directory_runs_nothing_inside_a_submodule",
    );
    let w = World::new(&sandbox);
    w.edit_inside();
    let odd = w.path().join(std::ffi::OsStr::from_bytes(b"nest\xff"));
    std::fs::rename(w.nest.path(), odd).unwrap();
    w.top.git(&["add", "-A"]);
    w.top.git(&["commit", "-q", "-m", "another name"]);
    let _ = std::fs::remove_file(&w.marker);
    let reason = engine(&sandbox)
        .work_beyond_commit(w.path(), &w.top.head(), w.path())
        .unwrap();
    assert!(!w.filter_ran());
    let reason = reason.expect("the edit in the submodule is work");
    assert!(reason.starts_with("it holds files of the submodule nest"));

    // Control: plain Git does run the filter here.
    w.top.git(&["status", "--porcelain"]);
    assert!(w.filter_ran());
    sandbox.finish();
}

/// Each way in which awman checks out a branch: `base` has the same submodule
/// commit, `moved` another one, and `new` does not exist yet.
type Checkout = fn(&GitEngine, &Path) -> Result<(), EngineError>;
const CHECKOUTS: &[(&str, Checkout)] = &[
    ("existing branch", |git, dir| {
        git.checkout_or_create_branch(dir, "base").map(|_| ())
    }),
    ("new branch", |git, dir| {
        git.checkout_or_create_branch(dir, "new").map(|_| ())
    }),
    ("existing branch, logged", |git, dir| {
        git.checkout_or_create_branch_logged(dir, "moved", &mut RecordingMessageSink::new())
            .map(|_| ())
    }),
    ("new branch, logged", |git, dir| {
        git.checkout_or_create_branch_logged(dir, "new", &mut RecordingMessageSink::new())
            .map(|_| ())
    }),
    ("remote branch, same commit", |git, dir| {
        git.checkout_remote_branch_logged(dir, "base", &mut RecordingMessageSink::new())
            .map(|_| ())
    }),
    ("remote branch, other commit", |git, dir| {
        git.checkout_remote_branch_logged(dir, "moved", &mut RecordingMessageSink::new())
            .map(|_| ())
    }),
    ("start point", |git, dir| {
        git.create_branch_from_logged(dir, "new", "base", &mut RecordingMessageSink::new())
    }),
];

/// Git ends a checkout with a list of the local changes, and starts another
/// Git in each submodule for it, unless it is told to be quiet.
#[test]
fn a_checkout_starts_nothing_inside_a_nested_repository() {
    let sandbox = sandbox(
        "engine::nested_repositories::a_checkout_starts_nothing_inside_a_nested_repository",
    );
    let w = World::new(&sandbox);
    w.top.create_branch("base");
    w.top.create_branch("moved").checkout("moved");
    w.nest
        .git(&["commit", "-q", "--allow-empty", "-m", "moved on"]);
    w.top.git(&["commit", "-q", "-a", "-m", "move nest"]);
    w.top.checkout("main");
    // Git only looks for edits in a submodule at the recorded commit.
    w.nest.git(&["reset", "-q", "--hard", "HEAD~1"]);
    for name in ["base", "moved"] {
        let remote = format!("refs/remotes/origin/{name}");
        w.top.git(&["update-ref", &remote, name]);
    }
    w.edit_inside();
    w.top.write("a", "local\n");
    RepoBuilder::at(&sandbox, w.path().join("untracked"))
        .file("f", "f")
        .init();

    let git = engine(&sandbox);
    let back = || {
        let args = ["-c", "submodule.recurse=false", "checkout", "-q", "main"];
        w.top.git(&args);
    };
    let mut wrong = Vec::new();
    for configured in [false, true] {
        if configured {
            for (key, value) in INSIDE {
                w.top.git(&["config", key, value]);
            }
        }
        for (name, checkout) in CHECKOUTS {
            back();
            let _ = std::fs::remove_file(&w.marker);
            checkout(&git, w.path()).unwrap();
            assert_ne!(w.top.git(&["branch", "--show-current"]), "main", "{name}");
            if w.filter_ran() {
                wrong.push(format!("{name} (configured: {configured})"));
            }
            assert_eq!(std::fs::read(w.path().join("a")).unwrap(), b"local\n");
            assert_eq!(std::fs::read(w.nest.path().join("f")).unwrap(), b"bbbb");
            back();
            if !w.top.git(&["branch", "--list", "new"]).is_empty() {
                w.top.git(&["branch", "-D", "new"]);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // Control: a checkout that isn't quiet does run the filter here.
    let _ = std::fs::remove_file(&w.marker);
    w.top
        .git(&["-c", "submodule.recurse=false", "checkout", "base"]);
    assert!(w.filter_ran());
    sandbox.finish();
}

#[test]
fn a_submodule_at_another_commit_is_still_reported() {
    let sandbox =
        sandbox("engine::nested_repositories::a_submodule_at_another_commit_is_still_reported");
    let w = World::new(&sandbox);
    w.nest
        .git(&["commit", "-q", "--allow-empty", "-m", "moved on"]);
    let _ = std::fs::remove_file(&w.marker);
    let git = engine(&sandbox);
    for (name, query) in QUERIES {
        assert_eq!(query(&git, &w), *name != "unmerged_paths_logged", "{name}");
        assert!(!w.filter_ran(), "{name}");
    }
    sandbox.finish();
}

#[test]
fn populated_submodules_and_untracked_repositories_are_found() {
    let sandbox = sandbox(
        "engine::nested_repositories::populated_submodules_and_untracked_repositories_are_found",
    );
    let w = World::new(&sandbox);
    let git = engine(&sandbox);
    let found = |root: &Path| git.nested_repositories(root).unwrap();
    assert_eq!(found(w.path()).paths(), ["nest"]);

    // A new worktree has only the empty directory of the submodule.
    let linked = w.top.worktree("linked", "linked");
    assert!(linked.join("nest").is_dir());
    assert!(found(&linked).is_empty());
    let empty = RepoBuilder::new(&sandbox, "plain").file("a", "a").init();
    empty.write("sub/untracked", "x");
    assert!(found(empty.path()).is_empty());

    let other = |relative: &str| {
        RepoBuilder::at(&sandbox, w.path().join(relative))
            .file("f", "f")
            .init();
    };
    other("deep/other");
    other("ignored");
    w.top.write(".gitignore", "/ignored\n");
    let nested = found(w.path());
    assert_eq!(nested.paths(), ["deep/other", "nest"]);

    let mut sink = RecordingMessageSink::new();
    nested.report(&mut sink);
    assert_eq!(sink.queued().len(), 2);
    let warning = &sink.queued()[1];
    assert_eq!(warning.level, MessageLevel::Warning);
    assert!(warning
        .text
        .starts_with("nest: awman did not check inside this submodule/nested repository"));
    assert!(!w.filter_ran());

    #[cfg(unix)]
    {
        // The work tree may be reached through a link, a submodule may not.
        let link = sandbox.work().join("link");
        std::os::unix::fs::symlink(w.path(), &link).unwrap();
        assert_eq!(found(&link).paths(), ["deep/other", "nest"]);
        std::fs::rename(w.nest.path(), sandbox.work().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(sandbox.work().join("elsewhere"), w.nest.path()).unwrap();
        assert_eq!(found(w.path()).paths(), ["deep/other"]);
        other("line\nbreak");
        assert!(found(w.path()).paths().contains(&"line\\nbreak".into()));
    }
    sandbox.finish();
}

#[test]
fn many_nested_repositories_are_summarized() {
    let sandbox = sandbox("engine::nested_repositories::many_nested_repositories_are_summarized");
    let top = RepoBuilder::new(&sandbox, "top").file("a", "a").init();
    for i in 0..12 {
        RepoBuilder::at(&sandbox, top.path().join(format!("n{i:02}")))
            .file("f", "f")
            .init();
    }
    let nested = engine(&sandbox).nested_repositories(top.path()).unwrap();
    assert_eq!(nested.paths().len(), 12);
    let notices = nested.notices();
    assert_eq!(notices.len(), 11);
    assert!(notices[10].starts_with("2 more "), "{}", notices[10]);
    assert!(nested.summary().ends_with("n09 and 2 more"));
    sandbox.finish();
}

#[test]
fn stash_is_refused_with_a_nested_repository_and_unchanged_without() {
    let sandbox = sandbox(
        "engine::nested_repositories::stash_is_refused_with_a_nested_repository_and_unchanged_without",
    );
    let w = World::new(&sandbox);
    w.edit_inside();
    w.top.write("a", "edited\n");
    let git = engine(&sandbox);
    let mut sink = RecordingMessageSink::new();

    let error = git.stash_push_logged(w.path(), "m", &mut sink).unwrap_err();
    assert!(!w.filter_ran());
    let error = error.to_string();
    assert!(error.contains("nothing was stashed"), "{error}");
    assert!(error.contains("(nest)"), "{error}");
    assert_eq!(std::fs::read(w.path().join("a")).unwrap(), b"edited\n");
    assert_eq!(w.top.git(&["stash", "list"]), "");

    let plain = RepoBuilder::new(&sandbox, "plain").file("a", "a\n").init();
    plain.write("a", "edited\n").write("new", "new\n");
    git.stash_push_logged(plain.path(), "kept", &mut sink)
        .unwrap();
    assert!(plain.git(&["stash", "list"]).ends_with("kept"));
    assert_eq!(std::fs::read(plain.path().join("a")).unwrap(), b"a\n");
    assert!(!plain.path().join("new").exists());
    sandbox.finish();
}

/// `main` checked out and a branch `side` that changes `a`.
fn mergeable<'a>(sandbox: &'a TestSandbox, name: &str) -> Repo<'a> {
    let repo = RepoBuilder::new(sandbox, name).file("a", "a\n").init();
    repo.create_branch("side").checkout("side");
    repo.write("a", "side\n").commit("side");
    repo.checkout("main");
    repo
}

#[test]
fn a_merge_that_asks_for_a_signature_check_is_left_to_the_user() {
    let sandbox = sandbox(
        "engine::nested_repositories::a_merge_that_asks_for_a_signature_check_is_left_to_the_user",
    );
    let repo = mergeable(&sandbox, "repo");
    let bare = repo.bare_remote("origin");
    assert!(bare.exists());
    let git = engine(&sandbox);
    let identity = git.commit_identity(repo.path()).unwrap();
    let side = repo.git(&["rev-parse", "side"]);
    let head = repo.head();
    let merges = |expect: &str| {
        let mut sink = RecordingMessageSink::new();
        let results: Vec<Result<(), EngineError>> = vec![
            git.merge_branch(repo.path(), "side", repo.path()),
            git.merge_branch_logged(repo.path(), "side", repo.path(), true, &mut sink),
            git.merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink),
            git.merge_ref_logged(repo.path(), "side", &identity, &mut sink)
                .map(|_| ()),
            git.fast_forward_worktree(repo.path(), "main", &side)
                .map(|_| ()),
        ];
        for (index, result) in results.into_iter().enumerate() {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expect), "{index}: {error}");
            assert!(error.contains("nothing was merged"), "{index}: {error}");
        }
        assert_eq!(repo.head(), head);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
    };
    // Git reads any of its spellings of a true value.
    repo.git(&["config", "merge.verifySignatures", "yes"]);
    merges("merge.verifySignatures");
    repo.git(&["config", "merge.verifySignatures", "false"]);
    repo.git(&[
        "config",
        "branch.main.mergeOptions",
        "--no-ff '--verify-signatures'",
    ]);
    merges("branch.main.mergeOptions");

    repo.git(&["config", "--unset", "branch.main.mergeOptions"]);
    git.fast_forward_worktree(repo.path(), "main", &side)
        .unwrap();
    assert_eq!(repo.head(), side);
    sandbox.finish();
}

#[test]
fn merges_do_not_stash_local_changes_by_themselves() {
    let sandbox =
        sandbox("engine::nested_repositories::merges_do_not_stash_local_changes_by_themselves");
    let git = engine(&sandbox);
    for squash in [true, false] {
        for (key, value) in [
            ("merge.autoStash", "true"),
            ("branch.main.mergeOptions", "--autostash"),
        ] {
            let repo = mergeable(&sandbox, &format!("{key}-{squash}"));
            repo.git(&["config", key, value]);
            repo.write("a", "local\n");
            let mut sink = RecordingMessageSink::new();
            let result =
                git.merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink);
            assert!(
                matches!(result, Err(EngineError::MergeFailed(_))),
                "{key} {squash}: {result:?}"
            );
            assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"local\n");
            assert_eq!(repo.git(&["stash", "list"]), "");
        }
    }
    sandbox.finish();
}
