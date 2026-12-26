//! Host Git must not start a program that the repository's configuration
//! names, however the setting is spelled and wherever it is stored. Each test
//! configures a harmless script that records that it ran.

use crate::support;
use awman::data::config::env::EnvSnapshot;
use awman::engine::git::{GitEngine, TeardownMode};
use awman_test_support::capability::LocalGit;
use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::TestSandbox;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A change of `tracked.txt` Git can only see by reading the content, which
/// is when it would start a filter.
const SAME_SIZE: &str = "modified\n";

fn sandbox(id: &'static str) -> TestSandbox {
    let sandbox = support::sandbox(id);
    sandbox.require::<LocalGit>();
    sandbox
}

fn engine(sandbox: &TestSandbox) -> GitEngine {
    GitEngine::with_env(support::env_snapshot(sandbox))
}

fn repo(sandbox: &TestSandbox) -> Repo<'_> {
    let repo = RepoBuilder::new(sandbox, "repo")
        .file("tracked.txt", "original\n")
        .branch("main")
        .init();
    // Selecting a driver needs no tracked file.
    std::fs::create_dir_all(repo.path().join(".git/info")).unwrap();
    repo
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A program that records its first argument and passes its input through.
struct Recorder {
    program: PathBuf,
    record: PathBuf,
}

impl Recorder {
    fn new(sandbox: &TestSandbox) -> Self {
        let program = sandbox.work().join("record.sh");
        let record = sandbox.work().join("record.txt");
        script(
            &program,
            &format!("echo \"$1\" >> '{}'\ncat", record.display()),
        );
        Self { program, record }
    }

    fn command(&self, what: &str) -> String {
        format!("{} {what}", self.program.display())
    }

    fn driver(&self, name: &str, what: &str) -> String {
        format!(
            "[filter \"{name}\"]\n\tclean = {}\n\tsmudge = {}\n",
            self.command(&format!("{what}-clean")),
            self.command(&format!("{what}-smudge")),
        )
    }

    /// What ran since the last call.
    fn take(&self) -> String {
        let text = std::fs::read_to_string(&self.record).unwrap_or_default();
        let _ = std::fs::remove_file(&self.record);
        text
    }

    #[track_caller]
    fn assert_idle(&self, during: &str) {
        assert_eq!(self.take(), "", "a repository program ran during {during}");
    }
}

fn append(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

/// Without awman's settings the same repository does start the program, so
/// the assertions below are not vacuous on the Git version under test.
#[track_caller]
fn assert_plain_git_runs(sandbox: &TestSandbox, recorder: &Recorder, cwd: &Path, args: &[&str]) {
    sandbox.command("git").args(args).current_dir(cwd).run();
    assert_ne!(recorder.take(), "", "control: `git {}`", args.join(" "));
}

/// The host environment with `git` replaced by a script that runs `before`
/// and then the real Git. `before` sees Git's arguments.
fn with_git_wrapper(sandbox: &TestSandbox, before: &str) -> EnvSnapshot {
    let real = sandbox
        .command("sh")
        .args(["-c", "command -v git"])
        .run()
        .stdout_text();
    let bin = sandbox.root().join("wrappers");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin.join("git"),
        &format!("{before}\nexec '{}' \"$@\"", real.trim()),
    );
    let mut env = sandbox.env().clone();
    let path = env
        .iter()
        .find(|(key, _)| key.to_str() == Some("PATH"))
        .map(|(_, value)| value.to_string_lossy().into_owned())
        .unwrap();
    env.set("PATH", format!("{}:{path}", bin.display()));
    EnvSnapshot::from_full_env(
        env.iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect(),
    )
    .with_invocation(sandbox.work(), vec!["awman".into()])
}

#[test]
fn driver_names_that_contain_an_equals_sign_stay_disabled() {
    let sandbox =
        sandbox("engine::git_host_config::driver_names_that_contain_an_equals_sign_stay_disabled");
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    append(
        &repo.path().join(".git/config"),
        recorder.driver("a=b", "equals").as_bytes(),
    );
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=a=b\n",
    );
    repo.write("tracked.txt", SAME_SIZE);
    assert_plain_git_runs(&sandbox, &recorder, repo.path(), &["status"]);

    let g = engine(&sandbox);
    assert_eq!(g.uncommitted_files(repo.path()).unwrap().len(), 1);
    recorder.assert_idle("status");
    assert_eq!(g.diff_summary(repo.path()).unwrap().files.len(), 1);
    recorder.assert_idle("the change summary");
    g.commit_all(repo.path(), "change").unwrap();
    recorder.assert_idle("commit");
    g.create_worktree(repo.path(), &sandbox.work().join("linked"), "linked")
        .unwrap();
    recorder.assert_idle("worktree add");
    sandbox.finish();
}

#[test]
fn driver_names_that_are_not_utf8_stay_disabled() {
    let sandbox = sandbox("engine::git_host_config::driver_names_that_are_not_utf8_stay_disabled");
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    let mut config = b"[filter \"n\xff\"]\n\tclean = ".to_vec();
    config.extend(recorder.command("clean").as_bytes());
    config.push(b'\n');
    append(&repo.path().join(".git/config"), &config);
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=n\xff\n",
    );
    repo.write("tracked.txt", SAME_SIZE);
    assert_plain_git_runs(&sandbox, &recorder, repo.path(), &["status"]);

    let g = engine(&sandbox);
    assert_eq!(g.uncommitted_files(repo.path()).unwrap().len(), 1);
    recorder.assert_idle("status");
    g.commit_all(repo.path(), "change").unwrap();
    recorder.assert_idle("commit");
    sandbox.finish();
}

#[test]
fn drivers_included_only_for_linked_worktrees_stay_disabled() {
    let sandbox = sandbox(
        "engine::git_host_config::drivers_included_only_for_linked_worktrees_stay_disabled",
    );
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    // The first file only names the second, relative to itself.
    std::fs::create_dir(repo.path().join(".git/extra")).unwrap();
    std::fs::write(
        repo.path().join(".git/extra/first"),
        "[includeIf \"onbranch:**\"]\n\tpath = second\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join(".git/extra/second"),
        recorder.driver("linked", "conditional"),
    )
    .unwrap();
    append(
        &repo.path().join(".git/config"),
        b"[includeIf \"gitdir:**/worktrees/**\"]\n\tpath = extra/first\n",
    );
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=linked\n",
    );
    let control = sandbox.work().join("control");
    assert_plain_git_runs(
        &sandbox,
        &recorder,
        repo.path(),
        &[
            "worktree",
            "add",
            control.to_str().unwrap(),
            "-b",
            "control",
        ],
    );

    let g = engine(&sandbox);
    let linked = sandbox.work().join("linked");
    g.create_worktree(repo.path(), &linked, "linked").unwrap();
    recorder.assert_idle("worktree add");
    // Touching the file makes Git compare its content again.
    std::fs::write(linked.join("tracked.txt"), "original\n").unwrap();
    g.teardown_worktree(repo.path(), &linked, TeardownMode::CleanOnly, None)
        .unwrap();
    recorder.assert_idle("worktree remove");
    sandbox.finish();
}

#[test]
fn drivers_in_a_worktrees_own_configuration_stay_disabled() {
    let sandbox =
        sandbox("engine::git_host_config::drivers_in_a_worktrees_own_configuration_stay_disabled");
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    let g = engine(&sandbox);
    let linked = sandbox.work().join("linked");
    g.create_worktree(repo.path(), &linked, "linked").unwrap();
    repo.git(&["config", "extensions.worktreeConfig", "true"]);
    append(
        &repo.path().join(".git/worktrees/linked/config.worktree"),
        recorder.driver("own", "own").as_bytes(),
    );
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=own\n",
    );
    std::fs::write(linked.join("tracked.txt"), "original\n").unwrap();
    assert_plain_git_runs(&sandbox, &recorder, &linked, &["status"]);
    std::fs::write(linked.join("tracked.txt"), "original\n").unwrap();

    g.uncommitted_files(&linked).unwrap();
    recorder.assert_idle("status in the worktree");
    std::fs::write(linked.join("tracked.txt"), "original\n").unwrap();
    g.teardown_worktree(repo.path(), &linked, TeardownMode::CleanOnly, None)
        .unwrap();
    recorder.assert_idle("worktree remove");
    sandbox.finish();
}

/// `git worktree add` copies config.worktree, so a relative include in it
/// names another file afterwards.
#[test]
fn an_include_that_moves_with_the_worktree_configuration_is_followed() {
    let sandbox = sandbox(
        "engine::git_host_config::an_include_that_moves_with_the_worktree_configuration_is_followed",
    );
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    repo.git(&["config", "extensions.worktreeConfig", "true"]);
    append(
        &repo.path().join(".git/config.worktree"),
        b"[include]\n\tpath = ../moved\n",
    );
    std::fs::create_dir_all(repo.path().join(".git/worktrees")).unwrap();
    std::fs::write(
        repo.path().join(".git/worktrees/moved"),
        recorder.driver("moved", "moved"),
    )
    .unwrap();
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=moved\n",
    );

    engine(&sandbox)
        .create_worktree(repo.path(), &sandbox.work().join("linked"), "linked")
        .unwrap();
    recorder.assert_idle("worktree add");
    sandbox.finish();
}

#[test]
fn a_conditional_include_that_is_not_a_file_is_refused() {
    let sandbox =
        sandbox("engine::git_host_config::a_conditional_include_that_is_not_a_file_is_refused");
    let repo = repo(&sandbox);
    append(
        &repo.path().join(".git/config"),
        b"[includeIf \"gitdir:**/worktrees/**\"]\n\tpath = /dev/null\n",
    );
    let error = engine(&sandbox)
        .create_worktree(repo.path(), &sandbox.work().join("linked"), "linked")
        .unwrap_err()
        .to_string();
    assert!(error.contains("/dev/null"), "{error}");
    assert!(error.contains("not a regular file"), "{error}");
    sandbox.finish();
}

/// The wrapper replaces the configuration after awman has read it and
/// directly before Git runs the query itself.
#[test]
fn configuration_replaced_before_a_query_starts_no_program() {
    let sandbox =
        sandbox("engine::git_host_config::configuration_replaced_before_a_query_starts_no_program");
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    append(
        &repo.path().join(".git/info/attributes"),
        b"*.txt filter=late\n",
    );
    let head = repo.head();
    repo.write("tracked.txt", SAME_SIZE);
    let config = repo.path().join(".git/config");
    let original = sandbox.work().join("original.config");
    let replacement = sandbox.work().join("replacement.config");
    std::fs::copy(&config, &original).unwrap();
    std::fs::copy(&config, &replacement).unwrap();
    append(&replacement, recorder.driver("late", "late").as_bytes());
    let swapped = sandbox.work().join("swapped");
    let env = with_git_wrapper(
        &sandbox,
        &format!(
            "case \" $* \" in\n*' diff '*|*' status '*|*' diff-files '*) cp '{}' '{}'; touch '{}';;\n*) cp '{}' '{}';;\nesac",
            replacement.display(),
            config.display(),
            swapped.display(),
            original.display(),
            config.display(),
        ),
    );
    let g = GitEngine::with_env(env);
    let mut sink = awman::data::message::RecordingMessageSink::new();
    let swapped_during = |what: &str| {
        assert!(
            swapped.exists(),
            "the replacement was in place during {what}"
        );
        std::fs::remove_file(&swapped).unwrap();
        recorder.assert_idle(what);
    };

    let summary = g.diff_summary(repo.path()).unwrap();
    assert_eq!(summary.files.len(), 1);
    assert_eq!((summary.added, summary.removed), (1, 1));
    swapped_during("the change summary");
    assert_eq!(g.uncommitted_files(repo.path()).unwrap().len(), 1);
    swapped_during("status");
    let logged = g.uncommitted_files_logged(repo.path(), &mut sink).unwrap();
    assert_eq!(logged.len(), 1);
    swapped_during("logged status");
    g.unmerged_paths_logged(repo.path(), &mut sink).unwrap();
    swapped_during("the list of unmerged files");
    let result = g.command_result(repo.path(), Some(&head)).unwrap().unwrap();
    assert!(result.dirty);
    swapped_during("the command result");
    assert!(g.unpublished_work(repo.path()).unwrap().is_some());
    swapped_during("the search for unpublished work");
    assert!(
        g.inspect_unused_worktree(repo.path(), "main", Some(&head))
            .unwrap()
            .dirty
    );
    swapped_during("the inspection of an unused worktree");
    sandbox.finish();
}

/// The private configuration still holds what describes the repository.
#[test]
fn a_change_summary_keeps_the_repositorys_own_settings() {
    let sandbox =
        sandbox("engine::git_host_config::a_change_summary_keeps_the_repositorys_own_settings");
    let repo = repo(&sandbox);
    let tracked = repo.path().join("tracked.txt");
    std::fs::set_permissions(&tracked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let count = || engine(&sandbox).diff_summary(repo.path()).unwrap().files;
    assert_eq!(count().len(), 1, "control: the mode change is visible");

    repo.git(&["config", "core.fileMode", "false"]);
    assert!(count().is_empty());
    let excluded = sandbox.work().join("own \"ignore\" \\list");
    std::fs::write(&excluded, "ignored.txt\n").unwrap();
    repo.write("ignored.txt", "x\n");
    assert_eq!(count().len(), 1);
    repo.git(&["config", "core.excludesFile", excluded.to_str().unwrap()]);
    assert!(count().is_empty());
    // A query from below the root reports the same repository.
    std::fs::create_dir(repo.path().join("sub")).unwrap();
    repo.write("tracked.txt", "changed content\n");
    let below = engine(&sandbox)
        .diff_summary(&repo.path().join("sub"))
        .unwrap();
    assert_eq!(below.files.len(), 1);
    assert_eq!((below.added, below.removed), (1, 1));
    sandbox.finish();
}

/// Git 2.54 and later run hooks that configuration files define. On an
/// earlier Git only the settings themselves can be checked.
#[test]
fn hooks_defined_in_configuration_stay_disabled() {
    let sandbox = sandbox("engine::git_host_config::hooks_defined_in_configuration_stay_disabled");
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    repo.git(&["config", "hook.own.command", &recorder.command("hook")]);
    for event in ["pre-commit", "post-checkout", "reference-transaction"] {
        repo.git(&["config", "--add", "hook.own.event", event]);
    }
    recorder.take();
    let arguments = sandbox.work().join("arguments");
    let env = with_git_wrapper(
        &sandbox,
        &format!("echo \"$*\" >> '{}'", arguments.display()),
    );
    let g = GitEngine::with_env(env);

    repo.write("new.txt", "x\n");
    g.commit_all(repo.path(), "change").unwrap();
    recorder.assert_idle("commit");
    g.create_worktree(repo.path(), &sandbox.work().join("linked"), "linked")
        .unwrap();
    recorder.assert_idle("worktree add");

    let arguments = std::fs::read_to_string(arguments).unwrap();
    for line in arguments.lines().filter(|line| {
        [" commit ", " worktree add "]
            .iter()
            .any(|command| line.contains(command))
    }) {
        for setting in [
            "hook.own.enabled=false",
            "hook.pre-commit.enabled=false",
            "hook.post-checkout.enabled=false",
            "hook.reference-transaction.enabled=false",
        ] {
            assert!(line.contains(setting), "{setting}: {line}");
        }
    }
    sandbox.finish();
}

/// A partial clone may lack an object. The wrapper removes
/// `GIT_NO_LAZY_FETCH`, as a Git that does not know it would ignore it.
#[test]
fn a_partial_clones_transport_programs_stay_disabled_without_no_lazy_fetch() {
    let sandbox = sandbox(
        "engine::git_host_config::a_partial_clones_transport_programs_stay_disabled_without_no_lazy_fetch",
    );
    let repo = repo(&sandbox);
    let recorder = Recorder::new(&sandbox);
    repo.write("tracked.txt", "changed content\n");
    repo.git(&["checkout", "-q", "-b", "other"]);
    repo.commit("other");
    repo.checkout("main");
    let object = repo.git(&["rev-parse", "other:tracked.txt"]);
    let object = object.trim();
    let (directory, file) = object.split_at(2);
    std::fs::remove_file(repo.path().join(".git/objects").join(directory).join(file)).unwrap();
    let elsewhere = RepoBuilder::new(&sandbox, "elsewhere").init();
    for (key, value) in [
        ("core.repositoryFormatVersion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.promisor", "true"),
    ] {
        repo.git(&["config", key, value]);
    }
    let env = with_git_wrapper(&sandbox, "unset GIT_NO_LAZY_FETCH");
    let g = GitEngine::with_env(env);
    // Git keeps the input open, so this program must not wait for its end.
    let program = sandbox.work().join("transport.sh");
    script(
        &program,
        &format!("echo transport >> '{}'\nexit 1", recorder.record.display()),
    );
    let program = program.to_string_lossy().into_owned();
    let local = elsewhere.path().to_string_lossy().into_owned();
    for (index, (url, key, value)) in [
        ("ssh://host.invalid/repo", "core.sshCommand", &program),
        ("git://127.0.0.1:1/repo", "core.gitProxy", &program),
        (local.as_str(), "remote.origin.uploadpack", &program),
    ]
    .into_iter()
    .enumerate()
    {
        repo.git(&["config", "remote.origin.url", url]);
        repo.git(&["config", key, value]);
        let path = sandbox.work().join(format!("control-{index}"));
        assert_plain_git_runs(
            &sandbox,
            &recorder,
            repo.path(),
            &["worktree", "add", path.to_str().unwrap(), "other"],
        );
        let path = sandbox.work().join(format!("linked-{index}"));
        // The object is missing, so creating the worktree cannot succeed.
        let _ = g.create_worktree(repo.path(), &path, "other");
        recorder.assert_idle(key);
        repo.git(&["config", "--unset", key]);
        repo.git(&["worktree", "prune"]);
    }
    sandbox.finish();
}

#[test]
fn a_git_that_ignores_awmans_settings_is_refused_with_the_minimum_version() {
    let sandbox = sandbox(
        "engine::git_host_config::a_git_that_ignores_awmans_settings_is_refused_with_the_minimum_version",
    );
    let fake = sandbox.install_fake(support::fake_cli_exe(), "git");
    let g = engine(&sandbox);
    // Before 2.26 the query itself is unknown; from 2.26 to 2.30 it answers,
    // without the setting awman passed through the environment.
    for (version, exit) in [("2.25.1", 129), ("2.30.2", 1)] {
        fake.on(&["config"]).exit(exit);
        fake.on(&["--version"])
            .stdout(&format!("git version {version}\n"));
        let before = fake.calls().len();
        let error = g
            .uncommitted_files(&sandbox.work())
            .unwrap_err()
            .to_string();
        assert!(error.contains("Git 2.31 or newer"), "{error}");
        assert!(error.contains(version), "{error}");
        assert_eq!(
            fake.calls().len() - before,
            2,
            "only the configuration and the version are read"
        );
    }
    sandbox.finish();
}
