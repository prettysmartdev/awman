//! `engine::leftovers`: committing what an agent left in its clone. awman
//! reads the files itself, and host Git never runs in a nested repository.

use crate::support;
use awman::data::config::env::EnvSnapshot;
use awman::data::message::{MessageLevel, RecordingMessageSink};
use awman::engine::error::EngineError;
use awman::engine::git::remote_push::{LeaseGitGuard, RemotePushGit};
use awman::engine::git::GitEngine;
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::path::{Path, PathBuf};

/// Recorded only; nothing here fetches or pushes.
const URL: &str = "https://git.example/unused.git";

pub(super) fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

pub(super) fn base(sandbox: &TestSandbox) -> Repo<'_> {
    RepoBuilder::new(sandbox, "repo")
        .file("a.txt", "a")
        .file("b.txt", "b")
        .file(".gitignore", "ignored\n")
        .init()
}

pub(super) fn private(sandbox: &TestSandbox, repo: &Path) -> RemotePushGit {
    GitEngine::with_env(support::env_snapshot(sandbox))
        .isolate_remote_push(repo, URL)
        .unwrap()
}

fn lease_guard() -> LeaseGitGuard {
    LeaseGitGuard {
        cancel: Default::default(),
        expiry: None,
        deadline: awman_time::Utc::now() + awman_time::Duration::hours(1),
    }
}

/// Commit the leftovers of `repo` and return the warnings.
fn commit(sandbox: &TestSandbox, repo: &Path) -> Vec<String> {
    commit_with(&private(sandbox, repo)).unwrap()
}

fn commit_with(git: &RemotePushGit) -> Result<Vec<String>, EngineError> {
    let mut sink = RecordingMessageSink::new();
    git.commit_leftovers("leftovers", &mut sink)?;
    Ok(warnings(&sink))
}

pub(super) fn warnings(sink: &RecordingMessageSink) -> Vec<String> {
    sink.all()
        .into_iter()
        .filter(|message| message.level == MessageLevel::Warning)
        .map(|message| message.text)
        .collect()
}

/// `<mode> <path>` of every entry of `HEAD`.
pub(super) fn committed(repo: &Repo<'_>) -> Vec<String> {
    repo.git(&["ls-tree", "-r", "-z", "HEAD"])
        .split('\0')
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(fields, path)| format!("{} {path}", fields.split(' ').next().unwrap()))
        .collect()
}

fn entry(repo: &Repo<'_>, revision: &str, path: &str) -> String {
    repo.git(&["ls-tree", revision, "--", path])
}

/// The exact content of a committed file; `Repo::git` trims its output.
pub(super) fn show(sandbox: &TestSandbox, repo: &Repo<'_>, path: &str) -> String {
    let output = sandbox
        .command("git")
        .args(["cat-file", "blob", &format!("HEAD:{path}")])
        .current_dir(repo.path())
        .run();
    output.assert_success();
    output.stdout_text()
}

/// A private directory whose Git is a script: `cases` are the arms of a
/// `case` over its arguments, and anything else goes to the real Git.
#[cfg(unix)]
fn private_with_git(sandbox: &TestSandbox, repo: &Path, cases: &str) -> RemotePushGit {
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
    let env = EnvSnapshot::from_full_env(env).with_invocation(sandbox.work(), vec!["awman".into()]);
    GitEngine::with_env(env)
        .isolate_remote_push(repo, URL)
        .unwrap()
}

#[cfg(unix)]
pub(super) fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A program that only records that it ran, in a file of the sandbox.
#[cfg(unix)]
pub(super) struct Marker {
    pub(super) file: PathBuf,
    program: String,
    hooks: PathBuf,
}

#[cfg(unix)]
impl Marker {
    pub(super) fn new(sandbox: &TestSandbox) -> Self {
        let file = sandbox.root().join("marker");
        let program = sandbox.root().join("programs/record");
        let hooks = sandbox.root().join("programs/hooks");
        let body = format!("echo \"$0\" >> '{}'\ncat 2>&-", file.display());
        script(&program, &body);
        for hook in ["pre-commit", "post-commit", "post-index-change"] {
            script(&hooks.join(hook), &body);
        }
        let program = program.display().to_string();
        Self {
            file,
            program,
            hooks,
        }
    }

    /// Name the program wherever the repository's own configuration can.
    fn configure(&self, repo: &Repo<'_>) {
        for key in [
            "filter.record.clean",
            "filter.record.smudge",
            "core.fsmonitor",
            "core.pager",
            "core.editor",
            "core.sshCommand",
            "core.alternateRefsCommand",
            "diff.external",
            "diff.record.textconv",
            "gpg.program",
        ] {
            repo.git(&["config", key, &self.program]);
        }
        let hooks = self.hooks.to_str().unwrap();
        repo.git(&["config", "core.hooksPath", hooks]);
    }

    /// A repository with a filtered file that has other content of the same
    /// size, so that Git has to run the filter to compare it.
    pub(super) fn nested<'a>(&self, sandbox: &'a TestSandbox, name: &str) -> Repo<'a> {
        let nested = RepoBuilder::new(sandbox, name)
            .file(".gitattributes", "*.txt filter=record diff=record\n")
            .file("work.txt", "old")
            .init();
        self.configure(&nested);
        nested.write("work.txt", "new");
        nested.git(&["status", "--porcelain"]);
        self.assert_ran_and_reset();
        nested
    }

    /// Record the nested repository `name` as a submodule in a commit of
    /// `repo`. Its `HEAD` is what the entry says, so Git compares its files.
    pub(super) fn record(&self, repo: &Repo<'_>, name: &str, nested: &Repo<'_>) {
        let entry = format!("160000,{},{name}", nested.head());
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
        repo.git(&["commit", "-q", "-m", "a submodule"]);
        let _ = std::fs::remove_file(&self.file);
        // The setup does what it is meant to: this starts Git in there.
        repo.git(&["add", "-A", "--", name]);
        self.assert_ran_and_reset();
    }

    pub(super) fn assert_ran_and_reset(&self) {
        assert!(self.file.exists(), "the nested configuration has no effect");
        std::fs::remove_file(&self.file).unwrap();
    }

    pub(super) fn assert_not_run(&self) {
        let ran = std::fs::read_to_string(&self.file).unwrap_or_default();
        assert!(ran.is_empty(), "host Git started: {ran}");
    }
}

/// A clone with a checked-out submodule that has uncommitted work and a
/// configuration that names programs.
#[cfg(unix)]
pub(super) fn with_submodule<'a>(
    sandbox: &'a TestSandbox,
    marker: &Marker,
) -> (Repo<'a>, Repo<'a>) {
    let repo = base(sandbox);
    let sub = marker.nested(sandbox, "repo/sub");
    marker.record(&repo, "sub", &sub);
    (repo, sub)
}

#[cfg(unix)]
#[test]
fn a_submodules_configuration_starts_nothing_during_push_back() {
    let sandbox =
        sandbox("engine::leftovers::a_submodules_configuration_starts_nothing_during_push_back");
    let marker = Marker::new(&sandbox);
    let (repo, sub) = with_submodule(&sandbox, &marker);
    let before = entry(&repo, "HEAD", "sub");
    assert!(before.contains(&sub.head()));

    // Nothing but the submodule has changes: no commit, and not silent.
    let head = repo.head();
    let warnings = commit(&sandbox, repo.path());
    marker.assert_not_run();
    assert_eq!(repo.head(), head);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("submodule sub: awman did not look inside it"));

    // A newer commit in there is recorded, also if nothing else changed.
    sub.git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
    std::fs::remove_file(&marker.file).unwrap();
    assert_eq!(commit(&sandbox, repo.path()), warnings);
    marker.assert_not_run();
    assert_ne!(repo.head(), head);
    assert_eq!(
        repo.git(&["diff", "--name-only", &head, "HEAD"]).trim(),
        "sub"
    );
    assert!(entry(&repo, "HEAD", "sub").contains(&sub.head()));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("sub/work.txt")).unwrap(),
        "new"
    );
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn a_submodules_configuration_starts_nothing_during_a_lease_commit() {
    let sandbox = sandbox(
        "engine::leftovers::a_submodules_configuration_starts_nothing_during_a_lease_commit",
    );
    let marker = Marker::new(&sandbox);
    let (repo, sub) = with_submodule(&sandbox, &marker);
    sub.git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
    std::fs::remove_file(&marker.file).unwrap();
    repo.write("new.txt", "new");
    let mut sink = RecordingMessageSink::new();
    private(&sandbox, repo.path())
        .commit_leftovers_guarded(
            "Lease work",
            &mut sink,
            &lease_guard(),
            Some(("-Lease", "lease@example.invalid")),
        )
        .unwrap();
    marker.assert_not_run();
    assert_eq!(warnings(&sink).len(), 1);
    assert!(entry(&repo, "HEAD", "sub").contains(&sub.head()));
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s"])
            .trim(),
        "-Lease <lease@example.invalid>|-Lease <lease@example.invalid>|Lease work"
    );

    // An ended lease commits nothing.
    let head = repo.head();
    repo.write("later.txt", "later");
    let guard = lease_guard();
    guard.cancel.cancel();
    private(&sandbox, repo.path())
        .commit_leftovers_guarded("Lease work", &mut sink, &guard, Some(("a", "a@b")))
        .unwrap_err();
    assert_eq!(repo.head(), head);
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn other_nested_repositories_are_left_out_with_a_warning() {
    let sandbox =
        sandbox("engine::leftovers::other_nested_repositories_are_left_out_with_a_warning");
    let marker = Marker::new(&sandbox);
    let repo = base(&sandbox);
    repo.write("was-file", "f").write("was-ignored", "f");
    repo.commit("files");
    // Entries of submodules that are not checked out.
    for name in ["files", "empty"] {
        let entry = format!("160000,{},{name}", repo.head());
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
        std::fs::create_dir(repo.path().join(name)).unwrap();
    }
    repo.write("files/work", "not in a repository");
    for name in ["was-file", "was-ignored"] {
        std::fs::remove_file(repo.path().join(name)).unwrap();
    }
    let recorded = marker.nested(&sandbox, "repo/recorded");
    marker.record(&repo, "recorded", &recorded);
    for name in ["untracked", "dir/deep", "was-file", "was-ignored"] {
        marker.nested(&sandbox, &format!("repo/{name}"));
    }
    repo.write(".gitignore", "ignored\nwas-ignored\n");

    let warnings = commit(&sandbox, repo.path());
    marker.assert_not_run();
    assert_eq!(
        committed(&repo),
        [
            "100644 .gitignore",
            "100644 a.txt",
            "100644 b.txt",
            "160000 empty",
            "160000 files",
            "160000 recorded",
        ]
    );
    for expected in [
        "submodule recorded: awman did not look inside it",
        "untracked/ is a Git repository of its own",
        "dir/deep/ is a Git repository of its own",
        "was-file is a Git repository of its own",
        "was-ignored is a Git repository of its own",
        "files is recorded as a submodule, but it has files",
    ] {
        let found = warnings.iter().filter(|w| w.contains(expected)).count();
        assert_eq!(found, 1, "{expected}: {warnings:#?}");
    }
    assert!(!warnings.iter().any(|w| w.contains("empty")));
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn ordinary_leftovers_of_every_kind_are_committed() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    let sandbox = sandbox("engine::leftovers::ordinary_leftovers_of_every_kind_are_committed");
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
    repo.commit("more");

    repo.write("a.txt", "edited")
        .write("new/deep/file", "new")
        .write("ignored", "no")
        .write("recipe", "no")
        .write("forced/ignored", "forced");
    repo.git(&["add", "-f", "forced/ignored"]);
    // Staged and then changed again: what is on disk counts.
    repo.write("staged", "staged");
    repo.git(&["add", "staged"]);
    repo.write("staged", "newer");
    mode("to-script", 0o755);
    mode("to-plain", 0o644);
    std::fs::remove_file(at("gone")).unwrap();
    std::fs::remove_file(at("dir/x")).unwrap();
    std::fs::remove_dir(at("dir")).unwrap();
    std::fs::remove_file(at("file")).unwrap();
    repo.write("dir", "now a file").write("file/x", "x");
    std::fs::remove_file(at("old-link")).unwrap();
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

    let git = private(&sandbox, repo.path());
    // As the lease runner does for the files that it generated.
    std::fs::create_dir_all(git.metadata_dir().join("info")).unwrap();
    std::fs::write(git.metadata_dir().join("info/exclude"), "recipe\n").unwrap();
    assert_eq!(commit_with(&git).unwrap(), Vec::<String>::new());

    let mut expected = vec![
        "100644 -dash",
        "100644 .gitignore",
        "100644 a.txt",
        "100644 b.txt",
        "100644 dir",
        "120000 dir-link",
        "100644 file/x",
        "100644 forced/ignored",
        "100644 new\nline",
        "100644 new/deep/file",
        "120000 old-link",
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
    assert_eq!(show("staged"), "newer");
    assert_eq!(show("old-link"), "nowhere");
    assert_eq!(show("dir-link"), "new");
    assert_eq!(repo.git(&["status", "--porcelain"]).trim(), "?? recipe");
    let log = repo.git(&["log", "-1", "--format=%s|%P"]);
    let parent = repo.git(&["rev-parse", "HEAD~1"]);
    assert_eq!(log.trim(), format!("leftovers|{}", parent.trim()));

    // Nothing is left, so there is nothing to commit.
    std::fs::remove_file(at("recipe")).unwrap();
    let head = repo.head();
    commit(&sandbox, repo.path());
    assert_eq!(repo.head(), head);

    // A detached HEAD moves itself, and no branch.
    repo.git(&["checkout", "-q", "--detach"]);
    repo.write("a.txt", "detached");
    commit(&sandbox, repo.path());
    assert_eq!(repo.git(&["rev-parse", "HEAD~1"]).trim(), head);
    assert_eq!(repo.git(&["rev-parse", "main"]).trim(), head);
    sandbox.finish();
}

/// The index is built anew for these commits, so the mark that the agent's own
/// index has never applied to them. (`live_commits` has the other case.)
#[test]
fn a_file_marked_as_assume_unchanged_is_committed() {
    let sandbox = sandbox("engine::leftovers::a_file_marked_as_assume_unchanged_is_committed");
    let repo = base(&sandbox);
    repo.git(&["update-index", "--assume-unchanged", "b.txt"]);
    repo.write("b.txt", "edited");
    commit(&sandbox, repo.path());
    assert_eq!(show(&sandbox, &repo, "b.txt"), "edited");
    sandbox.finish();
}

#[test]
fn a_repository_without_commits_is_an_error() {
    let sandbox = sandbox("engine::leftovers::a_repository_without_commits_is_an_error");
    let empty = sandbox.work().join("empty");
    sandbox
        .command("git")
        .args(["init", "-q"])
        .arg(&empty)
        .run()
        .assert_success();
    std::fs::write(empty.join("a"), "a").unwrap();
    let error = commit_with(&private(&sandbox, &empty)).unwrap_err();
    assert!(error.to_string().contains("has no commit"), "{error}");
    sandbox.finish();
}

#[test]
fn attributes_convert_changed_files_and_leave_unchanged_ones_alone() {
    let sandbox = sandbox(
        "engine::leftovers::attributes_convert_changed_files_and_leave_unchanged_ones_alone",
    );
    let repo = base(&sandbox);
    // Committed with CRLF, before any attribute asked for something else.
    repo.write("dos.txt", "one\r\ntwo\r\n");
    repo.commit("dos");
    repo.write(".gitattributes", "*.txt text=auto\n*.bat text eol=crlf\n")
        .write(
            "sub/.gitattributes",
            "*.id ident\n*.u16 text working-tree-encoding=UTF-16LE\n",
        )
        .write("run.bat", "one\r\ntwo\r\n");
    repo.commit("attributes");
    let show = |path: &str| show(&sandbox, &repo, path);
    assert_eq!(show("run.bat"), "one\ntwo\n");

    // The bytes on disk differ from the blob, and still nothing changed.
    let head = repo.head();
    commit(&sandbox, repo.path());
    assert_eq!(repo.head(), head);

    repo.write("run.bat", "one\r\nthree\r\n")
        .write("new.txt", "auto\r\n")
        .write("dos.txt", "one\r\nthree\r\n")
        .write("sub/x.id", "$Id: old $")
        .write("sub/x.u16", b"h\0i\0\r\0\n\0")
        .write("binary", b"\0\r\n");
    commit(&sandbox, repo.path());
    assert_eq!(show("run.bat"), "one\nthree\n");
    assert_eq!(show("new.txt"), "auto\n");
    assert_eq!(show("dos.txt"), "one\r\nthree\r\n");
    assert_eq!(show("sub/x.id"), "$Id$");
    assert_eq!(show("sub/x.u16"), "hi\n");
    assert_eq!(show("binary"), "\0\r\n");
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    sandbox.finish();
}

/// A snapshot keeps every byte, and says so in the private directory. That
/// must not change what a later commit from the same directory does.
#[test]
fn a_snapshot_in_the_same_directory_does_not_switch_conversion_off() {
    use awman::data::workspace_snapshot::SnapshotKey;
    use awman::engine::git::transport::TransportGuard;
    let sandbox = sandbox(
        "engine::leftovers::a_snapshot_in_the_same_directory_does_not_switch_conversion_off",
    );
    let repo = base(&sandbox);
    repo.write(".gitattributes", "*.bat text eol=crlf\n")
        .write("run.bat", "one\r\n");
    let mut git = private(&sandbox, repo.path());
    git.take_snapshot(
        &SnapshotKey::new("key"),
        1,
        1,
        None,
        &[],
        &TransportGuard::new(Default::default()),
    )
    .unwrap()
    .unwrap();
    assert!(git.metadata_dir().join("info/attributes").exists());
    commit_with(&git).unwrap();
    assert_eq!(show(&sandbox, &repo, "run.bat"), "one\n");
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn the_clones_own_configuration_starts_nothing() {
    let sandbox = sandbox("engine::leftovers::the_clones_own_configuration_starts_nothing");
    let marker = Marker::new(&sandbox);
    let repo = base(&sandbox);
    repo.write(".gitattributes", "*.txt filter=record diff=record\n");
    repo.write("c.txt", "old");
    repo.commit("attributes");
    marker.configure(&repo);
    repo.write("c.txt", "new");
    commit(&sandbox, repo.path());
    marker.assert_not_run();
    let blob = repo.git(&["cat-file", "blob", "HEAD:c.txt"]);
    assert_eq!(blob, "new");
    sandbox.finish();
}

/// The directory becomes a link during the commit.
#[cfg(unix)]
#[test]
fn a_directory_that_becomes_a_link_is_not_followed() {
    let sandbox = sandbox("engine::leftovers::a_directory_that_becomes_a_link_is_not_followed");
    let repo = base(&sandbox);
    let host = sandbox.root().join("host");
    std::fs::create_dir(&host).unwrap();
    for name in ["tracked", "untracked", ".gitattributes"] {
        std::fs::write(host.join(name), "outside").unwrap();
    }
    repo.write("d/tracked", "agent").commit("d");
    repo.write("d/tracked", "agent 2")
        .write("d/untracked", "agent");
    let base = repo.head();
    let (clone, saved) = (repo.path().display(), sandbox.root().join("saved"));
    let swap = format!(
        "mv '{clone}/d' '{}'; ln -s '{}' '{clone}/d'",
        saved.display(),
        host.display()
    );
    let input = sandbox.root().join("input");
    let input = input.display();
    let without = vec!["100644 .gitignore", "100644 a.txt", "100644 b.txt"];
    let mut with = without.clone();
    with.extend(["100644 d/tracked", "100644 d/untracked"]);
    for (cases, expected) in [
        (
            format!("*' --others '*) git \"$@\"; code=$?; {swap}; exit $code;;"),
            without.clone(),
        ),
        // awman finds no file to convert, and starts again.
        (
            format!("*' fast-import '*) cat > '{input}'; [ -L '{clone}/d' ] || {{ {swap}; }}; exec git \"$@\" < '{input}';;"),
            without,
        ),
        (
            format!("*' --add '*) cat > '{input}'; {swap}; exec git \"$@\" < '{input}';;"),
            with,
        ),
    ] {
        commit_with(&private_with_git(&sandbox, repo.path(), &cases)).unwrap();
        assert!(repo.path().join("d").is_symlink(), "the swap happened");
        let mut found = committed(&repo);
        found.retain(|entry| entry != "120000 d");
        assert_eq!(found, expected, "{cases}");
        let objects = ["cat-file", "--batch-all-objects", "--batch"];
        assert!(!repo.git(&objects).contains("outside"));
        std::fs::remove_file(repo.path().join("d")).unwrap();
        std::fs::rename(&saved, repo.path().join("d")).unwrap();
        repo.git(&["reset", "-q", &base]);
    }
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn files_that_become_something_else_during_the_commit_do_no_harm() {
    let sandbox =
        sandbox("engine::leftovers::files_that_become_something_else_during_the_commit_do_no_harm");
    let marker = Marker::new(&sandbox);
    let repo = base(&sandbox);
    marker.nested(&sandbox, "other");
    let nested = sandbox.work().join("other");
    repo.write("a.txt", "x")
        .write("fifo", "x")
        .write("b.txt", "x");
    let clone = repo.path().display();
    let cases = format!(
        "*' --others '*) git \"$@\"; code=$?; cd '{clone}'; rm fifo a.txt; mkfifo fifo; mv '{}' a.txt; exit $code;;",
        nested.display()
    );
    let warnings = commit_with(&private_with_git(&sandbox, repo.path(), &cases)).unwrap();
    marker.assert_not_run();
    assert_eq!(committed(&repo), ["100644 .gitignore", "100644 b.txt"]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("a.txt is a Git repository of its own"));
    sandbox.finish();
}

/// The script holds up awman by not reading: a file larger than the pipe is
/// then half read, and gets shorter at exactly that point.
#[cfg(unix)]
#[test]
fn a_file_that_gets_shorter_is_read_once_more() {
    let sandbox = sandbox("engine::leftovers::a_file_that_gets_shorter_is_read_once_more");
    let repo = base(&sandbox);
    let content = "x".repeat(1 << 20);
    repo.write("d", &content);
    let d = repo.path().join("d").display().to_string();
    let t = sandbox.root().join("state").display().to_string();
    let shrink = format!("dd bs=1000 count=1 of=/dev/null 2>&-; : > '{d}'; cat > /dev/null");
    let head = repo.head();

    let always = format!("*' fast-import '*) cp '{d}' '{t}'; {shrink}; cp '{t}' '{d}'; exit 1;;");
    match commit_with(&private_with_git(&sandbox, repo.path(), &always)) {
        Err(error @ EngineError::WorkspaceChanged { .. }) => {
            assert!(error.to_string().contains("(d)"), "{error}");
            assert!(!error.to_string().contains("snapshot"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(repo.head(), head);

    let once = format!("*' fast-import '*) if mkdir '{t}.once' 2>&-; then {shrink}; exit 1; fi;;");
    commit_with(&private_with_git(&sandbox, repo.path(), &once)).unwrap();
    assert!(Path::new(&format!("{t}.once")).exists());
    assert!(committed(&repo).contains(&"100644 d".to_owned()));
    sandbox.finish();
}

#[test]
fn the_index_in_a_conflict_does_not_stop_the_commit() {
    let sandbox = sandbox("engine::leftovers::the_index_in_a_conflict_does_not_stop_the_commit");
    let repo = base(&sandbox);
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("b.txt", "side").commit("side");
    repo.checkout("main");
    repo.write("b.txt", "main").commit("main");
    sandbox
        .command("git")
        .args(["merge", "side"])
        .current_dir(repo.path())
        .run();
    assert!(repo.git(&["ls-files", "-u"]).contains("b.txt"));
    commit(&sandbox, repo.path());
    assert!(repo.git(&["show", "HEAD:b.txt"]).contains("<<<<<<<"));
    assert_eq!(repo.git(&["ls-files", "-u"]), "");
    sandbox.finish();
}
