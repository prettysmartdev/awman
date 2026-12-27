//! `engine::sparse_commits`: commits in a sparse checkout leave out what
//! `git add` leaves out, and name it.

use super::leftovers::{base, sandbox, show, warnings};
use super::live_commits::{commit_in, engine, flags, git, sink};
use awman_test_support::fixtures::Repo;
use awman_test_support::TestSandbox;

const WARNING: &str = "not in this commit, because they are outside the sparse checkout";

/// `in/` is in the sparse checkout, but not `in/skip/` nor `out/`.
fn sparse<'a>(sandbox: &'a TestSandbox, cone: bool) -> Repo<'a> {
    let repo = base(sandbox);
    repo.write("in/deep/f", "f")
        .write("in/skip/f", "f")
        .write("out/f", "f")
        .write("out/g", "g");
    repo.commit("directories");
    match cone {
        true => repo.git(&["sparse-checkout", "set", "--cone", "in/deep"]),
        false => repo.git(&[
            "sparse-checkout",
            "set",
            "--no-cone",
            "/*",
            "!/out/",
            "!/in/skip/",
        ]),
    };
    assert!(!repo.path().join("out").exists());
    assert!(!repo.path().join("in/skip").exists());
    repo
}

/// The same changes are committed as with `git add -A` and `git commit`.
#[test]
fn only_changes_inside_are_committed_and_the_others_are_named() {
    let sandbox = sandbox(
        "engine::sparse_commits::only_changes_inside_are_committed_and_the_others_are_named",
    );
    // Windows has no names with a line break.
    let (odd, odd_named) = match cfg!(windows) {
        true => ("other/a break", "other/a break"),
        false => ("other/line\nbreak", "other/line\\nbreak"),
    };
    for cone in [true, false] {
        let repo = &sparse(&sandbox, cone);
        repo.write("in/deep/f", "edited")
            .write("in/deep/new", "new")
            .write("in/new", "new")
            .write("a.txt", "edited")
            .write("new", "new")
            // Tracked, and there all the same: changed, and unchanged.
            .write("out/f", "present")
            .write("out/g", "g")
            .write("out/new", "new")
            .write("in/skip/new", "new")
            .write(odd, "new");
        // What Git would add, tried in a copy of the index.
        let copy = sandbox.root().join(format!("index-{cone}"));
        std::fs::copy(repo.path().join(".git/index"), &copy).unwrap();
        let with_copy = |args: &[&str]| {
            sandbox
                .command("git")
                .args(args)
                .env("GIT_INDEX_FILE", &copy)
                .current_dir(repo.path())
                .run()
        };
        with_copy(&["add", "-A"]);
        let expected = with_copy(&["diff", "--cached", "--name-only"]).stdout_text();
        let before = repo.head();
        let status = repo.git(&["status", "--porcelain"]);

        let found = commit_in(&sandbox, repo.path()).unwrap();
        let committed = repo.git(&["diff", "--name-only", &before, "HEAD"]);
        assert_eq!(committed, expected.trim(), "cone: {cone}");
        assert!(committed.contains("in/deep/new") && !committed.contains("out"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(WARNING), "{found:?}");
        let named: Vec<_> = found[0].rsplit("): ").next().unwrap().split(", ").collect();
        let mut wanted = vec!["in/skip/new", "out/f", "out/new"];
        // Older Git versions hide such a file, and then awman does, too.
        wanted.retain(|path| *path != "out/f" || status.contains(path));
        // `other/` is a new directory: without a cone, `/*` covers it.
        if cone {
            wanted.insert(1, odd_named);
        }
        let mut sorted = named.clone();
        sorted.sort();
        assert_eq!(sorted, wanted, "cone: {cone}");

        // What isn't there keeps its mark, and nothing was deleted.
        assert!(flags(repo).contains(&"S in/skip/f".to_owned()));
        assert_eq!(show(&sandbox, repo, "out/f"), "f");
        let on_disk = std::fs::read_to_string(repo.path().join("out/f")).unwrap();
        assert_eq!(on_disk, "present");

        // Nothing but these is left: no commit, and no error.
        let head = repo.head();
        assert_eq!(commit_in(&sandbox, repo.path()).unwrap().len(), 1);
        assert_eq!(repo.head(), head);

        // With the area extended, they are ordinary files.
        repo.git(&["sparse-checkout", "disable"]);
        let found = commit_in(&sandbox, repo.path()).unwrap();
        assert_eq!(found, Vec::<String>::new());
        assert_eq!(show(&sandbox, repo, "out/f"), "present");
        assert_eq!(show(&sandbox, repo, "in/skip/new"), "new");
        // The next round starts from an empty place.
        let done = sandbox.root().join(format!("done-{cone}"));
        std::fs::rename(repo.path(), done).unwrap();
    }
    sandbox.finish();
}

#[test]
fn a_long_list_is_shortened_and_unchanged_files_are_not_in_it() {
    let sandbox = sandbox(
        "engine::sparse_commits::a_long_list_is_shortened_and_unchanged_files_are_not_in_it",
    );
    let repo = sparse(&sandbox, true);
    repo.write("out/f", "f").write("in/deep/f", "edited");
    assert_eq!(
        commit_in(&sandbox, repo.path()).unwrap(),
        Vec::<String>::new()
    );
    for number in 10..23 {
        repo.write(&format!("out/new{number}"), "new");
    }
    let found = commit_in(&sandbox, repo.path()).unwrap();
    assert_eq!(found.len(), 1);
    assert!(
        found[0].ends_with("out/new18, out/new19 and 3 more"),
        "{found:?}"
    );
    sandbox.finish();
}

/// A linked worktree has a sparse checkout of its own.
#[test]
fn a_linked_worktree_and_single_paths_follow_the_same_rules() {
    let sandbox =
        sandbox("engine::sparse_commits::a_linked_worktree_and_single_paths_follow_the_same_rules");
    let repo = base(&sandbox);
    repo.write("in/f", "f").write("out/f", "f").commit("files");
    let linked = repo.worktree("linked", "linked");
    git(&sandbox, &linked, &["sparse-checkout", "set", "in"]);
    std::fs::create_dir(linked.join("out")).unwrap();
    for name in ["in/new", "out/new"] {
        std::fs::write(linked.join(name), "new").unwrap();
        std::fs::create_dir_all(repo.path().join(name).parent().unwrap()).unwrap();
        std::fs::write(repo.path().join(name), "new").unwrap();
    }
    let mut sink = sink();
    let paths = ["in/new", "out/new"].map(String::from);
    engine(&sandbox)
        .stage_paths_logged(&linked, &paths, &mut sink)
        .unwrap();
    let staged = git(&sandbox, &linked, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "in/new");
    let found = warnings(&sink);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].ends_with("): out/new"), "{found:?}");

    // The main checkout has none.
    assert_eq!(
        commit_in(&sandbox, repo.path()).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(show(&sandbox, &repo, "out/new"), "new");
    sandbox.finish();
}

/// As for `git add`: without patterns, everything belongs to the checkout, and
/// with an empty file, nothing.
#[test]
fn missing_and_empty_patterns_mean_what_they_mean_for_git() {
    let sandbox =
        sandbox("engine::sparse_commits::missing_and_empty_patterns_mean_what_they_mean_for_git");
    let repo = base(&sandbox);
    repo.git(&["config", "core.sparseCheckout", "true"]);
    repo.git(&["config", "core.sparseCheckoutCone", "false"]);
    let patterns = repo.path().join(".git/info/sparse-checkout");
    assert!(!patterns.exists());
    repo.write("new", "new");
    assert_eq!(
        commit_in(&sandbox, repo.path()).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(show(&sandbox, &repo, "new"), "new");
    repo.write("new", "newer")
        .write(".git/info/sparse-checkout", "");
    let found = commit_in(&sandbox, repo.path()).unwrap();
    assert!(found[0].ends_with("): new"), "{found:?}");
    assert_eq!(show(&sandbox, &repo, "new"), "new");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn git_is_asked_only_in_a_sparse_checkout_and_without_an_answer_all_stays_out() {
    let sandbox = sandbox(
        "engine::sparse_commits::git_is_asked_only_in_a_sparse_checkout_and_without_an_answer_all_stays_out",
    );
    let repo = base(&sandbox);
    repo.write("in/f", "f").write("out/f", "f").commit("files");
    let asked = sandbox.root().join("asked");
    // Also shows where Git runs: with a work tree that is empty.
    let cases = format!(
        "*' sparse-checkout '*) ls -A \"$GIT_WORK_TREE\" > '{}'; exit 1;;",
        asked.display()
    );
    let git_engine = super::live_commits::engine_with_git(&sandbox, &cases);
    repo.write("in/f", "edited").write("new", "new");
    git_engine
        .commit_all_logged(repo.path(), "work", &mut sink())
        .unwrap();
    assert!(!asked.exists());
    assert_eq!(show(&sandbox, &repo, "in/f"), "edited");

    repo.git(&["sparse-checkout", "set", "in"]);
    repo.write("in/f", "again").write("in/new", "new");
    let head = repo.head();
    let mut sink = sink();
    git_engine
        .commit_all_logged(repo.path(), "work", &mut sink)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&asked).unwrap(), "");
    assert_eq!(repo.head(), head);
    let found = warnings(&sink);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with(WARNING), "{found:?}");
    sandbox.finish();
}

/// Awman's question changes nothing in the repository.
#[test]
fn the_question_leaves_the_repository_as_it_is() {
    let sandbox = sandbox("engine::sparse_commits::the_question_leaves_the_repository_as_it_is");
    let repo = sparse(&sandbox, true);
    repo.write("out/new", "new").write("out/f", "f");
    let state = || {
        let objects = repo.git(&["count-objects", "-v"]);
        let read = |name: &str| std::fs::read(repo.path().join(".git").join(name)).unwrap();
        let config = std::fs::read(repo.path().join(".git/config.worktree")).ok();
        (
            objects,
            read("config"),
            read("info/sparse-checkout"),
            read("index"),
            config,
        )
    };
    let before = state();
    assert_eq!(commit_in(&sandbox, repo.path()).unwrap().len(), 1);
    assert!(state() == before);
    assert!(repo.path().join("out/new").exists());
    sandbox.finish();
}

/// Git reads a `.gitattributes` file that the sparse checkout leaves out from
/// the index. Compare with what `git add` stores, in a copy of the index.
#[test]
fn attributes_outside_the_sparse_checkout_still_apply() {
    let sandbox =
        sandbox("engine::sparse_commits::attributes_outside_the_sparse_checkout_still_apply");
    let paths = ["in/deep/f", "in/deep/new", "in/deep/more/f", "in/deep/raw"];
    // For each layout: patterns, `.gitattributes` files that are on disk, and
    // whether the line endings of `in/deep/f` are converted.
    let cone = ["--cone", "in/deep"];
    let layouts: [(&str, &[&str], &str); 3] = [
        // A cone always has the files of the directories on the way.
        ("cone", &cone, ".gitattributes in/.gitattributes"),
        (
            "no-cone",
            &["--no-cone", "/in/deep/", "!.gitattributes"],
            "",
        ),
        (
            "no-cone with one of them",
            &["--no-cone", "/in/deep/f", "/in/.gitattributes"],
            "in/.gitattributes",
        ),
    ];
    for (name, set, on_disk) in layouts {
        for changed_on_disk in [false, true] {
            if changed_on_disk && on_disk.is_empty() {
                continue;
            }
            let label = format!("{name}, {changed_on_disk}");
            let repo = &base(&sandbox);
            repo.write(".gitattributes", "* text=auto\n")
                .write("in/.gitattributes", "raw -text\n")
                .write("in/deep/.gitattributes", "*.none text\n")
                .write("in/deep/f", "f\n")
                .write("in/deep/more/f", "f\n")
                .write("in/deep/raw", "f\n")
                .write("out/f", "f\n");
            repo.commit("attributes");
            repo.git(&[&["sparse-checkout", "set"], set].concat());
            for path in on_disk.split_whitespace() {
                assert!(repo.path().join(path).is_file(), "{label}: {path}");
            }
            let present = repo.path().join(".gitattributes").exists();
            assert_eq!(present, on_disk.starts_with(".git"), "{label}");
            if changed_on_disk {
                // It decides, not the one in the index.
                repo.write("in/.gitattributes", "f -text\n");
            }
            for path in paths {
                repo.write(path, "one\r\ntwo\r\n");
            }
            let copy = sandbox.root().join("index");
            std::fs::copy(repo.path().join(".git/index"), &copy).unwrap();
            let with_copy = |args: &[&str]| {
                sandbox
                    .command("git")
                    .args(args)
                    .env("GIT_INDEX_FILE", &copy)
                    .current_dir(repo.path())
                    .run()
            };
            with_copy(&["add", "-A"]);
            let expected = with_copy(&["ls-files", "--stage"]).stdout_text();
            commit_in(&sandbox, repo.path()).unwrap();
            assert_eq!(
                repo.git(&["ls-files", "--stage"]),
                expected.trim(),
                "{label}"
            );
            let converted = show(&sandbox, repo, "in/deep/f") == "one\ntwo\n";
            assert_eq!(converted, !changed_on_disk, "{label}");
            assert_eq!(repo.git(&["ls-files", ".gitattributes"]), ".gitattributes");
            let done = sandbox.root().join(format!("done {label}"));
            std::fs::rename(repo.path(), done).unwrap();
        }
    }
    sandbox.finish();
}

/// In a partial clone, blobs outside the sparse checkout are missing. Git
/// writes a tree with such an entry all the same.
#[test]
fn a_partial_clone_with_a_sparse_checkout_is_committed() {
    let sandbox =
        sandbox("engine::sparse_commits::a_partial_clone_with_a_sparse_checkout_is_committed");
    let origin = base(&sandbox);
    origin.git(&["config", "uploadpack.allowFilter", "true"]);
    let clone = sandbox.work().join("clone");
    let url = format!("file://{}", origin.path().display());
    let path = clone.display().to_string();
    let args = [
        "clone",
        "-q",
        "--no-checkout",
        "--filter=blob:none",
        &url,
        &path,
    ];
    git(&sandbox, &sandbox.work(), &args);
    let set = ["sparse-checkout", "set", "--no-cone", "/*", "!/b.txt"];
    git(&sandbox, &clone, &set);
    git(&sandbox, &clone, &["checkout", "-q", "main"]);
    let missing = ["rev-list", "--objects", "--missing=print", "HEAD"];
    let missing = git(&sandbox, &clone, &missing);
    assert!(missing.lines().any(|line| line.starts_with('?')));

    std::fs::write(clone.join("a.txt"), "edited").unwrap();
    std::fs::write(clone.join("new"), "new").unwrap();
    assert_eq!(commit_in(&sandbox, &clone).unwrap(), Vec::<String>::new());
    let changed = ["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"];
    assert_eq!(git(&sandbox, &clone, &changed), "M\ta.txt\nA\tnew");
    sandbox.finish();
}
