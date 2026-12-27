//! Read-only queries against a real, private Git checkout.

use super::*;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

fn environment(s: &TestSandbox) -> EnvSnapshot {
    let variables = s.env();
    let variables = variables.iter();
    let text = |value: &std::ffi::OsStr| value.to_str().unwrap().to_owned();
    EnvSnapshot::from_full_env(variables.map(|(k, v)| (text(k), text(v))).collect())
}

/// Git waits for the other end of a FIFO. A query has to end all the same.
#[test]
fn a_query_ends_when_git_waits_for_a_fifo() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::a_query_ends_when_git_waits_for_a_fifo",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = environment(&s);
    let private = PrivateIndex::open(&env, repo.path()).unwrap();
    let status = ["status", "--porcelain"];
    let short = Duration::from_millis(300);
    assert!(private.output(&status).unwrap().status.success());

    s.command("mkfifo")
        .arg(repo.path().join(".gitignore"))
        .run()
        .assert_success();
    let error = private.output_within(&status, short).unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error}");
    s.finish();
}

/// Commands that write files see the settings as they were at the start, and
/// among them those that awman needs from the repository.
#[test]
fn a_command_that_writes_files_uses_one_copy_of_the_settings() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::a_command_that_writes_files_uses_one_copy_of_the_settings",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = environment(&s);
    for (key, value) in [
        ("user.name", "Only Here"),
        ("core.autocrlf", "input"),
        ("merge.conflictStyle", "diff3"),
        ("merge.own.driver", "own %A"),
        ("filter.own.clean", "own"),
    ] {
        repo.git(&["config", key, value]);
    }
    let list = ["config", "--show-origin", "--list"];
    let output = settled_output(&env, repo.path(), &list).unwrap();
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout).unwrap();
    let live = repo.path().join(".git/config");
    assert!(!output.contains(live.to_str().unwrap()), "{output}");
    assert!(!output.contains(":.git/config"), "{output}");
    for line in [
        "user.name=Only Here",
        "core.autocrlf=input",
        "merge.conflictstyle=diff3",
        "merge.own.driver=false",
    ] {
        assert!(output.contains(line), "{line} is missing in {output}");
    }
    assert!(!output.contains("own %A") && !output.contains("clean=own"));
    s.finish();
}

/// A new worktree has the files of its commit, and nothing is left of it if
/// they can't be written.
#[test]
fn a_worktree_is_added_as_a_whole() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::a_worktree_is_added_as_a_whole",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a\n").init();
    repo.write("b.enc", "text\n").commit("more");
    let engine = crate::engine::git::GitEngine::with_env(environment(&s));
    let path = s.work().join("new");
    engine.create_worktree(repo.path(), &path, "one").unwrap();
    assert_eq!(std::fs::read_to_string(path.join("a")).unwrap(), "a\n");
    assert!(engine.uncommitted_files(&path).unwrap().is_empty());

    let blob = repo.git(&["rev-parse", "HEAD:b.enc"]);
    let blob = blob.trim();
    let object = repo
        .path()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    std::fs::remove_file(object).unwrap();
    let path = s.work().join("other");
    engine
        .create_worktree(repo.path(), &path, "two")
        .unwrap_err();
    assert!(!path.exists());
    assert_eq!(repo.git(&["worktree", "list"]).lines().count(), 2);
    s.finish();
}

/// In a partial clone, a Git that doesn't know `GIT_NO_LAZY_FETCH` would fetch
/// a missing object from a repository on this machine.
#[test]
fn a_local_command_in_a_partial_clone_contacts_no_local_repository() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::a_local_command_in_a_partial_clone_contacts_no_local_repository",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = environment(&s);
    let refuses = |command: Command| {
        let mut arguments = command.get_args();
        arguments.any(|argument| argument == "protocol.file.allow=never")
    };
    assert!(!refuses(command(&env, repo.path()).unwrap()));
    for (key, value) in [
        ("remote.origin.promisor", "true"),
        ("extensions.partialClone", "origin"),
    ] {
        repo.git(&["config", key, value]);
        assert!(refuses(command(&env, repo.path()).unwrap()), "{key}");
        // A fetch that awman makes on purpose may have a local remote.
        let fetch = transport_command(&env, repo.path(), "origin").unwrap();
        assert!(!refuses(fetch), "{key}");
        repo.git(&["config", "--unset", key]);
    }
    s.finish();
}

/// Several commands share one look at the repository's settings, but only as
/// long as those stay the same.
#[test]
fn kept_overrides_follow_every_change_of_the_settings() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::git::host_command::tests::kept_overrides_follow_every_change_of_the_settings",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let linked = repo.worktree("linked", "linked");
    let env = environment(&s);
    let guard = TransportGuard::new(Default::default());
    let included = s.root().join("included");
    let driver = |name: &str| format!("[filter \"{name}\"]\n\tclean = own\n");
    for (dir, git_dir) in [
        (repo.path(), ".git"),
        (linked.as_path(), ".git/worktrees/linked"),
    ] {
        let git_dir = repo.path().join(git_dir);
        let pins = KeptPins::new(git_dir.clone());
        let overridden = |env: &EnvSnapshot, name: &str| {
            let command = pins.command(env, dir, &guard).unwrap();
            let wanted = format!("filter.{name}.clean=");
            let found = command.get_args().any(|arg| arg == wanted.as_str());
            found
        };
        assert!(!overridden(&env, "one"));
        repo.git(&["config", "filter.one.clean", "own"]);
        assert!(overridden(&env, "one"));
        // Nothing changed, so this needs no Git, and would find none.
        let without_git = EnvSnapshot::from_full_env(
            [("PATH".to_owned(), s.root().display().to_string())].into(),
        );
        assert!(overridden(&without_git, "one"));

        repo.git(&["config", "extensions.worktreeConfig", "true"]);
        assert!(!overridden(&env, "worktree"));
        std::fs::write(git_dir.join("config.worktree"), driver("worktree")).unwrap();
        assert!(overridden(&env, "worktree"));

        std::fs::write(&included, driver("before")).unwrap();
        repo.git(&["config", "include.path", included.to_str().unwrap()]);
        assert!(overridden(&env, "before"));
        std::fs::write(&included, driver("after")).unwrap();
        assert!(overridden(&env, "after"));

        std::fs::remove_file(git_dir.join("config.worktree")).unwrap();
        for section in ["filter.one", "include"] {
            repo.git(&["config", "--remove-section", section]);
        }
    }
    s.finish();
}
