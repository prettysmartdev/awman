//! `engine::merge`: awman computes merges without the work tree. The commit,
//! the index, the files and, after a conflict, the state of the merge are those
//! that `git merge` leaves.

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

/// Run Git with the same environment as the engine; it may fail.
fn try_git(sandbox: &TestSandbox, dir: &Path, args: &[&str]) -> Output {
    sandbox
        .command("git")
        .args(args)
        .current_dir(dir)
        .label("git merge comparison")
        .run()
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
        ("branch", &["rev-parse", "--symbolic-full-name", "HEAD"]),
        (
            "commit",
            &["log", "-1", "--format=%T %P|%an %ae|%cn %ce|%B|"],
        ),
        ("reflog", &["log", "-g", "--format=%gs", "HEAD"]),
        ("stash", &["stash", "list"]),
    ] {
        found.insert(name.into(), git(sandbox, dir, args));
    }
    let git_dir = dir.join(git(sandbox, dir, &["rev-parse", "--git-dir"]));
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

type Build = fn(&Repo);
/// Each builds `side` and leaves `main` checked out, with local changes if any.
const CASES: &[(&str, Build)] = &[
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
    ("odd names", |r| {
        diverged(
            r,
            |r| {
                r.write("a \"b\" c", "side").write("ü ✓", "side");
            },
            |r| {
                r.write("a \"b\" c", "main").write("ü ✓", "main");
            },
        )
    }),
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
/// Both conflicts are then resolved and concluded, or aborted.
#[test]
fn a_merge_gives_what_git_merge_gives() {
    let sandbox = sandbox("engine::merges::a_merge_gives_what_git_merge_gives");
    let engine = engine(&sandbox);
    let (mut conflicts, mut wrong) = (0, Vec::new());
    for (number, (name, build)) in CASES.iter().enumerate() {
        for squash in [false, true] {
            if squash && *name == "merge.ff off" {
                // `git merge` refuses the two together.
                continue;
            }
            let name = &format!("{name}, squash: {squash}");
            let dir = |who: &str| sandbox.work().join(format!("{number}-{squash}-{who}/repo"));
            let (expected, found) = (start(&sandbox, dir("git")), start(&sandbox, dir("awman")));
            build(&expected);
            build(&found);
            let before = state(&sandbox, found.path());
            wrong.extend(differences(
                name,
                &state(&sandbox, expected.path()),
                &before,
            ));

            let args = ["merge", "--no-edit", "-m", "Merge side", "side"];
            let by_git = match squash {
                true => squash_by_git(&sandbox, expected.path()),
                false => try_git(&sandbox, expected.path(), &args),
            };
            let mut sink = sink();
            let result = engine.merge_branch_logged(
                found.path(),
                "side",
                Path::new("worktree"),
                squash,
                &mut sink,
            );
            assert_eq!(result.is_ok(), by_git.exit.success(), "{name}: {result:?}");
            let mut expected_state = state(&sandbox, expected.path());
            let mut found_state = state(&sandbox, found.path());
            if found_state["reflog"] == before["reflog"]
                && !found_state.contains_key("state MERGE_MSG")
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
            let sorted = |text: &str| {
                let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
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
            }

            // Conclude one of them, in both repositories.
            for repo in [&expected, &found] {
                for path in &unmerged {
                    let args = ["--literal-pathspecs", "rm", "-q", "-f", "--cached"];
                    repo.git(&[&args[..], &["--sparse", path]].concat());
                }
                repo.write("resolved", "resolved\n");
                repo.git(&["add", "--sparse", "resolved"]);
                let message = squash.then_some("Implement side");
                engine
                    .commit_merge_logged(repo.path(), message, &mut sink)
                    .unwrap();
            }
            let concluded = state(&sandbox, found.path());
            wrong.extend(differences(
                name,
                &state(&sandbox, expected.path()),
                &concluded,
            ));
            let parents = git(&sandbox, found.path(), &["log", "-1", "--format=%P"]);
            assert_eq!(parents.split(' ').count(), if squash { 1 } else { 2 });

            // And abort another.
            if squash {
                continue;
            }
            let aborted = start(&sandbox, dir("aborted"));
            build(&aborted);
            let result = engine.merge_branch_logged(
                aborted.path(),
                "side",
                Path::new("worktree"),
                squash,
                &mut sink,
            );
            failure(result.unwrap_err());
            aborted.git(&["merge", "--abort"]);
            let mut after = state(&sandbox, aborted.path());
            after.remove("state ORIG_HEAD");
            let mut before = before;
            before.remove("state ORIG_HEAD");
            // `git reset --merge` adds an entry.
            for state in [&mut before, &mut after] {
                state.remove("reflog");
                state.remove("state MERGE_RR");
            }
            if !name.starts_with("outside a sparse") {
                wrong.extend(differences(name, &before, &after));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(conflicts > 20, "only {conflicts} conflicts");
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

#[test]
fn a_remote_branch_is_merged_with_gits_own_message() {
    let sandbox = sandbox("engine::merges::a_remote_branch_is_merged_with_gits_own_message");
    let engine = engine(&sandbox);
    let target = "refs/remotes/origin/side";
    let mut wrong = Vec::new();
    for (number, (case, build)) in CASES.iter().enumerate() {
        // Few cases are enough for the name of the target in the message.
        let branches = ["main", "work"];
        for branch in &branches[..if number < 3 { 2 } else { 1 }] {
            let name = &format!("{case} into {branch}");
            let dir = |who: &str| sandbox.work().join(format!("{number}-{branch}-{who}/repo"));
            let (expected, found) = (start(&sandbox, dir("git")), start(&sandbox, dir("awman")));
            for repo in [&expected, &found] {
                build(repo);
                remote_side(repo);
                if *branch == "work" {
                    repo.git(&["branch", "-m", "work"]);
                }
            }
            let before = state(&sandbox, found.path());
            let args = ["merge", "--no-ff", "--no-edit", target];
            let by_git = try_git(&sandbox, expected.path(), &args);
            let id = identity(&sandbox, found.path());
            let result = engine.merge_ref_logged(found.path(), "side", &id, &mut sink());
            assert_eq!(result.is_ok(), by_git.exit.success(), "{name}: {result:?}");
            let mut found_state = state(&sandbox, found.path());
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
                    let mut expected = state(&sandbox, expected.path());
                    if up_to_date {
                        expected.remove("state ORIG_HEAD");
                    }
                    wrong.extend(differences(name, &expected, &found_state));
                }
                Err(error) => {
                    let paths = try_git(
                        &sandbox,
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
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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

        // Control: plain Git does run the filter here.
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
#[test]
fn merge_options_of_the_repository_do_not_change_a_merge() {
    let sandbox = sandbox("engine::merges::merge_options_of_the_repository_do_not_change_a_merge");
    let note = sandbox.root().join("note");
    std::fs::write(&note, "a file of the host\n").unwrap();
    let from_file = format!("-F {}", note.display().to_string().replace('\\', "/"));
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
        for squash in [false, true] {
            for forward in [false, true] {
                let build = |who: &str| {
                    let name = format!("{number}-{squash}-{forward}-{who}/repo");
                    let repo = start(&sandbox, sandbox.work().join(name));
                    if forward {
                        repo.create_branch("side").checkout("side");
                        repo.write("s", "s\n").commit("on side");
                        repo.checkout("main");
                    } else {
                        mergeable(&repo);
                    }
                    repo
                };
                let (expected, found) = (build("plain"), build("options"));
                merge(&sandbox, expected.path(), squash).unwrap();
                found.git(&["config", "branch.main.mergeOptions", options]);
                let name = &format!("{options}, squash: {squash}, forward: {forward}");
                if let Err(error) = merge(&sandbox, found.path(), squash) {
                    wrong.push(format!("{name}: {error}"));
                }
                let expected = state(&sandbox, expected.path());
                assert!(expected.contains_key("file s"));
                let found = state(&sandbox, found.path());
                wrong.extend(differences(name, &expected, &found));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    sandbox.finish();
}

#[test]
fn a_merge_that_would_overwrite_something_changes_nothing() {
    let sandbox = sandbox("engine::merges::a_merge_that_would_overwrite_something_changes_nothing");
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
    for (obstacle, named, block) in obstacles {
        for forward in [false, true] {
            for kind in ["merge", "squash", "remote"] {
                let name = &format!("{obstacle}, forward: {forward}, {kind}");
                let repo = start(&sandbox, sandbox.work().join(name.replace(' ', "-")));
                if forward {
                    repo.create_branch("side").checkout("side");
                    repo.write("s", "s\n").write("f", "side\n");
                    repo.commit("on side");
                    repo.checkout("main");
                } else {
                    mergeable(&repo);
                }
                repo.git(&["update-ref", "refs/remotes/origin/side", "side"]);
                block(&repo);
                let before = state(&sandbox, repo.path());
                let error = match kind {
                    "remote" => engine(&sandbox)
                        .merge_ref_logged(
                            repo.path(),
                            "side",
                            &identity(&sandbox, repo.path()),
                            &mut sink(),
                        )
                        .unwrap_err()
                        .to_string(),
                    _ => {
                        failure(merge(&sandbox, repo.path(), kind == "squash").unwrap_err()).output
                    }
                };
                assert!(
                    error.contains("would be overwritten by merge"),
                    "{name}: {error}"
                );
                for path in *named {
                    let line = format!("\t{path}");
                    assert!(error.lines().any(|l| l == line), "{name}: {error}");
                }
                let wrong = differences(name, &before, &state(&sandbox, repo.path()));
                assert!(wrong.is_empty(), "{wrong:#?}");
            }
        }
    }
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
