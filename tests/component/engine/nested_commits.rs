//! `engine::nested_commits`: which commit of a submodule awman records. It
//! reads that from the submodule's Git directory itself, agrees with Git, and
//! keeps the entry of the index for every layout that it doesn't read.

use super::leftovers::{base, private, sandbox, warnings};
#[cfg(unix)]
use super::leftovers::{with_submodule, Marker};
use super::live_commits::{commit_in, engine, git, sink};
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::Path;

/// `<mode> <object>` of a path in the index.
fn staged(sandbox: &TestSandbox, dir: &Path, path: &str) -> String {
    let entry = git(sandbox, dir, &["ls-files", "--stage", "--", path]);
    entry.split(" 0\t").next().unwrap().to_owned()
}

/// Whether Git reports the submodule `nest` as being at another commit.
fn git_sees_another_commit(sandbox: &TestSandbox, dir: &Path) -> bool {
    let args = ["status", "--porcelain", "--ignore-submodules=dirty"];
    let output = sandbox.command("git").args(args).current_dir(dir).run();
    output.assert_success();
    output.stdout_text().lines().any(|line| line == " M nest")
}

/// Commit twice, with another commit in the submodule in between, and compare
/// with what Git says each time.
fn assert_agrees_with_git(sandbox: &TestSandbox, layout: &str, dir: &Path) {
    let nest = dir.join("nest");
    let next = ["commit", "-q", "--allow-empty", "-m", "next"];
    for moved in [false, true] {
        if moved {
            git(sandbox, &nest, &next);
            git(sandbox, &nest, &["pack-refs", "--all"]);
            git(sandbox, &nest, &next);
        }
        for packed in [false, true] {
            if packed {
                git(sandbox, &nest, &next);
                git(sandbox, &nest, &["pack-refs", "--all"]);
            }
            let expected = git(sandbox, &nest, &["rev-parse", "HEAD"]);
            let before = staged(sandbox, dir, "nest");
            let changed = git_sees_another_commit(sandbox, dir);
            assert_eq!(changed, moved || packed, "{layout}");
            std::fs::write(dir.join("new"), format!("{moved} {packed}")).unwrap();
            let warnings = commit_in(sandbox, dir).unwrap();
            assert_eq!(warnings.len(), 1, "{layout}: {warnings:?}");
            assert!(!warnings[0].contains("could not read"), "{warnings:?}");
            let after = staged(sandbox, dir, "nest");
            assert_eq!(after != before, changed, "{layout}");
            assert_eq!(after, format!("160000 {expected}"), "{layout}");
            assert!(!git_sees_another_commit(sandbox, dir), "{layout}");
        }
    }
}

/// A repository `name` with the submodule `nest`.
fn with_nest<'a>(sandbox: &'a TestSandbox, name: &str) -> (Repo<'a>, Repo<'a>) {
    let top = RepoBuilder::new(sandbox, name).file("a", "a").init();
    let nest = RepoBuilder::at(sandbox, top.path().join("nest"))
        .file("f", "f")
        .init();
    top.commit("record nest");
    (top, nest)
}

/// For each kind of `HEAD`, with the submodule's Git directory inside it or, if
/// `absorbed`, in that of the outer repository.
fn assert_layouts_agree_with_git(sandbox: &TestSandbox, absorbed: bool) {
    let layouts: [(&str, &[&[&str]]); 4] = [
        ("branch", &[]),
        ("slashes", &[&["checkout", "-q", "-b", "a/deep/branch"]]),
        ("detached", &[&["checkout", "-q", "--detach"]]),
        (
            "symbolic",
            &[
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
                &["symbolic-ref", "HEAD", "refs/heads/alias"],
            ],
        ),
    ];
    for (layout, commands) in layouts {
        let (top, nest) = with_nest(sandbox, layout);
        for args in commands {
            nest.git(args);
        }
        if absorbed {
            top.write(
                ".gitmodules",
                "[submodule \"a/name\"]\n\tpath = nest\n\turl = ./x\n",
            );
            top.git(&["submodule", "absorbgitdirs"]);
            assert!(nest.path().join(".git").is_file());
            assert!(top.path().join(".git/modules/a/name/HEAD").is_file());
        }
        assert_agrees_with_git(sandbox, layout, top.path());
    }
}

#[test]
fn the_recorded_commit_is_the_one_that_git_sees() {
    let sandbox = sandbox("engine::nested_commits::the_recorded_commit_is_the_one_that_git_sees");
    assert_layouts_agree_with_git(&sandbox, false);
    sandbox.finish();
}

#[test]
fn the_recorded_commit_of_an_absorbed_submodule_is_the_one_that_git_sees() {
    let sandbox = sandbox(
        "engine::nested_commits::the_recorded_commit_of_an_absorbed_submodule_is_the_one_that_git_sees",
    );
    assert_layouts_agree_with_git(&sandbox, true);
    sandbox.finish();
}

#[test]
fn a_repository_with_sha256_objects_is_read_too() {
    let sandbox = sandbox("engine::nested_commits::a_repository_with_sha256_objects_is_read_too");
    let top = sandbox.work().join("top");
    let nest = top.join("nest");
    for dir in [&nest, &top] {
        std::fs::create_dir_all(dir).unwrap();
        git(&sandbox, dir, &["init", "-q", "--object-format=sha256"]);
        std::fs::write(dir.join("f"), "f").unwrap();
        git(&sandbox, dir, &["add", "-A"]);
        git(&sandbox, dir, &["commit", "-q", "-m", "first"]);
    }
    assert_eq!(staged(&sandbox, &top, "nest").len(), "160000 ".len() + 64);
    assert_agrees_with_git(&sandbox, "sha256", &top);
    sandbox.finish();
}

/// Git keeps the submodules of a linked worktree in the worktree's own
/// directory below `.git/worktrees`.
#[test]
fn a_submodule_of_a_linked_worktree_is_read() {
    let sandbox = sandbox("engine::nested_commits::a_submodule_of_a_linked_worktree_is_read");
    let source = RepoBuilder::new(&sandbox, "source").file("f", "f").init();
    let top = RepoBuilder::new(&sandbox, "top").file("a", "a").init();
    let submodule = |dir: &Path, args: &[&str]| {
        let args = [
            &["-c", "protocol.file.allow=always", "submodule", "-q"],
            args,
        ]
        .concat();
        git(&sandbox, dir, &args);
    };
    let url = source.path().to_str().unwrap();
    submodule(top.path(), &["add", "--name", "mod", url, "nest"]);
    top.commit("a submodule");
    let linked = top.worktree("linked", "linked");
    submodule(&linked, &["update", "--init"]);
    let modules = top.path().join(".git/worktrees/linked/modules/mod");
    assert!(modules.join("HEAD").is_file());
    for dir in [top.path(), &linked] {
        assert_agrees_with_git(&sandbox, "linked", dir);
    }
    sandbox.finish();
}

/// Each way to commit or stage, for a submodule with a new commit and a
/// configuration that names programs.
#[cfg(unix)]
#[test]
fn every_way_to_commit_records_a_new_commit_and_starts_nothing() {
    let sandbox = sandbox(
        "engine::nested_commits::every_way_to_commit_records_a_new_commit_and_starts_nothing",
    );
    let marker = Marker::new(&sandbox);
    let (repo, sub) = with_submodule(&sandbox, &marker);
    let ways: [(&str, &dyn Fn()); 3] = [
        ("commit_all_logged", &|| {
            commit_in(&sandbox, repo.path()).unwrap();
        }),
        ("commit_leftovers", &|| {
            private(&sandbox, repo.path())
                .commit_leftovers("work", &mut sink())
                .unwrap();
        }),
        ("stage_paths_logged", &|| {
            let mut sink = sink();
            engine(&sandbox)
                .stage_paths_logged(repo.path(), &["sub".into()], &mut sink)
                .unwrap();
            assert_eq!(warnings(&sink).len(), 1);
            repo.git(&["commit", "-q", "-m", "staged"]);
        }),
    ];
    for (way, commit) in ways {
        let before = repo.head();
        sub.git(&["commit", "-q", "--allow-empty", "-m", way]);
        let expected = sub.head();
        let _ = std::fs::remove_file(&marker.file);
        commit();
        if way != "stage_paths_logged" {
            marker.assert_not_run();
        }
        // Only the submodule changed, and there is a commit.
        assert_eq!(repo.git(&["rev-parse", "HEAD~1"]), before, "{way}");
        let tree = repo.git(&["ls-tree", "HEAD", "sub"]);
        assert_eq!(tree, format!("160000 commit {expected}\tsub"), "{way}");
    }
    sandbox.finish();
}

/// The commit in a Git directory outside the work tree, which awman does not read.
#[cfg(unix)]
const HOST_COMMIT: &str = "abababababababababababababababababababab";

/// What of a submodule has a layout that awman doesn't read.
#[cfg(unix)]
#[derive(Clone, Copy)]
enum Unread {
    /// Where its Git directory is.
    GitDirectory,
    /// Something in there that is a link or of another format.
    Contents,
    /// What `HEAD` or the branch says.
    Head,
}

#[cfg(unix)]
fn assert_entry_is_kept(sandbox: &TestSandbox, unread: Unread) {
    use std::os::unix::fs::symlink;
    // A Git directory outside.
    let host = sandbox.root().join("host");
    std::fs::create_dir_all(host.join("refs/heads")).unwrap();
    std::fs::create_dir(host.join("objects")).unwrap();
    std::fs::write(host.join("HEAD"), format!("{HOST_COMMIT}\n")).unwrap();
    std::fs::write(host.join("refs/heads/main"), format!("{HOST_COMMIT}\n")).unwrap();
    let packed = format!("{HOST_COMMIT} refs/heads/main\n");
    std::fs::write(host.join("packed-refs"), packed).unwrap();
    let host = host.as_path();

    let replace = |path: &Path| {
        // The old one is only moved, out of the repository.
        if path.symlink_metadata().is_ok() {
            let kept = tempfile::Builder::new()
                .prefix("kept-")
                .tempdir_in(sandbox.root())
                .unwrap();
            std::fs::rename(path, kept.keep().join("old")).unwrap();
        }
    };
    let link = |path: &Path, target: &Path| {
        replace(path);
        symlink(target, path).unwrap();
    };
    let gitdir = |nest: &Path, target: &str| {
        replace(&nest.join(".git"));
        std::fs::write(nest.join(".git"), format!("gitdir: {target}\n")).unwrap();
    };
    let head = |nest: &Path, text: &str| std::fs::write(nest.join(".git/HEAD"), text).unwrap();
    let absolute = host.to_str().unwrap();

    type Case<'a> = (&'a str, &'a str, &'a dyn Fn(&Path));
    let outside = "outside this repository";
    let layout = "unexpected layout";
    let cases: &[Case] = &[
        ("absolute", outside, &|nest| gitdir(nest, absolute)),
        ("relative", outside, &|nest| gitdir(nest, "../../../host")),
        ("through-modules", outside, &|nest| {
            gitdir(nest, "../.git/modules/x/../../../../../host")
        }),
        ("own-git-dir", outside, &|nest| gitdir(nest, "../.git")),
        ("beside-modules", outside, &|nest| {
            gitdir(nest, "../.git/modules-x")
        }),
        ("no-gitdir-line", layout, &|nest| {
            replace(&nest.join(".git"));
            std::fs::write(nest.join(".git"), "nothing").unwrap();
        }),
        ("module-link", layout, &|nest| {
            gitdir(nest, "../.git/modules/x");
            let modules = nest.join("../.git/modules");
            std::fs::create_dir_all(&modules).unwrap();
            symlink(host, modules.join("x")).unwrap();
        }),
        ("modules-link", layout, &|nest| {
            gitdir(nest, "../.git/modules/host");
            symlink(sandbox.root(), nest.join("../.git/modules")).unwrap();
        }),
        ("git-link", layout, &|nest| link(&nest.join(".git"), host)),
        ("head-link", layout, &|nest| {
            link(&nest.join(".git/HEAD"), &host.join("HEAD"))
        }),
        ("ref-link", layout, &|nest| {
            link(
                &nest.join(".git/refs/heads/main"),
                &host.join("refs/heads/main"),
            )
        }),
        ("heads-link", layout, &|nest| {
            link(&nest.join(".git/refs/heads"), &host.join("refs/heads"))
        }),
        // Also not taken from packed-refs instead.
        ("heads-link-packed", layout, &|nest| {
            std::fs::copy(host.join("packed-refs"), nest.join(".git/packed-refs")).unwrap();
            link(&nest.join(".git/refs/heads"), &host.join("refs/heads"));
        }),
        ("packed-link", layout, &|nest| {
            replace(&nest.join(".git/refs/heads/main"));
            link(&nest.join(".git/packed-refs"), &host.join("packed-refs"));
        }),
        ("refs-link", layout, &|nest| {
            link(&nest.join(".git/refs"), &host.join("refs"))
        }),
        ("reftable", "reftable", &|nest| {
            std::fs::create_dir(nest.join(".git/reftable")).unwrap()
        }),
        ("commondir", "linked worktree", &|nest| {
            std::fs::write(nest.join(".git/commondir"), absolute).unwrap()
        }),
        ("garbage", layout, &|nest| head(nest, "\0garbage\u{1}\n")),
        ("empty", layout, &|nest| head(nest, "")),
        ("short", "object format", &|nest| head(nest, "abcd\n")),
        ("zero", layout, &|nest| head(nest, &"0".repeat(40))),
        ("ref-outside", layout, &|nest| {
            head(nest, "ref: refs/../../../../host/HEAD\n")
        }),
        ("ref-absolute", layout, &|nest| {
            head(nest, &format!("ref: {absolute}/HEAD\n"))
        }),
        ("ref-not-refs", layout, &|nest| {
            head(nest, "ref: ORIG_HEAD\n")
        }),
        ("ref-loop", "symbolic refs", &|nest| {
            std::fs::write(nest.join(".git/refs/heads/main"), "ref: refs/heads/main\n").unwrap()
        }),
        ("unborn", "no commit", &|nest| {
            head(nest, "ref: refs/heads/none\n")
        }),
        ("fifo", layout, &|nest| {
            let main = nest.join(".git/refs/heads/main");
            replace(&main);
            let output = sandbox.command("mkfifo").arg(&main).run();
            output.assert_success();
        }),
        ("large-head", "too large", &|nest| {
            head(nest, &" ".repeat(9 << 10))
        }),
        ("large-packed-refs", "too large", &|nest| {
            replace(&nest.join(".git/refs/heads/main"));
            let packed = nest.join(".git/packed-refs");
            std::fs::copy(host.join("packed-refs"), &packed).unwrap();
            let file = std::fs::File::options().write(true).open(packed).unwrap();
            // A hole: no such space is used.
            file.set_len((64 << 20) + 1).unwrap();
        }),
    ];
    let (git_dirs, others) = cases.split_at(9);
    let (links, heads) = others.split_at(8);
    let cases = match unread {
        Unread::GitDirectory => git_dirs,
        Unread::Contents => links,
        Unread::Head => heads,
    };
    let (base, nest) = with_nest(sandbox, "base");
    nest.git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
    let before = staged(sandbox, base.path(), "nest");
    for (name, reason, change) in cases {
        let top = base.copy_to(sandbox.work().join(name));
        change(&top.path().join("nest"));

        let leftovers = {
            let mut sink = sink();
            private(sandbox, top.path())
                .commit_leftovers("work", &mut sink)
                // Push-back refuses any link in the clone's Git directory.
                .map(|()| warnings(&sink))
        };
        let live = commit_in(sandbox, top.path()).unwrap();
        for warnings in [Some(live), leftovers.ok()].into_iter().flatten() {
            assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
            let expected = "submodule nest: awman could not read which commit is checked out";
            assert!(warnings[0].starts_with(expected), "{name}: {warnings:?}");
            assert!(warnings[0].contains(reason), "{name}: {warnings:?}");
        }
        assert_eq!(staged(sandbox, top.path(), "nest"), before, "{name}");
        let tree = top.git(&["ls-tree", "HEAD", "nest"]);
        assert!(!tree.contains(HOST_COMMIT), "{name}: {tree}");
    }
}

#[cfg(unix)]
#[test]
fn a_git_directory_at_another_place_keeps_the_entry_of_the_index() {
    let sandbox = sandbox(
        "engine::nested_commits::a_git_directory_at_another_place_keeps_the_entry_of_the_index",
    );
    assert_entry_is_kept(&sandbox, Unread::GitDirectory);
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_git_directory_that_awman_does_not_read_keeps_the_entry_of_the_index() {
    let sandbox = sandbox("engine::nested_commits::a_git_directory_that_awman_does_not_read_keeps_the_entry_of_the_index");
    assert_entry_is_kept(&sandbox, Unread::Contents);
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_head_that_awman_does_not_read_keeps_the_entry_of_the_index() {
    let sandbox = sandbox(
        "engine::nested_commits::a_head_that_awman_does_not_read_keeps_the_entry_of_the_index",
    );
    assert_entry_is_kept(&sandbox, Unread::Head);
    sandbox.finish();
}

/// Control for the layouts above: with the same files at the place where Git
/// keeps them, the commit is read.
#[test]
fn the_same_files_below_modules_are_read() {
    let sandbox = sandbox("engine::nested_commits::the_same_files_below_modules_are_read");
    let (top, nest) = with_nest(&sandbox, "top");
    let module = top.path().join(".git/modules/x");
    std::fs::create_dir_all(module.parent().unwrap()).unwrap();
    std::fs::rename(nest.path().join(".git"), &module).unwrap();
    let commit = "cd".repeat(20);
    std::fs::write(module.join("HEAD"), format!("{commit}\n")).unwrap();
    // Git for Windows writes neither `\\?\` nor backslashes.
    let absolute = module.canonicalize().unwrap();
    let absolute = absolute.to_str().unwrap();
    let absolute = match cfg!(windows) {
        true => absolute.trim_start_matches(r"\\?\").replace('\\', "/"),
        false => absolute.to_owned(),
    };
    for target in ["../.git/modules/x", &absolute] {
        std::fs::write(nest.path().join(".git"), format!("gitdir: {target}\n")).unwrap();
        let mut sink = sink();
        engine(&sandbox)
            .stage_paths_logged(top.path(), &["nest".into()], &mut sink)
            .unwrap();
        assert!(!warnings(&sink)[0].contains("could not read"));
        let entry = staged(&sandbox, top.path(), "nest");
        assert_eq!(entry, format!("160000 {commit}"), "{target}");
        top.git(&["reset", "-q"]);
    }
    sandbox.finish();
}

#[test]
fn a_repository_that_the_index_does_not_know_stays_out_and_is_no_error() {
    let sandbox = sandbox(
        "engine::nested_commits::a_repository_that_the_index_does_not_know_stays_out_and_is_no_error",
    );
    let top = base(&sandbox);
    RepoBuilder::at(&sandbox, top.path().join("nest"))
        .file("f", "f")
        .init();
    let head = top.head();
    let warnings = commit_in(&sandbox, top.path()).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("nest/ is a Git repository of its own"));
    assert_eq!(top.head(), head);
    assert_eq!(top.git(&["status", "--porcelain"]), "?? nest/");
    sandbox.finish();
}
