//! `engine::merge`: awman computes merges without the work tree. The commit,
//! the index, the files and, after a conflict, the state of the merge are those
//! that `git merge` leaves.

#[cfg(unix)]
use super::live_commits::engine_with_git;
use super::live_commits::{engine, git, sink};
use super::nested_repositories::World;
use crate::support;
use awman::engine::error::{EngineError, MergeFailedDetail};
use awman::engine::git::{CommitIdentity, MergeRefOutcome, WorktreeUpdate};
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::process::{Exit, Output};
use awman_test_support::TestSandbox;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

/// Let more than a second pass, so that what is written next has another time.
///
/// hygiene-allow(H3): Git compares the times of files in whole seconds, and nobody can set the time of the last change of a file; no event says that a second is over.
fn next_second() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

/// Run Git with the same environment as the engine; it may fail.
fn try_git(sandbox: &TestSandbox, dir: &Path, args: &[&str]) -> Output {
    sandbox
        .command("git")
        .args(args)
        .current_dir(dir)
        .label("git merge comparison")
        .run()
}

/// The Git directory of a checkout, and the one it shares with the others.
fn git_dirs(dir: &Path) -> (PathBuf, PathBuf) {
    let own = dir.join(".git");
    if own.is_dir() {
        return (own.clone(), own);
    }
    let link = std::fs::read_to_string(own).unwrap();
    let own = dir.join(link.strip_prefix("gitdir: ").unwrap().trim());
    let common = std::fs::read_to_string(own.join("commondir")).unwrap();
    let common = own.join(common.trim());
    (own, common)
}

/// Everything that a merge can change in a checkout.
fn state(sandbox: &TestSandbox, dir: &Path) -> State {
    fn files(root: &Path, dir: &Path, found: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            if name == ".git" {
                continue;
            }
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            let content = if metadata.is_symlink() {
                format!("-> {}", std::fs::read_link(&path).unwrap().display())
            } else if metadata.is_dir() {
                files(root, &path, found);
                "directory".into()
            } else {
                #[cfg(unix)]
                let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions());
                #[cfg(not(unix))]
                let mode = 0;
                let bytes = std::fs::read(&path).unwrap();
                format!("{mode:o} {:?}", String::from_utf8_lossy(&bytes))
            };
            found.insert(format!("file {name}"), content);
        }
    }
    let mut found = BTreeMap::new();
    files(dir, dir, &mut found);
    for (name, args) in [
        ("index", &["ls-files", "--stage", "-t"][..]),
        (
            "status",
            &["status", "--porcelain", "--ignore-submodules=dirty"],
        ),
        (
            "commit",
            &["log", "-1", "--format=%T %P|%an %ae|%cn %ce|%B|"],
        ),
    ] {
        found.insert(name.into(), git(sandbox, dir, args));
    }
    // Read here and not by Git, because each process takes long on Windows.
    let (git_dir, common_dir) = git_dirs(dir);
    let head = std::fs::read_to_string(git_dir.join("HEAD")).unwrap();
    let branch = head.strip_prefix("ref: ").unwrap_or("detached");
    found.insert("branch".into(), branch.trim().into());
    let subjects = |log: String| {
        let subjects = log
            .lines()
            .map(|line| line.split_once('\t').map_or("", |(_, text)| text));
        subjects.collect::<Vec<_>>().join("\n")
    };
    let log = std::fs::read_to_string(git_dir.join("logs/HEAD")).unwrap();
    found.insert("reflog".into(), subjects(log));
    if let Ok(log) = std::fs::read_to_string(common_dir.join("logs/refs/stash")) {
        found.insert("stash".into(), subjects(log));
    }
    for name in [
        "MERGE_HEAD",
        "MERGE_MODE",
        "MERGE_MSG",
        "MERGE_RR",
        "SQUASH_MSG",
        "ORIG_HEAD",
        "AUTO_MERGE",
        "index.lock",
    ] {
        if let Ok(content) = std::fs::read(git_dir.join(name)) {
            found.insert(
                format!("state {name}"),
                String::from_utf8_lossy(&content).into_owned(),
            );
        }
    }
    found
}

type State = BTreeMap<String, String>;

/// Where two states differ, one line for each difference.
fn differences(name: &str, expected: &State, found: &State) -> Vec<String> {
    let keys: BTreeSet<_> = expected.keys().chain(found.keys()).collect();
    keys.into_iter()
        .filter(|key| expected.get(*key) != found.get(*key))
        .map(|key| {
            let (expected, found) = (expected.get(key), found.get(key));
            format!("{name}: {key}: expected {expected:?}, found {found:?}")
        })
        .collect()
}

fn failure(error: EngineError) -> MergeFailedDetail {
    match error {
        EngineError::MergeFailed(detail) => *detail,
        other => panic!("expected MergeFailed, got {other:?}"),
    }
}

/// Commits with changes on `side` and on `main`, from the same start.
fn diverged(repo: &Repo, side: impl Fn(&Repo), main: impl Fn(&Repo)) {
    repo.create_branch("side").checkout("side");
    side(repo);
    repo.commit("on side");
    repo.checkout("main");
    main(repo);
    repo.commit("on main");
}

fn remove(repo: &Repo, name: &str) {
    std::fs::remove_file(repo.path().join(name)).unwrap();
}

fn rename(repo: &Repo, from: &str, to: &str) {
    let to = repo.path().join(to);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(repo.path().join(from), to).unwrap();
}

/// `n` lines with some of them replaced.
fn lines(n: usize, replaced: &[(usize, &str)]) -> String {
    (1..=n)
        .map(|line| {
            let new = replaced.iter().find(|(at, _)| *at == line);
            new.map_or(format!("line {line}\n"), |(_, text)| format!("{text}\n"))
        })
        .collect()
}

fn gitlink(repo: &Repo, commit: &str) {
    let entry = format!("160000,{commit},sub");
    repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
    repo.git(&["commit", "-q", "-m", "submodule"]);
}

/// `side` moves the files of `d` to two directories, and `main` adds one to
/// `d`. That is a conflict in which every path has a result.
fn split_directory(repo: &Repo) {
    for name in ["1", "2", "3", "4"] {
        repo.write(&format!("d/{name}"), format!("{name}\n").repeat(20));
    }
    repo.commit("a directory");
    diverged(
        repo,
        |r| {
            for (name, to) in [("1", "a"), ("2", "a"), ("3", "b"), ("4", "b")] {
                rename(r, &format!("d/{name}"), &format!("{to}/{name}"));
            }
        },
        |r| {
            r.write("d/new", "new\n");
        },
    );
}

type Build = fn(&Repo);
/// Each builds `side` and leaves `main` checked out, with local changes if any.
type Cases = [(&'static str, Build)];

/// Changed, added and deleted files.
const CHANGES: &Cases = &[
    ("different files", |r| {
        diverged(
            r,
            |r| {
                r.write("s", "s").write("deep/er/s", "s");
            },
            |r| {
                r.write("m", "m");
            },
        )
    }),
    ("the same file", |r| {
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(3, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(25, "main")]));
            },
        )
    }),
    ("conflicting lines", |r| {
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(9, "side")])).write("s", "s");
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")])).write("m", "m");
            },
        )
    }),
    ("the same change", |r| {
        let change = |r: &Repo| {
            r.write("f", lines(30, &[(9, "same")]));
        };
        diverged(r, change, change)
    }),
    ("added twice", |r| {
        diverged(
            r,
            |r| {
                r.write("dir/new", "side\n");
            },
            |r| {
                r.write("dir/new", "main\n");
            },
        )
    }),
    ("deleted here", |r| {
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(9, "side")]));
            },
            |r| remove(r, "f"),
        )
    }),
    ("deleted there", |r| {
        diverged(
            r,
            |r| remove(r, "f"),
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        )
    }),
    ("deleted there without a conflict", |r| {
        diverged(
            r,
            |r| remove(r, "dir/a"),
            |r| {
                r.write("m", "m");
            },
        )
    }),
];

/// Renamed files and directories.
const RENAMES: &Cases = &[
    ("renamed and changed", |r| {
        diverged(
            r,
            |r| rename(r, "f", "moved/f"),
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        )
    }),
    ("renamed with a conflict", |r| {
        diverged(
            r,
            |r| {
                rename(r, "f", "moved/f");
                r.write("moved/f", lines(30, &[(9, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        )
    }),
    ("renamed twice", |r| {
        diverged(r, |r| rename(r, "f", "s"), |r| rename(r, "f", "m"))
    }),
    ("renamed and deleted", |r| {
        diverged(r, |r| rename(r, "f", "s"), |r| remove(r, "f"))
    }),
    ("two files renamed to one", |r| {
        diverged(r, |r| rename(r, "f", "one"), |r| rename(r, "dir/a", "one"))
    }),
    ("renamed directory", |r| {
        diverged(
            r,
            |r| {
                rename(r, "dir/a", "other/a");
                rename(r, "dir/b", "other/b");
            },
            |r| {
                r.write("dir/new", "new");
            },
        )
    }),
    ("split directory", split_directory),
];

/// Other kinds of entries, and names that need care.
const KINDS: &Cases = &[
    ("binary", |r| {
        diverged(
            r,
            |r| {
                r.write("bin", b"\0side");
            },
            |r| {
                r.write("bin", b"\0main");
            },
        )
    }),
    ("a file here and a directory there", |r| {
        diverged(
            r,
            |r| {
                r.write("d/x", "side");
            },
            |r| {
                r.write("d", "main");
            },
        )
    }),
    ("a directory here and a file there", |r| {
        diverged(
            r,
            |r| {
                r.write("d", "side");
            },
            |r| {
                r.write("d/x", "main");
            },
        )
    }),
    ("a file becomes a directory", |r| {
        diverged(
            r,
            |r| {
                remove(r, "f");
                r.write("f/x", "side");
            },
            |r| {
                r.write("m", "m");
            },
        )
    }),
    ("odd names", |r| {
        // Windows has no names with a quotation mark.
        let quoted = if cfg!(windows) {
            "a 'b' c"
        } else {
            "a \"b\" c"
        };
        diverged(
            r,
            |r| {
                r.write(quoted, "side").write("ü ✓", "side");
            },
            |r| {
                r.write(quoted, "main").write("ü ✓", "main");
            },
        )
    }),
    #[cfg(unix)]
    ("modes and links", |r| {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mode = |r: &Repo, name: &str| {
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(r.path().join(name), mode).unwrap();
        };
        symlink("dir/a", r.path().join("link")).unwrap();
        r.commit("a link");
        diverged(
            r,
            |r| {
                mode(r, "f");
                r.write("run", "#!/bin/sh\n");
                mode(r, "run");
                symlink("nowhere", r.path().join("new link")).unwrap();
                remove(r, "link");
                symlink("dir/b", r.path().join("link")).unwrap();
                remove(r, "dir/b");
                symlink("a", r.path().join("dir/b")).unwrap();
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        )
    }),
    #[cfg(unix)]
    ("conflicting links", |r| {
        use std::os::unix::fs::symlink;
        diverged(
            r,
            |r| symlink("side", r.path().join("link")).unwrap(),
            |r| symlink("main", r.path().join("link")).unwrap(),
        )
    }),
];

/// How the two commits are related, and what `HEAD` is.
const HISTORIES: &Cases = &[
    ("criss-cross", |r| {
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(3, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(25, "main")]));
            },
        );
        r.git(&["branch", "old"]);
        r.git(&["merge", "-q", "--no-edit", "side"]);
        r.checkout("side");
        r.git(&["merge", "-q", "--no-edit", "old"]);
        r.write("f", lines(30, &[(3, "side"), (25, "main"), (9, "side")]));
        r.commit("side again");
        r.checkout("main");
        r.write("f", lines(30, &[(3, "side"), (25, "main"), (9, "main")]));
        r.commit("main again");
    }),
    ("unrelated histories", |r| {
        r.git(&["checkout", "-q", "--orphan", "side"]);
        r.write("s", "s").commit("another start");
        r.checkout("main");
    }),
    ("fast-forward", |r| {
        r.create_branch("side").checkout("side");
        r.write("f", "side").write("s", "s");
        remove(r, "dir/a");
        r.commit("on side");
        r.checkout("main");
    }),
    ("nothing new", |r| {
        r.create_branch("side");
        r.write("m", "m").commit("on main");
    }),
    ("detached HEAD", |r| {
        diverged(
            r,
            |r| {
                r.write("s", "side\n");
            },
            |r| {
                r.write("m", "main\n");
            },
        );
        r.git(&["checkout", "-q", "--detach"]);
    }),
    ("merge.ff off", |r| {
        r.create_branch("side").checkout("side");
        r.write("s", "s").commit("on side");
        r.checkout("main");
        r.git(&["config", "merge.ff", "false"]);
    }),
];

/// Attributes and settings of the repository.
const SETTINGS: &Cases = &[
    ("attributes", |r| {
        r.write(".gitattributes", "*.union merge=union\n*.crlf eol=crlf\n")
            .write("in/.gitattributes", "f conflict-marker-size=12\n")
            .write("in/f", "x\n")
            .write("a.union", "x\n")
            .write("b.bin", "x\n")
            .write("c.crlf", "x\r\n")
            .commit("attributes");
        diverged(
            r,
            |r| {
                r.write("in/f", "side\n")
                    .write("a.union", "x\nside\n")
                    .write("c.crlf", "x\r\nside\r\n")
                    .write("new.crlf", "new\r\n");
            },
            |r| {
                r.write("in/f", "main\n")
                    .write("a.union", "x\nmain\n")
                    .write("m", "m");
            },
        )
    }),
    ("a merge driver that awman switches off", |r| {
        // What awman sets for every driver that the configuration has.
        r.git(&["config", "merge.custom.driver", "false"]);
        r.write(".gitattributes", "f merge=custom\n")
            .commit("attributes");
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(3, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(25, "main")]));
            },
        )
    }),
    ("line endings of the configuration", |r| {
        r.git(&["config", "core.autocrlf", "true"]);
        r.git(&["config", "merge.renormalize", "true"]);
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(3, "side")]))
                    .write("s", "a\r\nb\r\n");
            },
            |r| {
                r.write("f", lines(30, &[(25, "main")]));
            },
        )
    }),
    ("conflict style", |r| {
        r.git(&["config", "merge.conflictStyle", "diff3"]);
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(9, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        )
    }),
    ("message settings", |r| {
        r.git(&["config", "core.commentChar", ";"]);
        r.git(&["config", "commit.cleanup", "scissors"]);
        diverged(
            r,
            |r| {
                r.write("f", "side\n");
            },
            |r| {
                r.write("f", "main\n");
            },
        )
    }),
    ("a log in the message", |r| {
        r.git(&["config", "merge.log", "true"]);
        diverged(
            r,
            |r| {
                r.write("s", "side\n");
            },
            |r| {
                r.write("m", "main\n");
            },
        )
    }),
    ("recorded resolutions", |r| {
        r.git(&["config", "rerere.enabled", "true"]);
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(9, "side")]));
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        );
    }),
];

/// Checkouts that differ from their commit, and submodules.
const CHECKOUTS: &Cases = &[
    ("submodule moved there", |r| {
        gitlink(r, &r.head());
        let other = r.git(&["rev-parse", "HEAD"]);
        r.create_branch("side").checkout("side");
        gitlink(r, &other);
        r.checkout("main");
        r.write("m", "m");
        r.git(&["add", "m"]);
        r.git(&["commit", "-q", "-m", "on main"]);
    }),
    ("submodule moved twice", |r| {
        gitlink(r, &r.head());
        r.create_branch("side").checkout("side");
        gitlink(r, &r.head());
        r.checkout("main");
        r.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
        gitlink(r, &r.head());
    }),
    ("outside a sparse checkout", |r| {
        diverged(
            r,
            |r| {
                r.write("dir/a", "side\n").write("dir/b", "side\n");
                r.write("s", "s");
            },
            |r| {
                r.write("dir/a", "main\n");
            },
        );
        r.git(&["sparse-checkout", "set", "--no-cone", "/*", "!/dir/"]);
        assert!(!r.path().join("dir").exists());
    }),
    ("unrelated local changes", |r| {
        diverged(
            r,
            |r| {
                r.write("f", lines(30, &[(9, "side")])).write("s", "s");
            },
            |r| {
                r.write("f", lines(30, &[(9, "main")]));
            },
        );
        r.write("dir/a", "local\n").write("untracked", "local\n");
        remove(r, "dir/b");
    }),
];

fn start<'a>(sandbox: &'a TestSandbox, path: PathBuf) -> Repo<'a> {
    RepoBuilder::at(sandbox, path)
        .file("f", lines(30, &[]))
        .file("dir/a", lines(5, &[]))
        .file("dir/b", "b\n")
        .init()
}

fn squash_by_git(sandbox: &TestSandbox, dir: &Path) -> Output {
    let merged = try_git(sandbox, dir, &["merge", "--squash", "side"]);
    let staged = !try_git(sandbox, dir, &["diff", "--cached", "--quiet"])
        .exit
        .success();
    if merged.exit.success() && staged {
        return try_git(sandbox, dir, &["commit", "-m", "Implement side"]);
    }
    merged
}

/// Merge with Git and with awman in two identical repositories, and compare.
/// Each conflict is then resolved and concluded, and aborted in a copy.
///
/// One case takes about a hundred Git processes, so a test has only some.
fn compare_with_git(sandbox: &TestSandbox, cases: &Cases, squash: bool, least_conflicts: usize) {
    let engine = engine(sandbox);
    let base = start(sandbox, sandbox.work().join("base"));
    let (mut conflicts, mut wrong) = (0, Vec::new());
    for (number, (name, build)) in cases.iter().enumerate() {
        if squash && *name == "merge.ff off" {
            // `git merge` refuses the two together.
            continue;
        }
        let dir = |who: &str| sandbox.work().join(format!("{number}-{who}/repo"));
        let found = base.copy_to(dir("awman"));
        build(&found);
        let expected = found.copy_to(dir("git"));
        let before = state(sandbox, found.path());

        let args = ["merge", "--no-edit", "-m", "Merge side", "side"];
        let by_git = match squash {
            true => squash_by_git(sandbox, expected.path()),
            false => try_git(sandbox, expected.path(), &args),
        };
        let mut sink = sink();
        let worktree = Path::new("worktree");
        let result = engine.merge_branch_logged(found.path(), "side", worktree, squash, &mut sink);
        assert_eq!(result.is_ok(), by_git.exit.success(), "{name}: {result:?}");
        let mut expected_state = state(sandbox, expected.path());
        let mut found_state = state(sandbox, found.path());
        if found_state["reflog"] == before["reflog"] && !found_state.contains_key("state MERGE_MSG")
        {
            // Nothing was merged. Git leaves the message of a squash merge
            // for whatever is committed next, and says where HEAD was.
            expected_state.retain(|key, _| !key.starts_with("state "));
            found_state.retain(|key, _| key != "state ORIG_HEAD");
        }
        wrong.extend(differences(name, &expected_state, &found_state));

        let Err(error) = result else { continue };
        let detail = failure(error);
        let said = [by_git.stdout_text(), by_git.stderr_text()].concat();
        // Newer versions of Git add advice for `git merge`, as `hint:` lines.
        let sorted = |text: &str| {
            let lines = text.lines().filter(|line| !line.starts_with("hint:"));
            let mut lines: Vec<_> = lines.map(str::to_owned).collect();
            lines.sort();
            lines
        };
        if sorted(&detail.output) != sorted(&said) {
            wrong.push(format!("{name}: expected {said}, found {}", detail.output));
        }
        assert_eq!(Exit::Code(detail.exit_code), by_git.exit, "{name}");
        let unmerged = engine.unmerged_paths_logged(found.path(), &mut sink);
        let unmerged = unmerged.unwrap();
        if unmerged.is_empty() {
            continue;
        }
        conflicts += 1;
        if !squash {
            assert!(engine.merge_in_progress(found.path()));
            let aborted = found.copy_to(dir("aborted"));
            aborted.git(&["merge", "--abort"]);
            let (mut before, mut after) = (before, state(sandbox, aborted.path()));
            // `git reset --merge` adds an entry to the reflog.
            for state in [&mut before, &mut after] {
                state.retain(|key, _| {
                    !["reflog", "state ORIG_HEAD", "state MERGE_RR"].contains(&key.as_str())
                });
            }
            if !name.starts_with("outside a sparse") {
                wrong.extend(differences(name, &before, &after));
            }
        }

        // Conclude it, in both repositories.
        for repo in [&expected, &found] {
            let mut args = vec!["--literal-pathspecs", "rm", "-q", "-f", "--cached"];
            args.push("--sparse");
            args.extend(unmerged.iter().map(String::as_str));
            repo.git(&args);
            repo.write("resolved", "resolved\n");
            repo.git(&["add", "--sparse", "resolved"]);
        }
        let args = match squash {
            true => &["commit", "-q", "-m", "Implement side"][..],
            false => &["commit", "-q", "--no-edit"],
        };
        try_git(sandbox, expected.path(), args).assert_success();
        let message = squash.then_some("Implement side");
        engine
            .commit_merge_logged(found.path(), message, &mut sink)
            .unwrap();
        let concluded = state(sandbox, found.path());
        let expected = state(sandbox, expected.path());
        wrong.extend(differences(name, &expected, &concluded));
        // `<tree> <parents>|…`
        let commit = concluded["commit"].split('|').next().unwrap();
        let parents = commit.split_whitespace().count() - 1;
        assert_eq!(parents, if squash { 1 } else { 2 }, "{name}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(
        conflicts >= least_conflicts,
        "only {conflicts} conflicts of {least_conflicts}"
    );
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_changes() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_changes");
    compare_with_git(&sandbox, CHANGES, false, 4);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_changes() {
    let sandbox = sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_changes");
    compare_with_git(&sandbox, CHANGES, true, 4);
    sandbox.finish();
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_renames() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_renames");
    compare_with_git(&sandbox, RENAMES, false, 5);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_renames() {
    let sandbox = sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_renames");
    compare_with_git(&sandbox, RENAMES, true, 5);
    sandbox.finish();
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_kinds() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_kinds");
    compare_with_git(&sandbox, KINDS, false, 3);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_kinds() {
    let sandbox = sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_kinds");
    compare_with_git(&sandbox, KINDS, true, 3);
    sandbox.finish();
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_histories() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_histories");
    compare_with_git(&sandbox, HISTORIES, false, 1);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_histories() {
    let sandbox =
        sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_histories");
    compare_with_git(&sandbox, HISTORIES, true, 1);
    sandbox.finish();
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_settings() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_settings");
    compare_with_git(&sandbox, SETTINGS, false, 5);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_settings() {
    let sandbox = sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_settings");
    compare_with_git(&sandbox, SETTINGS, true, 5);
    sandbox.finish();
}

#[test]
fn a_merge_gives_what_git_merge_gives_for_checkouts() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives_for_checkouts");
    compare_with_git(&sandbox, CHECKOUTS, false, 3);
    sandbox.finish();
}

#[test]
fn a_squash_merge_gives_what_git_merge_gives_for_checkouts() {
    let sandbox =
        sandbox("engine::merges::a_squash_merge_gives_what_git_merge_gives_for_checkouts");
    compare_with_git(&sandbox, CHECKOUTS, true, 3);
    sandbox.finish();
}

fn identity(sandbox: &TestSandbox, dir: &Path) -> CommitIdentity {
    engine(sandbox).commit_identity(dir).unwrap()
}

/// `side` as a remote-tracking branch, on another branch than `main`: then
/// Git's message also names the target.
fn remote_side(repo: &Repo) {
    repo.git(&["update-ref", "refs/remotes/origin/side", "side"]);
    repo.git(&["branch", "-D", "side"]);
}

/// Merge `side` as a remote-tracking branch into `branch`, with Git and with
/// awman, and compare.
fn compare_remote_with_git(sandbox: &TestSandbox, cases: &Cases, branch: &str) {
    let engine = engine(sandbox);
    let target = "refs/remotes/origin/side";
    let base = start(sandbox, sandbox.work().join("base"));
    let id = identity(sandbox, base.path());
    let mut wrong = Vec::new();
    for (number, (name, build)) in cases.iter().enumerate() {
        let dir = |who: &str| sandbox.work().join(format!("{number}-{who}/repo"));
        let found = base.copy_to(dir("awman"));
        build(&found);
        remote_side(&found);
        if branch != "main" {
            found.git(&["branch", "-m", branch]);
        }
        let expected = found.copy_to(dir("git"));
        let before = state(sandbox, found.path());
        let args = ["merge", "--no-ff", "--no-edit", target];
        let by_git = try_git(sandbox, expected.path(), &args);
        let result = engine.merge_ref_logged(found.path(), "side", &id, &mut sink());
        assert_eq!(result.is_ok(), by_git.exit.success(), "{name}: {result:?}");
        let mut found_state = state(sandbox, found.path());
        match result {
            Ok(outcome) => {
                let up_to_date = by_git.stdout_text().contains("Already up to date");
                let sha = found.head();
                assert_eq!(
                    outcome,
                    match up_to_date {
                        true => MergeRefOutcome::AlreadyUpToDate,
                        false => MergeRefOutcome::Merged { sha },
                    }
                );
                let mut expected = state(sandbox, expected.path());
                if up_to_date {
                    expected.remove("state ORIG_HEAD");
                }
                wrong.extend(differences(name, &expected, &found_state));
            }
            Err(error) => {
                let paths = try_git(
                    sandbox,
                    expected.path(),
                    &["diff", "--name-only", "--diff-filter=U", "-z"],
                );
                let text = paths.stdout_text();
                let mut paths: Vec<_> = text.split_terminator('\0').collect();
                paths.dedup();
                match error {
                    EngineError::MergeRefConflict {
                        conflicting_paths, ..
                    } => assert_eq!(conflicting_paths, paths, "{name}"),
                    EngineError::Git(error) => {
                        assert!(paths.is_empty(), "{name}: {error}")
                    }
                    other => panic!("{name}: {other:?}"),
                }
                // As if nothing had been tried.
                found_state.remove("state index.lock");
                wrong.extend(differences(name, &before, &found_state));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_changes() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_changes");
    compare_remote_with_git(&sandbox, CHANGES, "main");
    sandbox.finish();
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_renames() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_renames");
    compare_remote_with_git(&sandbox, RENAMES, "main");
    sandbox.finish();
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_kinds() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_kinds");
    compare_remote_with_git(&sandbox, KINDS, "main");
    sandbox.finish();
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_histories() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_histories");
    compare_remote_with_git(&sandbox, HISTORIES, "main");
    sandbox.finish();
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_settings() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_settings");
    compare_remote_with_git(&sandbox, SETTINGS, "main");
    sandbox.finish();
}

#[test]
fn a_remote_branch_is_merged_as_by_git_for_checkouts() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_as_by_git_for_checkouts");
    compare_remote_with_git(&sandbox, CHECKOUTS, "main");
    sandbox.finish();
}

#[test]
fn a_message_names_the_target_of_a_remote_branch_as_git_does() {
    let sandbox =
        sandbox("engine::merges::a_message_names_the_target_of_a_remote_branch_as_git_does");
    compare_remote_with_git(&sandbox, &CHANGES[..3], "work");
    sandbox.finish();
}

fn merge(sandbox: &TestSandbox, dir: &Path, squash: bool) -> Result<Vec<String>, EngineError> {
    let mut sink = sink();
    engine(sandbox).merge_branch_logged(dir, "side", dir, squash, &mut sink)?;
    Ok(sink.all().into_iter().map(|m| m.text).collect())
}

/// Two branches that changed different lines of `f`, so that a merge is no
/// fast-forward.
fn mergeable(repo: &Repo) {
    diverged(
        repo,
        |r| {
            r.write("f", lines(30, &[(3, "side")])).write("s", "s\n");
        },
        |r| {
            r.write("f", lines(30, &[(25, "main")]));
        },
    );
}

/// `side` is one commit ahead of `main`.
fn ahead(repo: &Repo) {
    repo.create_branch("side").checkout("side");
    repo.write("s", "s\n").write("f", "side\n");
    repo.commit("on side");
    repo.checkout("main");
}

/// A merge that is no fast-forward, in a target with a modified file and a
/// submodule whose own configuration names a program.
#[test]
fn a_merge_runs_nothing_inside_a_nested_repository() {
    let sandbox = sandbox("engine::merges::a_merge_runs_nothing_inside_a_nested_repository");
    let mut ran = Vec::new();
    for kind in ["squash", "merge commit", "remote branch"] {
        let w = World::at(&sandbox, &format!("{kind}/top"));
        diverged(
            &w.top,
            |r| {
                r.write("s", "s\n");
            },
            |r| {
                r.write("m", "m\n");
            },
        );
        w.top
            .git(&["update-ref", "refs/remotes/origin/side", "side"]);
        w.edit_inside();
        w.top.write("a", "local\n");
        w.forget();
        let dir = w.top.path();
        let result = match kind {
            "remote branch" => engine(&sandbox)
                .merge_ref_logged(dir, "side", &identity(&sandbox, dir), &mut sink())
                .map(|_| ()),
            _ => merge(&sandbox, dir, kind == "squash").map(|_| ()),
        };
        if w.filter_ran() {
            ran.push(kind);
        }
        result.unwrap();
        assert_eq!(std::fs::read(dir.join("s")).unwrap(), b"s\n", "{kind}");
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"local\n", "{kind}");
        assert_eq!(std::fs::read(dir.join("nest/f")).unwrap(), b"bbbb");

        // Control: the filter works with plain Git.
        w.forget();
        w.top.git(&["status", "--porcelain"]);
        assert!(w.filter_ran(), "{kind}");
    }
    assert!(ran.is_empty(), "the filter ran for: {ran:?}");
    sandbox.finish();
}

#[test]
fn a_submodule_that_moves_keeps_its_files_and_is_named() {
    let sandbox = sandbox("engine::merges::a_submodule_that_moves_keeps_its_files_and_is_named");
    for squash in [false, true] {
        let w = World::at(&sandbox, &format!("{squash}/top"));
        let moved = w.base.clone();
        w.top.create_branch("side");
        w.top.write("m", "m\n").commit("on main");
        w.top.git(&["checkout", "-q", "side"]);
        let entry = format!("160000,{moved},nest");
        w.top.git(&["update-index", "--cacheinfo", &entry]);
        w.top.git(&["commit", "-q", "-m", "move nest"]);
        w.top.git(&["checkout", "-q", "main"]);
        let checked_out = w.nest.head();
        w.edit_inside();
        w.forget();

        let said = merge(&sandbox, w.top.path(), squash).unwrap();
        assert!(!w.filter_ran());
        assert_eq!(w.top.git(&["rev-parse", "HEAD:nest"]), moved);
        assert_eq!(w.nest.head(), checked_out);
        assert_eq!(std::fs::read(w.nest.path().join("f")).unwrap(), b"bbbb");
        let notice = "nest: the merge records another commit for this submodule";
        assert_eq!(
            said.iter().filter(|text| text.starts_with(notice)).count(),
            1,
            "{said:?}"
        );
    }
    sandbox.finish();
}

/// `git merge` reads the commits of a checked-out submodule and takes the later
/// one if both sides moved it. awman doesn't look there: the user or the
/// merge-fix agent decides.
#[test]
fn a_submodule_that_both_sides_moved_is_a_conflict_also_when_checked_out() {
    let sandbox = sandbox(
        "engine::merges::a_submodule_that_both_sides_moved_is_a_conflict_also_when_checked_out",
    );
    let build = |who: &str| {
        let top = start(&sandbox, sandbox.work().join(who));
        let sub = RepoBuilder::at(&sandbox, top.path().join("sub"))
            .file("x", "1")
            .init();
        gitlink(&top, &sub.head());
        let second = sub.write("x", "2").commit("second");
        let third = sub.write("x", "3").commit("third");
        top.create_branch("side").checkout("side");
        gitlink(&top, &third);
        top.checkout("main");
        gitlink(&top, &second);
        (top, second, third)
    };
    let args = ["merge", "--no-edit", "side"];
    let (top, _, third) = build("git");
    try_git(&sandbox, top.path(), &args).assert_success();
    assert_eq!(top.git(&["rev-parse", "HEAD:sub"]), third);

    let (top, second, third) = build("awman");
    let error = failure(merge(&sandbox, top.path(), false).unwrap_err());
    assert!(
        error.output.contains("CONFLICT (submodule)"),
        "{}",
        error.output
    );
    let unmerged = top.git(&["ls-files", "-u", "--format=%(stage) %(objectname)"]);
    assert!(unmerged.contains(&format!("2 {second}\n3 {third}")));
    // What is checked out in the submodule is what gets recorded.
    let engine = engine(&sandbox);
    engine
        .stage_paths_logged(top.path(), &["sub".into()], &mut sink())
        .unwrap();
    engine
        .commit_merge_logged(top.path(), None, &mut sink())
        .unwrap();
    assert_eq!(top.git(&["rev-parse", "HEAD:sub"]), third);
    sandbox.finish();
}

/// What `git merge` would do with each of these is not what awman was asked.
fn compare_merge_options(sandbox: &TestSandbox, squash: bool, forward: bool) {
    let note = sandbox.root().join("note");
    std::fs::write(&note, "a file of the host\n").unwrap();
    let from_file = format!("-F {}", note.display().to_string().replace('\\', "/"));
    let base = start(sandbox, sandbox.work().join("base"));
    match forward {
        true => ahead(&base),
        false => mergeable(&base),
    }
    let expected = base.copy_to(sandbox.work().join("plain/repo"));
    merge(sandbox, expected.path(), squash).unwrap();
    let expected = state(sandbox, expected.path());
    assert!(expected.contains_key("file s"));
    let mut wrong = Vec::new();
    for (number, options) in [
        "--squash",
        "-s ours",
        "-X theirs",
        "--no-commit",
        "--no-ff",
        "--ff-only",
        "--allow-unrelated-histories",
        &from_file,
    ]
    .into_iter()
    .enumerate()
    {
        let found = base.copy_to(sandbox.work().join(format!("{number}/repo")));
        found.git(&["config", "branch.main.mergeOptions", options]);
        if let Err(error) = merge(sandbox, found.path(), squash) {
            wrong.push(format!("{options}: {error}"));
        }
        let found = state(sandbox, found.path());
        wrong.extend(differences(options, &expected, &found));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn merge_options_of_the_repository_do_not_change_a_merge() {
    let sandbox = sandbox("engine::merges::merge_options_of_the_repository_do_not_change_a_merge");
    compare_merge_options(&sandbox, false, false);
    sandbox.finish();
}

#[test]
fn merge_options_of_the_repository_do_not_change_a_fast_forward() {
    let sandbox =
        sandbox("engine::merges::merge_options_of_the_repository_do_not_change_a_fast_forward");
    compare_merge_options(&sandbox, false, true);
    sandbox.finish();
}

#[test]
fn merge_options_of_the_repository_do_not_change_a_squash_merge() {
    let sandbox =
        sandbox("engine::merges::merge_options_of_the_repository_do_not_change_a_squash_merge");
    compare_merge_options(&sandbox, true, false);
    sandbox.finish();
}

#[test]
fn merge_options_of_the_repository_do_not_change_a_squashed_fast_forward() {
    let sandbox = sandbox(
        "engine::merges::merge_options_of_the_repository_do_not_change_a_squashed_fast_forward",
    );
    compare_merge_options(&sandbox, true, true);
    sandbox.finish();
}

/// In one of the three ways that awman merges.
fn refuse_to_overwrite(sandbox: &TestSandbox, kind: &str) {
    type Obstacle = (&'static str, &'static [&'static str], fn(&Repo));
    let obstacles: &[Obstacle] = &[
        ("edited", &["f"], |r| {
            r.write("f", "local\n");
        }),
        ("untracked", &["s"], |r| {
            r.write("s", "local\n");
        }),
        ("both", &["f", "s"], |r| {
            r.write("f", "local\n").write("s", "local\n");
        }),
        ("a directory", &["s/local"], |r| {
            r.write("s/local", "local\n");
        }),
        ("staged", &["f"], |r| {
            r.write("f", "local\n").git(&["add", "f"]);
        }),
    ];
    for forward in [false, true] {
        let base = start(sandbox, sandbox.work().join(format!("{forward}")));
        match forward {
            true => ahead(&base),
            false => mergeable(&base),
        }
        for (number, (obstacle, named, block)) in obstacles.iter().enumerate() {
            let name = &format!("{obstacle}, forward: {forward}");
            let repo = base.copy_to(sandbox.work().join(format!("{forward}-{number}")));
            block(&repo);
            let before = state(sandbox, repo.path());
            let error = match merge_as(sandbox, repo.path(), kind).unwrap_err() {
                EngineError::MergeFailed(detail) => detail.output,
                other if kind == "remote" => other.to_string(),
                other => panic!("{name}: {other:?}"),
            };
            assert!(
                error.contains("would be overwritten by merge"),
                "{name}: {error}"
            );
            for path in *named {
                let line = format!("\t{path}");
                assert!(error.lines().any(|l| l == line), "{name}: {error}");
            }
            let wrong = differences(name, &before, &state(sandbox, repo.path()));
            assert!(wrong.is_empty(), "{wrong:#?}");
        }
    }
}

#[test]
fn a_merge_that_would_overwrite_something_changes_nothing() {
    let sandbox = sandbox("engine::merges::a_merge_that_would_overwrite_something_changes_nothing");
    refuse_to_overwrite(&sandbox, "merge");
    sandbox.finish();
}

#[test]
fn a_squash_merge_that_would_overwrite_something_changes_nothing() {
    let sandbox =
        sandbox("engine::merges::a_squash_merge_that_would_overwrite_something_changes_nothing");
    refuse_to_overwrite(&sandbox, "squash");
    sandbox.finish();
}

#[test]
fn a_remote_merge_that_would_overwrite_something_changes_nothing() {
    let sandbox =
        sandbox("engine::merges::a_remote_merge_that_would_overwrite_something_changes_nothing");
    refuse_to_overwrite(&sandbox, "remote");
    sandbox.finish();
}

#[test]
fn an_unfinished_merge_and_a_missing_branch_are_refused() {
    let sandbox = sandbox("engine::merges::an_unfinished_merge_and_a_missing_branch_are_refused");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    let missing = failure(merge(&sandbox, repo.path(), false).unwrap_err());
    assert_eq!(missing.output, "merge: side - not something we can merge");
    diverged(
        &repo,
        |r| {
            r.write("f", "side\n");
        },
        |r| {
            r.write("f", "main\n");
        },
    );
    failure(merge(&sandbox, repo.path(), false).unwrap_err());
    let conflict = state(&sandbox, repo.path());
    for (resolved, expected) in [(false, "unmerged files"), (true, "MERGE_HEAD exists")] {
        if resolved {
            repo.write("f", "resolved\n").git(&["add", "f"]);
        }
        let conflict = state(&sandbox, repo.path());
        for squash in [false, true] {
            let refused = failure(merge(&sandbox, repo.path(), squash).unwrap_err());
            assert!(refused.output.contains(expected), "{}", refused.output);
            assert!(!refused.output.contains("Automatic merge failed"));
            let wrong = differences("again", &conflict, &state(&sandbox, repo.path()));
            assert!(wrong.is_empty(), "{wrong:#?}");
        }
    }
    assert!(conflict["file f"].contains("<<<<<<< HEAD"));
    assert!(conflict["file f"].contains(">>>>>>> side"));
    sandbox.finish();
}

#[test]
fn one_line_says_what_was_merged_into_what() {
    let sandbox = sandbox("engine::merges::one_line_says_what_was_merged_into_what");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    mergeable(&repo);
    let said = merge(&sandbox, repo.path(), false).unwrap();
    assert_eq!(
        said,
        [format!("merged 'side' into main ({})", &repo.head()[..8])]
    );
    let said = merge(&sandbox, repo.path(), false).unwrap();
    assert_eq!(said, ["Already up to date: main has 'side'"]);

    repo.checkout("side");
    repo.write("s", "again\n").commit("again");
    repo.checkout("main");
    let said = merge(&sandbox, repo.path(), true).unwrap();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("[main ") && said[0].ends_with("] Implement side"));

    repo.git(&["checkout", "-q", "-b", "other", "side~1"]);
    let said = merge(&sandbox, repo.path(), false).unwrap();
    let short = &repo.head()[..8];
    assert_eq!(
        said,
        [format!(
            "merged 'side' into other (fast-forward to {short})"
        )]
    );
    sandbox.finish();
}

/// `merge.ff` is the user's choice which merges they want at all.
#[test]
fn a_merge_that_is_no_fast_forward_is_refused_if_only_those_are_allowed() {
    let sandbox = sandbox(
        "engine::merges::a_merge_that_is_no_fast_forward_is_refused_if_only_those_are_allowed",
    );
    let repo = start(&sandbox, sandbox.work().join("repo"));
    mergeable(&repo);
    repo.git(&["config", "merge.ff", "only"]);
    let before = state(&sandbox, repo.path());
    let refused = failure(merge(&sandbox, repo.path(), false).unwrap_err());
    assert!(refused.output.contains("merge.ff"), "{}", refused.output);
    let wrong = differences("only", &before, &state(&sandbox, repo.path()));
    assert!(wrong.is_empty(), "{wrong:#?}");
    for setting in ["only", "false"] {
        repo.git(&["config", "merge.ff", setting]);
        repo.git(&["reset", "-q", "--hard", "main"]);
        repo.git(&["checkout", "-q", "-b", setting]);
        merge(&sandbox, repo.path(), true).unwrap();
        assert_eq!(
            repo.git(&["log", "-1", "--format=%s|%P"]),
            format!("Implement side|{}", repo.git(&["rev-parse", "main"]))
        );
    }
    sandbox.finish();
}

/// A tag must not be merged in place of the branch, which awman deletes later.
#[test]
fn the_branch_is_merged_and_not_a_tag_with_its_name() {
    let sandbox = sandbox("engine::merges::the_branch_is_merged_and_not_a_tag_with_its_name");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    repo.git(&["tag", "side"]);
    mergeable_with_tag(&repo);
    merge(&sandbox, repo.path(), false).unwrap();
    assert_eq!(std::fs::read(repo.path().join("s")).unwrap(), b"s\n");
    sandbox.finish();
}

fn mergeable_with_tag(repo: &Repo) {
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("s", "s\n").commit("on side");
    repo.checkout("main");
    repo.write("m", "m\n").commit("on main");
}

#[test]
fn a_linked_worktree_and_a_sha256_repository_are_targets_like_others() {
    let sandbox = sandbox(
        "engine::merges::a_linked_worktree_and_a_sha256_repository_are_targets_like_others",
    );
    let conflicting = |repo: &Repo| {
        diverged(
            repo,
            |r| {
                r.write("f", "side\n").write("s", "s\n");
            },
            |r| {
                r.write("f", "main\n");
            },
        )
    };
    let mut wrong = Vec::new();
    for squash in [false, true] {
        let mut states = Vec::new();
        for who in ["git", "awman"] {
            let repo = start(
                &sandbox,
                sandbox.work().join(format!("{squash}-{who}/repo")),
            );
            conflicting(&repo);
            let linked = repo.worktree(&format!("{squash}-{who}/linked"), "linked");
            let main = state(&sandbox, repo.path());
            match who {
                "git" => {
                    let mode = if squash { "--squash" } else { "--no-edit" };
                    let mut args = vec!["merge", mode];
                    args.extend((!squash).then_some(["-m", "Merge side"]).iter().flatten());
                    args.push("side");
                    assert!(!try_git(&sandbox, &linked, &args).exit.success());
                }
                _ => {
                    failure(merge(&sandbox, &linked, squash).unwrap_err());
                }
            }
            wrong.extend(differences("main", &main, &state(&sandbox, repo.path())));
            states.push(state(&sandbox, &linked));
        }
        wrong.extend(differences("linked", &states[0], &states[1]));
        assert!(states[1].contains_key("state MERGE_MSG"));

        let dir = sandbox.work().join(format!("{squash}-sha256"));
        std::fs::create_dir(&dir).unwrap();
        git(
            &sandbox,
            &dir,
            &["init", "-q", "-b", "main", "--object-format=sha256"],
        );
        let repo = start(&sandbox, dir);
        conflicting(&repo);
        failure(merge(&sandbox, repo.path(), squash).unwrap_err());
        repo.write("f", "resolved\n");
        let engine = engine(&sandbox);
        engine
            .stage_paths_logged(repo.path(), &["f".into()], &mut sink())
            .unwrap();
        engine
            .commit_merge_logged(repo.path(), squash.then_some("m"), &mut sink())
            .unwrap();
        assert_eq!(repo.git(&["show", "HEAD:f"]), "resolved");
        assert_eq!(repo.head().len(), 64);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    sandbox.finish();
}

/// `rerere` resolves a conflict that it has seen before, as after `git merge`.
#[test]
fn a_recorded_resolution_is_used_again() {
    let sandbox = sandbox("engine::merges::a_recorded_resolution_is_used_again");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    repo.git(&["config", "rerere.enabled", "true"]);
    diverged(
        &repo,
        |r| {
            r.write("f", lines(30, &[(9, "side")]));
        },
        |r| {
            r.write("f", lines(30, &[(9, "main")]));
        },
    );
    let start = repo.head();
    failure(merge(&sandbox, repo.path(), false).unwrap_err());
    let resolved = lines(30, &[(9, "both")]);
    repo.write("f", &resolved);
    let engine = engine(&sandbox);
    engine
        .stage_paths_logged(repo.path(), &["f".into()], &mut sink())
        .unwrap();
    engine
        .commit_merge_logged(repo.path(), None, &mut sink())
        .unwrap();
    repo.git(&["reset", "-q", "--hard", &start]);

    let again = failure(merge(&sandbox, repo.path(), false).unwrap_err());
    let expected = "Resolved 'f' using previous resolution.";
    assert!(again.output.contains(expected), "{}", again.output);
    assert_eq!(
        std::fs::read(repo.path().join("f")).unwrap(),
        resolved.as_bytes()
    );
    assert_ne!(repo.git(&["ls-files", "-u"]), "");
    sandbox.finish();
}

#[test]
fn a_worktree_moves_forward_like_with_git() {
    let sandbox = sandbox("engine::merges::a_worktree_moves_forward_like_with_git");
    let mut states = Vec::new();
    for who in ["git", "awman"] {
        let repo = start(&sandbox, sandbox.work().join(format!("{who}/repo")));
        repo.create_branch("side").checkout("side");
        repo.write("f", "side\n").write("new/s", "s\n");
        remove(&repo, "dir/a");
        let target = repo.commit("on side");
        repo.checkout("main");
        // Other times, same content.
        repo.write("f", lines(30, &[]));
        if who == "git" {
            let args = ["merge", "--ff-only", "--no-edit", &target];
            try_git(&sandbox, repo.path(), &args).assert_success();
        } else {
            let update = engine(&sandbox)
                .fast_forward_worktree(repo.path(), "main", &target)
                .unwrap();
            assert_eq!(update, WorktreeUpdate::FastForwarded);
        }
        states.push(state(&sandbox, repo.path()));
    }
    let wrong = differences("fast-forward", &states[0], &states[1]);
    assert!(wrong.is_empty(), "{wrong:#?}");
    sandbox.finish();
}

/// A fast-forward of a reused worktree needs no newer Git than the rest.
#[test]
fn an_older_git_is_refused_for_merges_only() {
    let sandbox = sandbox("engine::merges::an_older_git_is_refused_for_merges_only");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    mergeable(&repo);
    // Everything else is answered by the real Git.
    #[cfg(unix)]
    {
        let version = r#"*" --version "*) echo 'git version 2.37.7'; exit 0;;"#;
        let engine = engine_with_git(&sandbox, version);
        assert!(engine.require_host_merge(repo.path()).is_err());
        repo.git(&["checkout", "-q", "-b", "behind", "side~1"]);
        let target = repo.git(&["rev-parse", "side"]);
        let update = engine.fast_forward_worktree(repo.path(), "behind", &target);
        assert_eq!(update.unwrap(), WorktreeUpdate::FastForwarded);
        assert_eq!(repo.head(), target);
        repo.checkout("main");
    }
    let fake = sandbox.install_fake(support::fake_cli_exe(), "git");
    fake.on(&["--version"]).stdout("git version 2.37.7\n");
    let engine = engine(&sandbox);
    for squash in [false, true] {
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink())
            .unwrap_err();
        assert!(matches!(error, EngineError::Git(_)), "{error:?}");
        let error = error.to_string();
        assert!(error.contains("need Git 2.38 or newer"), "{error}");
        assert!(error.contains("this is Git 2.37"), "{error}");
    }
    assert_eq!(fake.calls().len(), 2, "only the version is read");
    for version in ["2.38.0", "2.39.5 (Apple Git-154)", "3.0.0"] {
        fake.on(&["--version"])
            .stdout(&format!("git version {version}\n"));
        fake.on(&["config"]).exit(1);
        let error = engine.require_host_merge(repo.path()).unwrap_err();
        // The next step, which the fake can't answer.
        assert!(!error.to_string().contains("2.38 or newer"), "{error}");
    }
    sandbox.finish();
}

/// Merge in one of the three ways that awman merges.
fn merge_as(sandbox: &TestSandbox, dir: &Path, kind: &str) -> Result<Vec<String>, EngineError> {
    if kind != "remote" {
        return merge(sandbox, dir, kind == "squash");
    }
    git(
        sandbox,
        dir,
        &["update-ref", "refs/remotes/origin/side", "side"],
    );
    let mut sink = sink();
    engine(sandbox).merge_ref_logged(dir, "side", &identity(sandbox, dir), &mut sink)?;
    Ok(sink.all().into_iter().map(|m| m.text).collect())
}

/// Git finds the repository of a registered submodule in `.git/modules`, also
/// if nothing is checked out. awman doesn't look there, either.
#[test]
fn a_registered_submodule_that_both_sides_moved_is_a_conflict() {
    let sandbox =
        sandbox("engine::merges::a_registered_submodule_that_both_sides_moved_is_a_conflict");
    let source = RepoBuilder::new(&sandbox, "source").file("x", "1").init();
    let first = source.head();
    let second = source.write("x", "2").commit("second");
    let third = source.write("x", "3").commit("third");
    let marker = sandbox.root().join("marker");
    let filter = format!(
        "echo ran >> '{}'; cat",
        marker.display().to_string().replace('\\', "/")
    );
    let base = start(&sandbox, sandbox.work().join("base"));
    let url = source.path().to_str().unwrap();
    let allow = "protocol.file.allow=always";
    base.git(&["-c", allow, "submodule", "--quiet", "add", url, "sub"]);
    let record = |commit: &str| {
        let sub = base.path().join("sub");
        git(&sandbox, &sub, &["checkout", "-q", commit]);
        base.commit("submodule");
    };
    record(&first);
    base.create_branch("side").checkout("side");
    record(&third);
    base.checkout("main");
    record(&second);
    for checked_out in [true, false] {
        for kind in ["merge", "squash", "remote", "git"] {
            let name = &format!("{kind}, checked out: {checked_out}");
            let top = base.copy_to(sandbox.work().join(format!("{kind}-{checked_out}")));
            let sub = top.path().join("sub");
            let modules = top.path().join(".git/modules/sub");
            git(&sandbox, &sub, &["config", "filter.mark.clean", &filter]);
            std::fs::write(modules.join("info/attributes"), "* filter=mark\n").unwrap();
            if checked_out {
                std::fs::write(sub.join("x"), "4").unwrap();
            } else {
                std::fs::remove_dir_all(&sub).unwrap();
                std::fs::create_dir(&sub).unwrap();
            }
            let _ = std::fs::remove_file(&marker);

            if kind == "git" {
                // Control: Git takes the later commit, which it finds there.
                try_git(&sandbox, top.path(), &["merge", "--no-edit", "side"]).assert_success();
                assert_eq!(top.git(&["rev-parse", "HEAD:sub"]), third, "{name}");
                continue;
            }
            let result = merge_as(&sandbox, top.path(), kind);
            assert!(!marker.exists(), "{name}");
            if kind == "remote" {
                assert!(
                    matches!(&result, Err(EngineError::MergeRefConflict { conflicting_paths, .. })
                        if conflicting_paths == &["sub"]),
                    "{name}: {result:?}"
                );
                assert_eq!(top.git(&["rev-parse", "HEAD:sub"]), second, "{name}");
                continue;
            }
            let error = failure(result.expect_err(name));
            assert!(error.output.contains("CONFLICT (submodule)"), "{name}");
            let unmerged = top.git(&["ls-files", "-u", "--format=%(stage) %(objectname)"]);
            assert_eq!(unmerged, format!("1 {first}\n2 {second}\n3 {third}"));

            // Nobody chose a commit. If none is checked out, a warning says
            // which one was taken.
            let mut said = sink();
            engine(&sandbox)
                .stage_paths_logged(top.path(), &["sub".into()], &mut said)
                .unwrap();
            assert!(!marker.exists(), "{name}");
            let staged = top.git(&["ls-files", "--stage", "sub"]);
            assert!(
                staged.starts_with(&format!("160000 {second} 0")),
                "{name}: {staged}"
            );
            let expected = match checked_out {
                true => "recorded the commit that is checked out there",
                false => "kept the commit that this side of the merge has for it",
            };
            let warned = said
                .all()
                .into_iter()
                .any(|m| m.text.starts_with("submodule sub ") && m.text.contains(expected));
            assert!(warned, "{name}: {:?}", said.all());
        }
    }
    sandbox.finish();
}

#[test]
fn an_unmerged_submodule_without_a_directory_is_named_when_it_is_removed() {
    let sandbox = sandbox(
        "engine::merges::an_unmerged_submodule_without_a_directory_is_named_when_it_is_removed",
    );
    let repo = start(&sandbox, sandbox.work().join("repo"));
    gitlink(&repo, &repo.head());
    repo.create_branch("side").checkout("side");
    gitlink(&repo, &repo.head());
    repo.checkout("main");
    repo.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
    gitlink(&repo, &repo.head());
    failure(merge(&sandbox, repo.path(), false).unwrap_err());
    let _ = std::fs::remove_dir(repo.path().join("sub"));
    let mut said = sink();
    engine(&sandbox)
        .stage_paths_logged(repo.path(), &["sub".into()], &mut said)
        .unwrap();
    assert_eq!(repo.git(&["ls-files", "sub"]), "");
    let expected = "submodule sub was in a merge conflict and its directory is missing";
    assert!(said.all().iter().any(|m| m.text.starts_with(expected)));
    sandbox.finish();
}

#[test]
fn a_conflict_without_an_unmerged_path_can_be_concluded() {
    let sandbox = sandbox("engine::merges::a_conflict_without_an_unmerged_path_can_be_concluded");
    for kind in ["merge", "squash", "remote"] {
        let repo = start(&sandbox, sandbox.work().join(kind));
        split_directory(&repo);
        let (head, side) = (repo.head(), repo.git(&["rev-parse", "side"]));
        let before = state(&sandbox, repo.path());
        let error = merge_as(&sandbox, repo.path(), kind).unwrap_err();
        let reason = "CONFLICT (directory rename split): Unclear where to rename d to";
        if kind == "remote" {
            assert!(matches!(error, EngineError::Git(_)), "{error:?}");
            assert!(error.to_string().contains(reason), "{error}");
            let wrong = differences(kind, &before, &state(&sandbox, repo.path()));
            assert!(wrong.is_empty(), "{wrong:#?}");
            continue;
        }
        let error = failure(error);
        assert!(error.output.contains(reason), "{}", error.output);
        assert!(error.started);
        let mut sink = sink();
        let engine = engine(&sandbox);
        let unmerged = engine.unmerged_paths_logged(repo.path(), &mut sink);
        assert!(unmerged.unwrap().is_empty());
        let message = (kind == "squash").then_some("squashed");
        engine
            .commit_merge_logged(repo.path(), message, &mut sink)
            .unwrap();
        let parents = match kind {
            "squash" => head,
            _ => format!("{head} {side}"),
        };
        assert_eq!(repo.git(&["log", "-1", "--format=%P"]), parents);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert!(repo.path().join("a/1").exists());
    }
    sandbox.finish();
}

/// Both sides changed the same line of `f`.
fn conflicting(repo: &Repo) {
    diverged(
        repo,
        |r| {
            r.write("f", lines(30, &[(9, "side")])).write("s", "s\n");
        },
        |r| {
            r.write("f", lines(30, &[(9, "main")]));
        },
    );
}

/// A lock file that another program left, or a name in the Git directory that
/// can't be written, stops a merge at different moments.
#[test]
fn a_merge_that_fails_halfway_leaves_the_checkout_as_it_was() {
    let sandbox =
        sandbox("engine::merges::a_merge_that_fails_halfway_leaves_the_checkout_as_it_was");
    let clean = start(&sandbox, sandbox.work().join("clean"));
    mergeable(&clean);
    let conflicted = start(&sandbox, sandbox.work().join("conflicted"));
    conflicting(&conflicted);
    let mut wrong = Vec::new();
    for (number, (conflict, squash, obstacle)) in [
        (false, false, "ORIG_HEAD.lock"),
        (false, true, "ORIG_HEAD.lock"),
        (true, false, "ORIG_HEAD.lock"),
        (true, true, "ORIG_HEAD.lock"),
        (false, false, "refs/heads/main.lock"),
        (false, true, "SQUASH_MSG/"),
        (true, false, "MERGE_MSG/"),
        (true, true, "MERGE_MSG/"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = &format!("{obstacle}, conflict: {conflict}, squash: {squash}");
        let base = if conflict { &conflicted } else { &clean };
        let repo = base.copy_to(sandbox.work().join(format!("{number}")));
        repo.write("dir/a", "local\n");
        // From an earlier merge, and replaced before the failure.
        let earlier = if squash { "SQUASH_MSG" } else { "MERGE_MODE" };
        if obstacle == "MERGE_MSG/" {
            std::fs::write(repo.path().join(".git").join(earlier), "earlier\n").unwrap();
        }
        let before = state(&sandbox, repo.path());
        let blocked = repo.path().join(".git").join(obstacle);
        match obstacle.ends_with('/') {
            true => std::fs::create_dir(&blocked).unwrap(),
            false => std::fs::write(&blocked, "").unwrap(),
        }
        match merge(&sandbox, repo.path(), squash) {
            Err(EngineError::Git(error)) if error.starts_with("nothing was merged") => {
                // Where files had changed, the claim has to be exact.
                let taken_back = error.contains("the files are as they were");
                assert_eq!(taken_back, obstacle != "ORIG_HEAD.lock", "{error}");
            }
            other => wrong.push(format!("{name}: {other:?}")),
        }
        match obstacle.ends_with('/') {
            true => std::fs::remove_dir(&blocked).unwrap(),
            false => std::fs::remove_file(&blocked).unwrap(),
        }
        let mut after = state(&sandbox, repo.path());
        if obstacle != "ORIG_HEAD.lock" {
            after.remove("state ORIG_HEAD");
        }
        wrong.extend(differences(name, &before, &after));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    sandbox.finish();
}

/// `AUTO_MERGE` only helps `git diff`. A merge is complete without it.
#[test]
fn a_conflict_is_complete_without_auto_merge() {
    let sandbox = sandbox("engine::merges::a_conflict_is_complete_without_auto_merge");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    conflicting(&repo);
    std::fs::write(repo.path().join(".git/AUTO_MERGE.lock"), "").unwrap();
    failure(merge(&sandbox, repo.path(), false).unwrap_err());
    repo.write("f", "resolved\n").git(&["add", "f"]);
    repo.git(&["commit", "-q", "--no-edit"]);
    let parents = repo.git(&["log", "-1", "--format=%P"]);
    assert_eq!(parents.split(' ').count(), 2);
    sandbox.finish();
}

/// While the files get their conflict markers, the live index is locked and
/// still the old one.
#[cfg(unix)]
#[test]
fn files_with_conflict_markers_are_never_staged_as_resolved() {
    let sandbox =
        sandbox("engine::merges::files_with_conflict_markers_are_never_staged_as_resolved");
    for squash in [false, true] {
        let repo = start(&sandbox, sandbox.work().join(format!("{squash}")));
        conflicting(&repo);
        let staged = repo.git(&["ls-files", "--stage"]);
        let (dir, seen) = (repo.path().display(), sandbox.root().join("seen"));
        let engine = engine_with_git(
            &sandbox,
            &format!(
                "*\" read-tree -m -u \"*) git \"$@\" || exit; unset GIT_INDEX_FILE; \
                 {{ ls '{dir}/.git/index.lock'; grep -c '<<<' '{dir}/f'; \
                 git -C '{dir}' ls-files --stage; }} > '{}' 2>&1; exit 0;;",
                seen.display()
            ),
        );
        let result =
            engine.merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink());
        failure(result.unwrap_err());
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap().trim(),
            format!("{dir}/.git/index.lock\n1\n{staged}")
        );
        assert_eq!(repo.git(&["ls-files", "-u"]).lines().count(), 3);
        assert!(!repo.path().join(".git/index.lock").exists());
    }
    sandbox.finish();
}

/// Another program commits to the branch while awman writes the files.
#[cfg(unix)]
#[test]
fn a_branch_that_moves_during_a_merge_keeps_its_new_commit() {
    let sandbox =
        sandbox("engine::merges::a_branch_that_moves_during_a_merge_keeps_its_new_commit");
    for conflict in [false, true] {
        for squash in [false, true] {
            let name = &format!("conflict: {conflict}, squash: {squash}");
            let repo = start(&sandbox, sandbox.work().join(name));
            match conflict {
                true => conflicting(&repo),
                false => mergeable(&repo),
            }
            let args = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "newer"];
            let newer = repo.git(&args);
            std::fs::write(repo.path().join(".git/SQUASH_MSG"), "earlier\n").unwrap();
            let mut before = state(&sandbox, repo.path());
            let engine = engine_with_git(
                &sandbox,
                &format!(
                    "*\" read-tree -m -u \"*) git \"$@\" || exit; \
                     exec git -C '{}' update-ref refs/heads/main {newer};;",
                    repo.path().display()
                ),
            );
            let result =
                engine.merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink());
            assert!(
                matches!(&result, Err(EngineError::Git(text)) if text.contains("nothing was merged")),
                "{name}: {result:?}"
            );
            assert_eq!(repo.head(), newer, "{name}");
            let mut after = state(&sandbox, repo.path());
            after.remove("state ORIG_HEAD");
            for state in [&mut before, &mut after] {
                state.remove("commit");
                state.remove("reflog");
            }
            let wrong = differences(name, &before, &after);
            assert!(wrong.is_empty(), "{wrong:#?}");
        }
    }
    sandbox.finish();
}

/// Makes a directory read-only, also for root, until it is dropped.
#[cfg(unix)]
struct ReadOnly<'a> {
    sandbox: &'a TestSandbox,
    directory: PathBuf,
}

#[cfg(unix)]
impl<'a> ReadOnly<'a> {
    /// `None` for root where the file system has no immutable directories.
    fn new(sandbox: &'a TestSandbox, directory: PathBuf) -> Option<Self> {
        let this = Self { sandbox, directory };
        this.set(0o555);
        let probe = this.directory.join("probe");
        if std::fs::write(&probe, "").is_ok() {
            std::fs::remove_file(&probe).unwrap();
            this.change("+i");
            if std::fs::write(&probe, "").is_ok() {
                std::fs::remove_file(&probe).unwrap();
                return None;
            }
        }
        Some(this)
    }

    fn set(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(mode);
        let _ = std::fs::set_permissions(&self.directory, permissions);
    }

    /// Only Linux has the program, and only root may use it.
    fn change(&self, attribute: &str) {
        self.sandbox
            .command("sh")
            .args(["-c", "chattr \"$1\" \"$2\" || true", "sh", attribute])
            .arg(&self.directory)
            .run();
    }
}

#[cfg(unix)]
impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        self.change("-i");
        self.set(0o755);
    }
}

/// The kinds of merges that change files, on a repository in which `side`
/// changes `a`, `locked/x` and `z` and adds `new/dir/s`.
#[cfg(unix)]
const WRITING: [&str; 5] = [
    "merge",
    "squash",
    "conflict",
    "squash conflict",
    "fast-forward",
];

#[cfg(unix)]
fn writing(repo: &Repo, kind: &str) {
    for name in ["a", "locked/x", "z"] {
        repo.write(name, format!("{name}\n"));
    }
    repo.write("gone/g", "gone\n");
    repo.commit("more files");
    repo.create_branch("side").checkout("side");
    let long = "0123456789abcdef\n".repeat(60_000);
    repo.write("a", "a, side\n")
        .write("locked/x", "x, side\n")
        .write("z", format!("side\n{long}"))
        .write("f", lines(30, &[(9, "side")]))
        .write("new/dir/s", "s\n");
    remove(repo, "gone/g");
    repo.commit("on side");
    repo.checkout("main");
    if kind != "fast-forward" {
        let line = if kind.contains("conflict") { 9 } else { 25 };
        repo.write("f", lines(30, &[(line, "main")])).commit("main");
    }
}

/// `read-tree` writes the files one by one. If it fails at one of them, the
/// others have the result of the merge.
#[cfg(unix)]
fn assert_unwritten_file_is_taken_back(sandbox: &TestSandbox, problem: &str) {
    let mut wrong = Vec::new();
    for kind in WRITING {
        let name = &format!("{problem}, {kind}");
        let repo = start(sandbox, sandbox.work().join(name.replace(", ", "-")));
        writing(&repo, kind);
        repo.write("dir/a", "local\n");
        let squash = kind.contains("squash");
        let before = state(sandbox, repo.path());
        let locked = repo.path().join("locked");
        let (engine, _read_only) = match problem {
            "read-only" => match ReadOnly::new(sandbox, locked) {
                Some(guard) => (engine(sandbox), Some(guard)),
                // The other problems have the same effect.
                None => continue,
            },
            // Git may not write more than 100 blocks to `z`.
            "disk full" => {
                let case = "*\" read-tree -m -u \"*) trap '' XFSZ; ulimit -f 100;;";
                (engine_with_git(sandbox, case), None)
            }
            _ => {
                let case = "*\" read-tree -m -u \"*) git \"$@\"; kill -9 $$;;";
                (engine_with_git(sandbox, case), None)
            }
        };
        let result =
            engine.merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink());
        let reason = match problem {
            "read-only" => "locked/x",
            "disk full" => "unable to write file",
            _ => "git read-tree failed: signal: 9",
        };
        match result {
            Err(EngineError::Git(error))
                if error.starts_with("nothing was merged")
                    && error.contains("the files are as they were")
                    && error.contains(reason) => {}
            other => wrong.push(format!("{name}: {other:?}")),
        }
        wrong.extend(differences(name, &before, &state(sandbox, repo.path())));

        // Nothing stands in the way of the same merge later.
        drop(_read_only);
        match merge(sandbox, repo.path(), squash) {
            Ok(_) if !kind.contains("conflict") => {}
            Err(EngineError::MergeFailed(detail)) if detail.started => {}
            other => wrong.push(format!("{name}, again: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[cfg(unix)]
#[test]
fn a_merge_in_a_read_only_directory_is_taken_back() {
    let sandbox = sandbox("engine::merges::a_merge_in_a_read_only_directory_is_taken_back");
    assert_unwritten_file_is_taken_back(&sandbox, "read-only");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_merge_on_a_full_disk_is_taken_back() {
    let sandbox = sandbox("engine::merges::a_merge_on_a_full_disk_is_taken_back");
    assert_unwritten_file_is_taken_back(&sandbox, "disk full");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_merge_that_is_killed_is_taken_back() {
    let sandbox = sandbox("engine::merges::a_merge_that_is_killed_is_taken_back");
    assert_unwritten_file_is_taken_back(&sandbox, "killed");
    sandbox.finish();
}

/// A user saves a file while awman's merge fails.
#[cfg(unix)]
#[test]
fn an_edit_made_during_a_failed_merge_is_kept_and_named() {
    let sandbox = sandbox("engine::merges::an_edit_made_during_a_failed_merge_is_kept_and_named");
    for kind in WRITING {
        let repo = start(&sandbox, sandbox.work().join(kind.replace(' ', "-")));
        writing(&repo, kind);
        let squash = kind.contains("squash");
        let mut before = state(&sandbox, repo.path());
        let dir = repo.path().display();
        let engine = engine_with_git(
            &sandbox,
            &format!(
                "*\" read-tree -m -u \"*) git \"$@\"; echo mine > '{dir}/a'; \
                 echo mine > '{dir}/new/dir/s'; exit 1;;"
            ),
        );
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("are left as they are: a, new/dir/s:"),
            "{error}"
        );
        let mut after = state(&sandbox, repo.path());
        for name in ["file a", "file new/dir/s"] {
            assert_eq!(after.remove(name).unwrap(), "100644 \"mine\\n\"", "{kind}");
        }
        before.remove("file a");
        for name in ["file new", "file new/dir", "status"] {
            before.remove(name);
            after.remove(name);
        }
        let wrong = differences(kind, &before, &after);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
    sandbox.finish();
}

/// Git does `then` and fails at this command: after it has changed the files, or
/// before it moves the branch.
#[cfg(unix)]
fn fail_at(command: &str, then: &str) -> String {
    let run = match command.starts_with("read-tree") {
        true => "git \"$@\"; ",
        false => "",
    };
    format!("*\" {command} \"*) {run}{then}exit 1;;")
}

/// On a full disk, Git leaves several files incomplete and no later command
/// works. Taking the files back needs none.
#[cfg(unix)]
#[test]
fn files_are_taken_back_when_git_no_longer_works() {
    let sandbox = sandbox("engine::merges::files_are_taken_back_when_git_no_longer_works");
    let mut wrong = Vec::new();
    for kind in WRITING {
        let repo = start(&sandbox, sandbox.work().join(kind.replace(' ', "-")));
        repo.create_branch("side").checkout("side");
        let long = "0123456789abcdef\n".repeat(60_000);
        repo.write("dir/b", format!("side\n{long}"))
            .write("y", &long)
            .write("z", &long)
            .write("f", lines(30, &[(9, "side")]))
            .commit("on side");
        repo.checkout("main");
        if kind != "fast-forward" {
            let line = if kind.contains("conflict") { 9 } else { 25 };
            repo.write("f", lines(30, &[(line, "main")])).commit("main");
        }
        let before = state(&sandbox, repo.path());
        let broken = sandbox.root().join(format!("broken {kind}"));
        let engine = engine_with_git(
            &sandbox,
            &format!(
                "*) [ -e '{0}' ] && exit 128; case \" $* \" in *\" read-tree -m -u \"*) \
                 trap '' XFSZ; ulimit -f 100; git \"$@\"; code=$?; touch '{0}'; exit $code;; \
                 esac;;",
                broken.display()
            ),
        );
        let squash = kind.contains("squash");
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink())
            .unwrap_err()
            .to_string();
        let complete = "nothing was merged, and the files are as they were: ";
        assert!(error.contains(complete), "{kind}: {error}");
        for name in ["dir/b", "y", "z"] {
            assert!(error.contains(&format!("write file {name}")), "{error}");
        }
        let mut after = state(&sandbox, repo.path());
        after.remove("state ORIG_HEAD");
        wrong.extend(differences(kind, &before, &after));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    sandbox.finish();
}

/// `read-tree` applies the patterns of a sparse checkout to all files, so it can
/// add and remove some that the merge doesn't change.
#[cfg(unix)]
#[test]
fn a_failed_merge_leaves_the_files_outside_a_sparse_checkout() {
    let sandbox =
        sandbox("engine::merges::a_failed_merge_leaves_the_files_outside_a_sparse_checkout");
    let mut wrong = Vec::new();
    for case in ["a file outside", "wider patterns"] {
        for failing in ["read-tree -m -u", "update-ref -m"] {
            let name = &format!("{case}, {failing}");
            let repo = start(&sandbox, sandbox.work().join(name.replace([',', ' '], "")));
            repo.write("out/o", "o\n").commit("more");
            mergeable(&repo);
            repo.git(&["sparse-checkout", "set", "--no-cone", "/*", "!/out/"]);
            assert!(!repo.path().join("out").exists());
            match case {
                "a file outside" => drop(repo.write("out/o", "o\n")),
                _ => {
                    let patterns = repo.path().join(".git/info/sparse-checkout");
                    std::fs::write(patterns, "/*\n").unwrap();
                }
            }
            let before = state(&sandbox, repo.path());
            let engine = engine_with_git(&sandbox, &fail_at(failing, ""));
            let error = engine
                .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
                .unwrap_err()
                .to_string();
            assert!(error.contains("and the files are as they were"), "{error}");
            let mut after = state(&sandbox, repo.path());
            after.remove("state ORIG_HEAD");
            wrong.extend(differences(name, &before, &after));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    sandbox.finish();
}

/// `side` replaces the directory `d` by a file, which is then edited. So the
/// files of `d` can't be put back, but all others can.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_put_back_is_named_and_does_not_stop_others() {
    let sandbox =
        sandbox("engine::merges::a_file_that_cannot_be_put_back_is_named_and_does_not_stop_others");
    for failing in ["read-tree -m -u", "update-ref -m"] {
        let repo = start(&sandbox, sandbox.work().join(&failing[..4]));
        repo.write("d/a", "a\n").write("y", "y\n").write("z", "z\n");
        repo.commit("more files");
        repo.create_branch("side").checkout("side");
        std::fs::remove_dir_all(repo.path().join("d")).unwrap();
        repo.write("d", "side\n").write("y", "side\n");
        remove(&repo, "z");
        repo.commit("on side");
        repo.checkout("main");
        let mut before = state(&sandbox, repo.path());
        let edit = format!("echo mine > '{}'; ", repo.path().join("d").display());
        let engine = engine_with_git(&sandbox, &fail_at(failing, &edit));
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
            .unwrap_err()
            .to_string();
        assert!(error.contains("are missing"), "{error}");
        assert!(error.contains("nothing is in its way): d/a; "), "{error}");
        assert!(error.contains("are left as they are: d; "), "{error}");
        let old = error.split("the old files are in ").nth(1).unwrap();
        let old = Path::new(old.split(": ").next().unwrap());
        let old: Vec<_> = std::fs::read_dir(old)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let kept = old
            .iter()
            .find(|entry| entry.file_name().to_string_lossy().ends_with("-a"));
        assert_eq!(std::fs::read(kept.unwrap().path()).unwrap(), b"a\n");
        let mut after = state(&sandbox, repo.path());
        assert_eq!(after.remove("file d").unwrap(), "100644 \"mine\\n\"");
        for name in ["file d", "file d/a", "status"] {
            before.remove(name);
            after.remove(name);
        }
        after.remove("state ORIG_HEAD");
        let wrong = differences(failing, &before, &after);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
    sandbox.finish();
}

/// A file with less than the merge has written was made shorter by someone,
/// unless Git says that it could not complete it, or was killed at it.
#[cfg(unix)]
#[test]
fn a_file_that_is_made_shorter_during_a_failed_merge_is_kept() {
    let sandbox =
        sandbox("engine::merges::a_file_that_is_made_shorter_during_a_failed_merge_is_kept");
    for (end, shorter, left) in [
        ("exit 1", &["a"][..], "a:"),
        ("exit 1", &["a", "z"], "a, z:"),
        ("kill -9 $$", &["a", "z"], "a, z:"),
        // This is what Git leaves when it is killed.
        ("kill -9 $$", &["z"], ""),
    ] {
        let name = format!("{} {}", &end[..4], shorter.join(" "));
        let repo = start(&sandbox, sandbox.work().join(&name));
        writing(&repo, "merge");
        let empty: String = shorter
            .iter()
            .map(|file| format!(": > '{}'; ", repo.path().join(file).display()))
            .collect();
        let case = format!("*\" read-tree -m -u \"*) git \"$@\"; {empty}{end};;");
        let engine = engine_with_git(&sandbox, &case);
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
            .unwrap_err()
            .to_string();
        let kept = repo.git(&["status", "--porcelain"]);
        if left.is_empty() {
            assert!(error.contains("and the files are as they were"), "{error}");
            assert_eq!(kept, "");
        } else {
            let left = format!("are left as they are: {left}");
            assert!(error.contains(&left), "{error}");
            assert_eq!(kept.lines().count(), shorter.len(), "{kept}");
            for file in shorter {
                assert_eq!(std::fs::read(repo.path().join(file)).unwrap(), b"");
            }
        }
    }
    sandbox.finish();
}

/// After the new index is in place, a failure to move the branch takes back all
/// files but the edited one, and nothing that was staged meanwhile.
#[cfg(unix)]
#[test]
fn an_edit_made_before_the_branch_moves_is_kept() {
    let sandbox = sandbox("engine::merges::an_edit_made_before_the_branch_moves_is_kept");
    for staged in [false, true] {
        let repo = start(&sandbox, sandbox.work().join(format!("{staged}")));
        writing(&repo, "merge");
        let mut before = state(&sandbox, repo.path());
        let dir = repo.path().display();
        let stage = format!(
            "echo mine > '{dir}/mine'; \
             env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{dir}' add mine; "
        );
        let stage = if staged { &stage } else { "" };
        let case = format!("*\" update-ref -m \"*) echo mine > '{dir}/a'; {stage}exit 1;;");
        let engine = engine_with_git(&sandbox, &case);
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
            .unwrap_err()
            .to_string();
        assert!(error.contains("are left as they are: a:"), "{error}");
        let status = match staged {
            true => " M a\nA  mine",
            false => "M a",
        };
        let mut after = state(&sandbox, repo.path());
        let found = repo.git(&["status", "--porcelain"]);
        assert_eq!(found.trim(), status.trim());
        for name in ["file a", "file mine", "status", "index"] {
            before.remove(name);
            after.remove(name);
        }
        after.remove("state ORIG_HEAD");
        let wrong = differences("edited", &before, &after);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
    sandbox.finish();
}

/// Like `git merge`, awman lets a merge replace ignored files. If it fails, they
/// are there again.
#[cfg(unix)]
#[test]
fn ignored_files_are_back_after_a_failed_merge() {
    let sandbox = sandbox("engine::merges::ignored_files_are_back_after_a_failed_merge");
    for failing in ["read-tree -m -u", "update-ref -m"] {
        let repo = start(&sandbox, sandbox.work().join(&failing[..4]));
        repo.write("a", "a\n").write(".gitignore", "/ignored*\n");
        repo.commit("ignore");
        side_from_index(
            &repo,
            &[],
            &["ignored", "ignored directory", "ignored file/x"],
        );
        repo.write("ignored", "mine\n")
            .write("ignored directory/deep/er", "mine\n")
            .write("ignored file", "mine\n");
        std::os::unix::fs::symlink("er", repo.path().join("ignored directory/deep/link")).unwrap();
        std::fs::create_dir(repo.path().join("ignored directory/empty")).unwrap();
        let before = state(&sandbox, repo.path());
        let engine = engine_with_git(&sandbox, &fail_at(failing, ""));
        let error = engine
            .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
            .unwrap_err()
            .to_string();
        assert!(error.contains("and the files are as they were"), "{error}");
        let mut after = state(&sandbox, repo.path());
        after.remove("state ORIG_HEAD");
        let wrong = differences(failing, &before, &after);
        assert!(wrong.is_empty(), "{wrong:#?}");
        merge(&sandbox, repo.path(), false).unwrap();
        assert!(repo.path().join("ignored directory").is_file());
        let mut left = std::fs::read_dir(repo.path().join(".git")).unwrap();
        let ours = |name: std::ffi::OsString| name.to_string_lossy().starts_with("awman-");
        assert!(!left.any(|entry| ours(entry.unwrap().file_name())));
    }
    sandbox.finish();
}

/// The error output of Git ends when the disk is full, and it doesn't give every
/// name back as it is. Many files can be incomplete, and none was made shorter by
/// someone else then.
#[cfg(unix)]
#[test]
fn many_unwritten_files_with_any_name_are_taken_back() {
    use std::os::unix::ffi::OsStringExt;
    let sandbox = sandbox("engine::merges::many_unwritten_files_with_any_name_are_taken_back");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    let mut names: Vec<Vec<u8>> = (0..1500)
        .map(|number| format!("a directory with a long name/{number:04}").into_bytes())
        .collect();
    for name in ["'quoted'", "end'", "new\nline", "tab\t", "umlaut \u{fc}"] {
        names.push(name.into());
    }
    if cfg!(target_os = "linux") {
        names.push(b"latin \xfc".to_vec());
    }
    let write = |content: &str| {
        for name in &names {
            let path = repo.path().join(std::ffi::OsString::from_vec(name.clone()));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    };
    write("old\n");
    repo.commit("many files");
    repo.create_branch("side").checkout("side");
    write("new and longer\n");
    repo.commit("on side");
    repo.checkout("main");
    let before = state(&sandbox, repo.path());
    // Git may write no file at all, and the end of its output is lost.
    let case = "*\" read-tree -m -u \"*) (trap '' XFSZ; ulimit -f 0; \
                git \"$@\" 2>&1) | head -c 5000 >&2; exit 128;;";
    let engine = engine_with_git(&sandbox, case);
    let error = engine
        .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
        .unwrap_err()
        .to_string();
    assert!(error.contains("and the files are as they were"), "{error}");
    assert!(error.contains(" more lines"), "{error}");
    assert!(error.len() < 2000, "{error}");
    let mut after = state(&sandbox, repo.path());
    after.remove("state ORIG_HEAD");
    let wrong = differences("many", &before, &after);
    assert!(wrong.is_empty(), "{wrong:#?}");
    merge(&sandbox, repo.path(), false).unwrap();
    sandbox.finish();
}

/// awman's Git runs no filters, so it can't see that a filtered file has no
/// local change except by its times.
#[cfg(unix)]
fn assert_filtered_file_is_merged(sandbox: &TestSandbox, kind: &str) {
    use std::os::unix::fs::MetadataExt;
    for fails in [None, Some("read-tree -m -u"), Some("update-ref -m")] {
        if (kind, fails) == ("squash", Some("update-ref -m")) {
            continue;
        }
        let name = format!("{kind} {}", fails.unwrap_or("").len());
        let repo = start(sandbox, sandbox.work().join(&name));
        repo.git(&["config", "filter.upper.clean", "tr A-Z a-z"]);
        repo.git(&["config", "filter.upper.smudge", "tr a-z A-Z"]);
        repo.write(".gitattributes", "*.up filter=upper\n")
            .write("w.up", "HELLO\n")
            .commit("filtered");
        repo.create_branch("side").checkout("side");
        repo.write("w.up", "HELLO\nMORE\n").commit("on side");
        repo.checkout("main");
        if kind != "fast-forward" {
            repo.write("m", "m\n").commit("on main");
        }
        assert_eq!(repo.git(&["cat-file", "-p", "HEAD:w.up"]), "hello");
        // Git compares the times of files in seconds. A file that is as old
        // as the index is compared by its content.
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = std::fs::File::options()
            .write(true)
            .open(repo.path().join("w.up"))
            .unwrap();
        file.set_modified(hour_ago).unwrap();
        repo.git(&["update-index", "-q", "--refresh"]);
        next_second();
        let squash = kind == "squash";
        if let Some(fails) = fails {
            let before = state(sandbox, repo.path());
            // Git compares it with the times of the files.
            let index = || std::fs::metadata(repo.path().join(".git/index")).unwrap();
            let written = index().modified().unwrap();
            let engine = engine_with_git(sandbox, &fail_at(fails, ""));
            let error = engine
                .merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink())
                .unwrap_err()
                .to_string();
            assert!(error.contains("and the files are as they were"), "{error}");
            // Before `git status` can refresh the index. The time is that of
            // the last change, which is the removal of a hard link.
            let data = repo.git(&["ls-files", "--debug", "w.up"]);
            let file = std::fs::metadata(repo.path().join("w.up")).unwrap();
            let changed = format!("ctime: {}:{}\n", file.ctime(), file.ctime_nsec());
            assert!(data.contains(&changed), "{name}: {changed}{data}");
            assert_eq!(index().modified().unwrap(), written, "{name}");
            assert_eq!(repo.git(&["diff-files", "--name-only"]), "", "{name}");
            let mut after = state(sandbox, repo.path());
            after.remove("state ORIG_HEAD");
            let wrong = differences(&name, &before, &after);
            assert!(wrong.is_empty(), "{wrong:#?}");
            next_second();
        }
        merge(sandbox, repo.path(), squash).unwrap_or_else(|error| panic!("{name}: {error}"));
        let merged = std::fs::read_to_string(repo.path().join("w.up")).unwrap();
        assert_eq!(merged.to_lowercase(), "hello\nmore\n");
    }
}

#[cfg(unix)]
#[test]
fn a_filtered_file_is_merged_also_after_a_failure() {
    let sandbox = sandbox("engine::merges::a_filtered_file_is_merged_also_after_a_failure");
    assert_filtered_file_is_merged(&sandbox, "merge");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_filtered_file_is_squash_merged_also_after_a_failure() {
    let sandbox = sandbox("engine::merges::a_filtered_file_is_squash_merged_also_after_a_failure");
    assert_filtered_file_is_merged(&sandbox, "squash");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_filtered_file_is_fast_forwarded_also_after_a_failure() {
    let sandbox = sandbox("engine::merges::a_filtered_file_is_fast_forwarded_also_after_a_failure");
    assert_filtered_file_is_merged(&sandbox, "fast-forward");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn an_edit_that_keeps_size_and_time_stops_the_merge() {
    let sandbox = sandbox("engine::merges::an_edit_that_keeps_size_and_time_stops_the_merge");
    // A real edit is still one, also with the size and the time of the file.
    let repo = start(&sandbox, sandbox.work().join("edited"));
    mergeable(&repo);
    let file = repo.path().join("f");
    let time = std::fs::metadata(&file).unwrap().modified().unwrap();
    next_second();
    repo.git(&["update-index", "-q", "--refresh"]);
    let edited = std::fs::read_to_string(&file).unwrap().to_uppercase();
    std::fs::write(&file, &edited).unwrap();
    let written = std::fs::File::options().write(true).open(&file).unwrap();
    written.set_modified(time).unwrap();
    let error = failure(merge(&sandbox, repo.path(), false).unwrap_err());
    assert!(!error.started);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    sandbox.finish();
}

/// `git update-index --refresh` leaves entries with these marks as they are, so
/// the new times of the files are recorded without it.
#[cfg(unix)]
fn assert_mark_does_not_stop_a_merge(sandbox: &TestSandbox, mark: &str) {
    for kind in ["merge", "conflict"] {
        for next in ["git", "awman"] {
            let name = format!("{mark} {kind} {next}");
            let repo = start(sandbox, sandbox.work().join(&name));
            writing(&repo, kind);
            repo.git(&["update-index", mark, "a", "f"]);
            next_second();
            let before = state(sandbox, repo.path());
            let engine = engine_with_git(sandbox, &fail_at("read-tree -m -u", ""));
            let result =
                engine.merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink());
            assert!(matches!(result, Err(EngineError::Git(_))), "{result:?}");
            let mut after = state(sandbox, repo.path());
            after.remove("state ORIG_HEAD");
            let wrong = differences(&name, &before, &after);
            assert!(wrong.is_empty(), "{wrong:#?}");
            next_second();
            let conflict = kind == "conflict";
            if next == "git" {
                let args = ["merge", "--no-edit", "side"];
                let output = try_git(sandbox, repo.path(), &args);
                assert_eq!(output.exit.success(), !conflict, "{name}");
            } else {
                match merge(sandbox, repo.path(), false) {
                    Ok(_) if !conflict => {}
                    Err(EngineError::MergeFailed(detail)) if detail.started => {}
                    other => panic!("{name}: {other:?}"),
                }
            }
            let a = std::fs::read(repo.path().join("a")).unwrap();
            assert_eq!(a, b"a, side\n", "{name}");
            let unmerged = repo.git(&["ls-files", "-u"]);
            assert_eq!(!unmerged.is_empty(), conflict, "{name}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_file_marked_assume_unchanged_does_not_stop_the_next_merge() {
    let sandbox =
        sandbox("engine::merges::a_file_marked_assume_unchanged_does_not_stop_the_next_merge");
    assert_mark_does_not_stop_a_merge(&sandbox, "--assume-unchanged");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_file_marked_skip_worktree_does_not_stop_the_next_merge() {
    let sandbox =
        sandbox("engine::merges::a_file_marked_skip_worktree_does_not_stop_the_next_merge");
    assert_mark_does_not_stop_a_merge(&sandbox, "--skip-worktree");
    sandbox.finish();
}

/// Git also takes attributes from a file that is not in the index.
#[cfg(unix)]
#[test]
fn converted_files_are_taken_back() {
    let sandbox = sandbox("engine::merges::converted_files_are_taken_back");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    repo.write("deep/er/a", "a\n").write("deep/b", "b\n");
    repo.commit("more files");
    repo.create_branch("side").checkout("side");
    repo.write("deep/er/a", "side\n").write("deep/b", "side\n");
    repo.write("deep/er/new", "side\n").commit("on side");
    repo.checkout("main");
    repo.write(".gitattributes", "* text\n")
        .write("deep/.gitattributes", "* eol=crlf\n");
    // A part of the index is in another file.
    repo.git(&["update-index", "--split-index"]);
    next_second();
    let before = state(&sandbox, repo.path());
    let look = format!(
        "cp '{0}/deep/er/new' '{0}/../seen'; ",
        repo.path().display()
    );
    let engine = engine_with_git(&sandbox, &fail_at("read-tree -m -u", &look));
    let error = engine
        .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
        .unwrap_err()
        .to_string();
    let seen = std::fs::read(sandbox.work().join("seen")).unwrap();
    assert_eq!(seen, b"side\r\n");
    assert!(error.contains("and the files are as they were"), "{error}");
    let mut after = state(&sandbox, repo.path());
    after.remove("state ORIG_HEAD");
    let wrong = differences("converted", &before, &after);
    assert!(wrong.is_empty(), "{wrong:#?}");
    // As a merge that was killed leaves it.
    let leftover = repo.path().join(".git/awman-merge-old");
    std::fs::create_dir(&leftover).unwrap();
    std::fs::write(leftover.join("reserve"), "").unwrap();
    merge(&sandbox, repo.path(), false).unwrap();
    assert!(!leftover.exists());
    sandbox.finish();
}

/// A directory that a merge removes, two names of one file, and a FIFO.
#[cfg(unix)]
#[test]
fn directories_and_links_are_as_before_after_a_failed_merge() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox =
        sandbox("engine::merges::directories_and_links_are_as_before_after_a_failed_merge");
    let repo = start(&sandbox, sandbox.work().join("repo"));
    repo.write("private/deep/a", "a\n").write("one", "same\n");
    std::fs::hard_link(repo.path().join("one"), repo.path().join("two")).unwrap();
    repo.write(".gitignore", "/ignored\n").commit("more files");
    repo.create_branch("side").checkout("side");
    remove(&repo, "private/deep/a");
    remove(&repo, "two");
    repo.write("one", "side\n").write("two", "side\n");
    repo.write("ignored", "side\n")
        .git(&["add", "-f", "ignored"]);
    repo.commit("on side");
    repo.checkout("main");
    remove(&repo, "two");
    std::fs::hard_link(repo.path().join("one"), repo.path().join("two")).unwrap();
    std::fs::create_dir_all(repo.path().join("private/deep")).unwrap();
    let mode = |name: &str| {
        let metadata = std::fs::metadata(repo.path().join(name)).unwrap();
        metadata.permissions().mode() & 0o777
    };
    for (name, mode) in [("private", 0o700), ("private/deep", 0o750)] {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(repo.path().join(name), permissions).unwrap();
    }
    std::fs::create_dir(repo.path().join("ignored")).unwrap();
    let fifo = repo.path().join("ignored/fifo");
    sandbox.command("mkfifo").arg(&fifo).run().assert_success();
    // `two` still is the old file: only `one` was written.
    let old = repo.path().join("one").display().to_string();
    let link = format!(
        "rm '{0}/two'; ln '{0}/../old' '{0}/two'; ",
        repo.path().display()
    );
    std::fs::hard_link(&old, sandbox.work().join("old")).unwrap();
    let engine = engine_with_git(&sandbox, &fail_at("read-tree -m -u", &link));
    let error = engine
        .merge_branch_logged(repo.path(), "side", repo.path(), false, &mut sink())
        .unwrap_err()
        .to_string();
    let special = "were no regular files, and awman has no copy of them: ignored/fifo: ";
    assert!(error.contains(special), "{error}");
    assert!(!error.contains("changed meanwhile"), "{error}");
    assert_eq!((mode("private"), mode("private/deep")), (0o700, 0o750));
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    sandbox.finish();
}

/// Nobody can stage files with conflict markers before they are taken back.
#[cfg(unix)]
#[test]
fn the_index_is_locked_until_a_failed_conflict_is_taken_back() {
    let sandbox =
        sandbox("engine::merges::the_index_is_locked_until_a_failed_conflict_is_taken_back");
    for squash in [false, true] {
        let repo = start(&sandbox, sandbox.work().join(format!("{squash}")));
        conflicting(&repo);
        std::fs::create_dir(repo.path().join(".git/MERGE_MSG")).unwrap();
        let (file, lock) = (repo.path().join("f"), repo.path().join(".git/index.lock"));
        let marked = || std::fs::read_to_string(&file).is_ok_and(|text| text.contains("<<<"));
        let ended = std::sync::atomic::AtomicBool::new(false);
        let (result, seen) = std::thread::scope(|scope| {
            let watch = scope.spawn(|| {
                let (mut locked, mut unlocked) = (false, false);
                while !ended.load(std::sync::atomic::Ordering::Relaxed) {
                    // In this order: the lock comes before the markers.
                    let is_locked = lock.exists();
                    let is_marked = marked();
                    locked |= is_locked && is_marked;
                    unlocked |= !is_locked && is_marked && !lock.exists();
                }
                (locked, unlocked)
            });
            let engine = engine(&sandbox);
            let result =
                engine.merge_branch_logged(repo.path(), "side", repo.path(), squash, &mut sink());
            ended.store(true, std::sync::atomic::Ordering::Relaxed);
            (result, watch.join().unwrap())
        });
        assert!(matches!(result, Err(EngineError::Git(_))), "{result:?}");
        assert_eq!(seen, (true, false));
        assert!(!marked());
        assert!(!repo.path().join(".git/index.lock").exists());
    }
    sandbox.finish();
}

/// Make `side` one commit ahead of `main` by changes to the index alone, so
/// that a nested repository in the work tree has no part in it.
fn side_from_index(repo: &Repo, removed: &[&str], added: &[&str]) {
    for path in removed {
        repo.git(&["update-index", "--force-remove", path]);
    }
    let blob = repo.git(&["rev-parse", "HEAD:a"]);
    for path in added {
        let entry = format!("100644,{blob},{path}");
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    let tree = repo.git(&["write-tree"]);
    let commit = repo.git(&["commit-tree", &tree, "-p", "HEAD", "-m", "on side"]);
    repo.git(&["update-ref", "refs/heads/side", &commit]);
    repo.git(&["read-tree", "HEAD"]);
}

/// The name, what `side` removes and adds, and the path in the refusal.
type NestedCase = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    Option<&'static str>,
);

/// What becomes of the submodule `nest`.
const SUBMODULES: &[NestedCase] = &[
    ("submodule to file", &["nest"], &["nest"], Some("nest")),
    ("submodule removed", &["nest"], &[], None),
    ("submodule to directory", &["nest"], &["nest/new"], None),
];

/// A file where a nested repository has one, or where the repository is.
const REPLACED: &[NestedCase] = &[
    ("over a file", &["nest"], &["nest/f"], Some("nest/f")),
    ("below a file", &["nest"], &["nest/f/x"], Some("nest/f")),
    ("ignored", &[], &["ignored"], Some("ignored")),
    ("ignored above", &[], &["outer"], Some("outer")),
];

/// Files in or at repositories that the outer one doesn't record.
const OTHER_REPOSITORIES: &[NestedCase] = &[
    ("inside", &[], &["ignored/new"], None),
    ("inside, a file", &[], &["ignored/f"], Some("ignored/f")),
    (
        "inside, a directory",
        &[],
        &["ignored/d"],
        Some("ignored/d"),
    ),
    ("untracked", &[], &["other"], Some("other")),
];

/// The files of a submodule or of another repository in the work tree can be
/// someone's only copy, whatever the merge does with their path.
fn nested_files_survive(sandbox: &TestSandbox, cases: &[NestedCase], kind: &str) {
    let mut wrong = Vec::new();
    for (number, (case, removed, added, refused)) in cases.iter().enumerate() {
        let w = World::at(sandbox, &format!("{number}/top"));
        w.top
            .write(".gitignore", "/ignored/\n/outer/\n")
            .commit("ignore");
        side_from_index(&w.top, removed, added);
        let mut work = vec!["nest/untracked", "nest/f"];
        for (path, needed) in [
            ("ignored", "ignored"),
            ("outer/deep/er", "outer"),
            ("other", "other"),
        ] {
            // Only where the case needs it: a stray untracked
            // repository is no part of the others.
            if added.iter().any(|added| added.starts_with(needed)) {
                RepoBuilder::at(sandbox, w.top.path().join(path))
                    .file("f", "aaaa")
                    .file("d/f", "aaaa")
                    .init();
                work.push(match needed {
                    "ignored" => "ignored/d/f",
                    "outer" => "outer/deep/er/f",
                    _ => "other/f",
                });
            }
        }
        w.nest.write("untracked", "work");
        w.edit_inside();
        for (recurse, forward) in [("false", false), ("true", false), ("true", true)] {
            let name = &format!("{case}, recurse: {recurse}, forward: {forward}, {kind}");
            let top = w
                .top
                .copy_to(sandbox.work().join(format!("{number}/{recurse}-{forward}")));
            if !forward {
                top.write("m", "m\n").git(&["add", "m"]);
                top.git(&["commit", "-q", "-m", "on main"]);
            }
            top.git(&["config", "submodule.recurse", recurse]);
            let content = |path: &&str| std::fs::read(top.path().join(path)).ok();
            let before: Vec<_> = work.iter().map(content).collect();
            assert!(before.iter().all(Option::is_some), "{name}: {before:?}");
            let (head, index) = (top.head(), top.git(&["ls-files", "--stage"]));
            w.forget();

            let result = merge_as(sandbox, top.path(), kind);
            if w.filter_ran() {
                wrong.push(format!("{name}: the filter ran"));
            }
            let after: Vec<_> = work.iter().map(content).collect();
            if before != after {
                wrong.push(format!("{name}: {work:?} were {before:?}, are {after:?}"));
            }
            match (refused, result) {
                (None, Ok(_)) => {
                    for path in *added {
                        assert!(top.path().join(path).is_file(), "{name}");
                    }
                }
                (Some(path), Err(error)) => {
                    let error = match error {
                        EngineError::MergeFailed(detail) => detail.output,
                        other => other.to_string(),
                    };
                    if !error.contains(&format!("error: {path} "))
                        || !error.contains("Move it out of the way")
                    {
                        wrong.push(format!("{name}: {error}"));
                    }
                    assert_eq!(top.head(), head, "{name}");
                    assert_eq!(top.git(&["ls-files", "--stage"]), index, "{name}");
                }
                (_, result) => wrong.push(format!("{name}: {result:?}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_files_of_a_submodule_survive_a_merge() {
    let sandbox = sandbox("engine::merges::the_files_of_a_submodule_survive_a_merge");
    nested_files_survive(&sandbox, SUBMODULES, "merge");
    sandbox.finish();
}

#[test]
fn the_files_of_a_submodule_survive_a_squash_merge() {
    let sandbox = sandbox("engine::merges::the_files_of_a_submodule_survive_a_squash_merge");
    nested_files_survive(&sandbox, SUBMODULES, "squash");
    sandbox.finish();
}

#[test]
fn the_files_of_a_submodule_survive_a_remote_merge() {
    let sandbox = sandbox("engine::merges::the_files_of_a_submodule_survive_a_remote_merge");
    nested_files_survive(&sandbox, SUBMODULES, "remote");
    sandbox.finish();
}

#[test]
fn the_files_of_a_repository_in_the_way_survive_a_merge() {
    let sandbox = sandbox("engine::merges::the_files_of_a_repository_in_the_way_survive_a_merge");
    nested_files_survive(&sandbox, REPLACED, "merge");
    sandbox.finish();
}

#[test]
fn the_files_of_a_repository_in_the_way_survive_a_squash_merge() {
    let sandbox =
        sandbox("engine::merges::the_files_of_a_repository_in_the_way_survive_a_squash_merge");
    nested_files_survive(&sandbox, REPLACED, "squash");
    sandbox.finish();
}

#[test]
fn the_files_of_a_repository_in_the_way_survive_a_remote_merge() {
    let sandbox =
        sandbox("engine::merges::the_files_of_a_repository_in_the_way_survive_a_remote_merge");
    nested_files_survive(&sandbox, REPLACED, "remote");
    sandbox.finish();
}

#[test]
fn the_files_of_an_unrecorded_repository_survive_a_merge() {
    let sandbox = sandbox("engine::merges::the_files_of_an_unrecorded_repository_survive_a_merge");
    nested_files_survive(&sandbox, OTHER_REPOSITORIES, "merge");
    sandbox.finish();
}

#[test]
fn the_files_of_an_unrecorded_repository_survive_a_squash_merge() {
    let sandbox =
        sandbox("engine::merges::the_files_of_an_unrecorded_repository_survive_a_squash_merge");
    nested_files_survive(&sandbox, OTHER_REPOSITORIES, "squash");
    sandbox.finish();
}

#[test]
fn the_files_of_an_unrecorded_repository_survive_a_remote_merge() {
    let sandbox =
        sandbox("engine::merges::the_files_of_an_unrecorded_repository_survive_a_remote_merge");
    nested_files_survive(&sandbox, OTHER_REPOSITORIES, "remote");
    sandbox.finish();
}

/// Git leaves a file alone that is there although the sparse checkout leaves it
/// out, if it is told to expect that.
#[test]
fn a_file_in_place_of_a_conflict_outside_a_sparse_checkout_stops_the_merge() {
    let sandbox = sandbox(
        "engine::merges::a_file_in_place_of_a_conflict_outside_a_sparse_checkout_stops_the_merge",
    );
    for squash in [false, true] {
        let repo = start(&sandbox, sandbox.work().join(format!("{squash}")));
        diverged(
            &repo,
            |r| {
                r.write("dir/a", "side\n").write("f", "side\n");
            },
            |r| {
                r.write("dir/a", "main\n").write("f", "main\n");
            },
        );
        repo.git(&["sparse-checkout", "set", "--no-cone", "/*", "!/dir/"]);
        repo.git(&["config", "sparse.expectFilesOutsideOfPatterns", "true"]);
        repo.write("dir/a", "local\n");
        let before = state(&sandbox, repo.path());
        let error = failure(merge(&sandbox, repo.path(), squash).unwrap_err());
        assert!(!error.started);
        let reason = "error: dir/a is outside the sparse checkout and has a conflict";
        assert!(error.output.starts_with(reason), "{}", error.output);
        let wrong = differences("sparse", &before, &state(&sandbox, repo.path()));
        assert!(wrong.is_empty(), "{wrong:#?}");

        remove(&repo, "dir/a");
        let error = failure(merge(&sandbox, repo.path(), squash).unwrap_err());
        assert!(error.started);
        let file = std::fs::read_to_string(repo.path().join("dir/a")).unwrap();
        assert!(file.starts_with("<<<<<<< HEAD\nmain\n"), "{file}");
    }
    sandbox.finish();
}

/// `--skip-worktree` marks a file, and a sparse checkout uses the same mark.
/// Such a file gets its conflict markers like others.
fn compare_skip_worktree(sandbox: &TestSandbox, sparse: bool) {
    let mut wrong = Vec::new();
    let base = start(sandbox, sandbox.work().join("base"));
    base.write("g", "g\n").write("h", "h\n").commit("more");
    diverged(
        &base,
        |r| {
            r.write("dir/a", "side\n").write("dir/b", "side\n");
            r.write("f", "side\n");
            r.write("g", "side\n").write("h", "side\n");
        },
        |r| {
            r.write("dir/a", "main\n").write("f", "main\n");
            remove(r, "dir/b");
        },
    );
    if sparse {
        base.git(&["sparse-checkout", "set", "--no-cone", "/*", "!/dir/"]);
        base.git(&["config", "sparse.expectFilesOutsideOfPatterns", "true"]);
    }
    for file in ["unedited", "missing"] {
        for squash in [false, true] {
            let name = &format!("{file}-{squash}");
            let repos =
                ["git", "awman"].map(|who| base.copy_to(sandbox.work().join(name).join(who)));
            if !sparse {
                for repo in &repos {
                    repo.git(&["update-index", "--skip-worktree", "dir/a"]);
                    // Another mark that keeps Git from looking at a file.
                    repo.git(&["update-index", "--assume-unchanged", "g"]);
                }
                // Git compares the times of files in seconds.
                next_second();
            }
            for repo in &repos {
                match file {
                    // The sparse checkout has removed it.
                    "unedited" if sparse => drop(repo.write("dir/a", "main\n")),
                    "unedited" => {}
                    _ => drop(std::fs::remove_file(repo.path().join("dir/a"))),
                }
            }
            let [by_git, by_awman] = &repos;
            match squash {
                true => squash_by_git(sandbox, by_git.path()),
                false => {
                    let args = ["merge", "--no-edit", "-m", "Merge side", "side"];
                    try_git(sandbox, by_git.path(), &args)
                }
            };
            match merge(sandbox, by_awman.path(), squash) {
                Err(EngineError::MergeFailed(detail)) if detail.started => {}
                other => wrong.push(format!("{name}: {other:?}")),
            }
            let [expected, found] = repos.each_ref().map(|repo| state(sandbox, repo.path()));
            wrong.extend(differences(name, &expected, &found));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_conflict_in_a_file_marked_skip_worktree_is_as_with_git() {
    let sandbox =
        sandbox("engine::merges::a_conflict_in_a_file_marked_skip_worktree_is_as_with_git");
    compare_skip_worktree(&sandbox, false);
    sandbox.finish();
}

#[test]
fn a_conflict_outside_a_sparse_checkout_is_as_with_git() {
    let sandbox = sandbox("engine::merges::a_conflict_outside_a_sparse_checkout_is_as_with_git");
    compare_skip_worktree(&sandbox, true);
    sandbox.finish();
}

#[test]
fn an_edited_file_marked_skip_worktree_stops_the_merge() {
    let sandbox = sandbox("engine::merges::an_edited_file_marked_skip_worktree_stops_the_merge");
    let repo = start(&sandbox, sandbox.work().join("edited"));
    conflicting(&repo);
    repo.git(&["update-index", "--skip-worktree", "f"]);
    repo.write("f", "local\n");
    let before = state(&sandbox, repo.path());
    let error = failure(merge(&sandbox, repo.path(), false).unwrap_err());
    assert!(!error.started && !error.output.contains("sparse"));
    assert!(
        error.output.contains("'f' not uptodate"),
        "{}",
        error.output
    );
    let differences = differences("edited", &before, &state(&sandbox, repo.path()));
    assert!(differences.is_empty(), "{differences:#?}");
    sandbox.finish();
}

/// A bare repository has no `.git`, but can be someone's only copy as well.
#[test]
fn a_bare_repository_is_never_replaced() {
    let sandbox = sandbox("engine::merges::a_bare_repository_is_never_replaced");
    for (number, (bare, added, reason)) in [
        ("v", "v", "v is a Git repository of its own, or holds one, and the merge would replace it by a file"),
        ("v/deep/store.git", "v", "v is a Git repository of its own, or holds one, and the merge would replace it by a file"),
        ("v", "v/HEAD", "v/HEAD belongs to the Git repository v, and the merge would replace it by a file"),
        ("v", "v/HEAD/x", "v/HEAD belongs to the Git repository v, and the merge would replace it by a directory with v/HEAD/x"),
    ]
    .into_iter()
    .enumerate()
    {
        let repo = start(&sandbox, sandbox.work().join(format!("{number}")));
        repo.write("a", "a\n").write(".gitignore", "/v/\n");
        repo.commit("ignore");
        side_from_index(&repo, &[], &[added]);
        let bare = repo.path().join(bare);
        repo.git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        let before = state(&sandbox, repo.path());
        for squash in [false, true] {
            let error = failure(merge(&sandbox, repo.path(), squash).expect_err(added));
            assert!(!error.started);
            assert_eq!(
                error.output,
                format!("error: {reason}. Move it out of the way, then merge again.")
            );
            let wrong = differences(added, &before, &state(&sandbox, repo.path()));
            assert!(wrong.is_empty(), "{wrong:#?}");
        }
    }

    #[cfg(unix)]
    for linked in ["objects", "refs"] {
        let repo = start(&sandbox, sandbox.work().join(linked));
        repo.write("a", "a\n").write(".gitignore", "/v/\n");
        repo.commit("ignore");
        side_from_index(&repo, &[], &["v/HEAD"]);
        let bare = repo.path().join("v");
        repo.git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        let elsewhere = sandbox.work().join(format!("{linked} elsewhere"));
        std::fs::rename(bare.join(linked), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, bare.join(linked)).unwrap();
        let error = failure(merge(&sandbox, repo.path(), false).expect_err(linked));
        let reason = "v/HEAD belongs to the Git repository v";
        assert!(error.output.contains(reason), "{}", error.output);
    }

    // One that is tracked is in the history of the outer repository.
    let repo = start(&sandbox, sandbox.work().join("tracked"));
    let tracked = [
        "fixture.git/HEAD",
        "fixture.git/objects/o",
        "fixture.git/refs/r",
    ];
    for path in tracked {
        repo.write(path, "tracked\n");
    }
    repo.write("a", "a\n").commit("fixture");
    side_from_index(&repo, &tracked, &["fixture.git"]);
    merge(&sandbox, repo.path(), false).unwrap();
    assert!(repo.path().join("fixture.git").is_file());
    sandbox.finish();
}

#[test]
fn a_finished_merge_removes_what_an_earlier_one_left() {
    let sandbox = sandbox("engine::merges::a_finished_merge_removes_what_an_earlier_one_left");
    for kind in ["forward", "merge commit", "up to date"] {
        let mut states = Vec::new();
        for who in ["git", "awman"] {
            let repo = start(&sandbox, sandbox.work().join(format!("{kind}/{who}")));
            match kind {
                "forward" => {
                    repo.create_branch("side").checkout("side");
                    repo.write("s", "s\n").commit("on side");
                    repo.checkout("main");
                }
                "merge commit" => mergeable(&repo),
                _ => {
                    repo.create_branch("side");
                }
            }
            let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
            for name in ["MERGE_MSG", "MERGE_MODE", "MERGE_RR", "AUTO_MERGE"] {
                let path = repo.path().join(".git").join(name);
                std::fs::write(path, format!("{tree}\n")).unwrap();
            }
            if who == "git" {
                let args = ["merge", "--no-edit", "-m", "Merge side", "side"];
                try_git(&sandbox, repo.path(), &args).assert_success();
            } else {
                merge(&sandbox, repo.path(), false).unwrap();
            }
            let mut state = state(&sandbox, repo.path());
            state.remove("state ORIG_HEAD");
            states.push(state);
        }
        assert!(!states[0].contains_key("state MERGE_MSG"));
        let wrong = differences(kind, &states[0], &states[1]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
    sandbox.finish();
}

fn compare_merge_ff(sandbox: &TestSandbox, forward: bool) {
    let base = start(sandbox, sandbox.work().join("base"));
    match forward {
        true => ahead(&base),
        false => mergeable(&base),
    }
    let mut wrong = Vec::new();
    let settings = [
        "false", "No", "OFF", "0", "00", "", "true", "yes", "2", "only", "Only", "later",
    ];
    for (number, setting) in settings.iter().enumerate() {
        let [by_git, by_awman] = ["git", "awman"].map(|who| {
            let repo = base.copy_to(sandbox.work().join(format!("{number}-{who}")));
            repo.git(&["config", "merge.ff", setting]);
            let merged = match who {
                "git" => try_git(sandbox, repo.path(), &["merge", "--no-edit", "side"])
                    .exit
                    .success(),
                _ => merge(sandbox, repo.path(), false).is_ok(),
            };
            let parents = repo.git(&["log", "-1", "--format=%P"]);
            (merged, parents.split(' ').count())
        });
        if by_git != by_awman {
            wrong.push(format!("{setting:?}: {by_git:?}, {by_awman:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn merge_ff_is_read_as_git_reads_it() {
    let sandbox = sandbox("engine::merges::merge_ff_is_read_as_git_reads_it");
    compare_merge_ff(&sandbox, false);
    sandbox.finish();
}

#[test]
fn merge_ff_is_read_as_git_reads_it_for_a_fast_forward() {
    let sandbox = sandbox("engine::merges::merge_ff_is_read_as_git_reads_it_for_a_fast_forward");
    compare_merge_ff(&sandbox, true);
    sandbox.finish();
}
