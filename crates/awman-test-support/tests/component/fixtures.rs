//! Fixture builders that need processes (git).

use crate::sandbox;
use awman_test_support::fixtures::{ConfigTree, RepoBuilder, WorkItemBuilder, WorkflowBuilder};

#[test]
fn repositories_have_deterministic_commit_ids() {
    let a = sandbox("fixtures::repositories_have_deterministic_commit_ids");
    let b = sandbox("fixtures::repositories_have_deterministic_commit_ids");
    let build = |s| {
        let repo = RepoBuilder::new(s, "app")
            .file("README.md", "hello\n")
            .init();
        repo.write("src/lib.rs", "pub fn f() {}\n");
        let second = repo.commit("add lib");
        (repo.head(), second)
    };
    assert_eq!(build(&a), build(&b));
}

#[test]
fn branches_worktrees_and_bare_remotes() {
    let sandbox = sandbox("fixtures::branches_worktrees_and_bare_remotes");
    let repo = RepoBuilder::new(&sandbox, "app").file("a.txt", "a").init();
    repo.create_branch("feature").checkout("feature");
    repo.write("b.txt", "b");
    let feature = repo.commit("feature work");
    let worktree = repo.worktree("wt", "wt-branch");
    assert!(worktree.join("a.txt").is_file());
    let bare = repo.bare_remote("origin");
    assert!(bare.join("HEAD").is_file());
    let remote_head = repo.git(&["ls-remote", "origin", "refs/heads/feature"]);
    assert!(remote_head.starts_with(&feature), "{remote_head}");
}

#[test]
fn git_runs_with_the_sandbox_identity_and_config() {
    let sandbox = sandbox("fixtures::git_runs_with_the_sandbox_identity_and_config");
    let repo = RepoBuilder::new(&sandbox, "app").file("a", "a").init();
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an <%ae> %at"]),
        "awman test <test@awman.invalid> 1767225600"
    );
    let origin = repo.git(&[
        "config",
        "--null",
        "--show-origin",
        "--get",
        "core.hooksPath",
    ]);
    assert!(
        origin.contains(
            &sandbox
                .root()
                .join("gitconfig")
                .to_string_lossy()
                .into_owned()
        ),
        "{origin}"
    );
}

#[test]
fn git_commits_do_not_start_implicit_maintenance() {
    let sandbox = sandbox("fixtures::git_commits_do_not_start_implicit_maintenance");
    let repo = RepoBuilder::new(&sandbox, "app").init();
    let trace_commit = |label: &str, enable_auto: bool| {
        let trace = sandbox.tmp().join(format!("{label}.json"));
        // Join the positive control's maintenance too: it proves the trace
        // detects an automatic child without intentionally leaking one.
        let mut args = vec![
            "-c",
            "maintenance.autoDetach=false",
            "-c",
            "gc.autoDetach=false",
        ];
        if enable_auto {
            args.extend(["-c", "maintenance.auto=true"]);
        }
        args.extend(["commit", "-q", "--allow-empty", "-m", label]);
        sandbox
            .command("git")
            .args(&args)
            .current_dir(repo.path())
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_TRACE2_EVENT", &trace)
            .run()
            .assert_success();
        let events: Vec<serde_json::Value> = std::fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(events.iter().any(|event| {
            event["event"] == "start"
                && event["argv"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "commit"))
        }));
        events
            .into_iter()
            .filter(|event| {
                event["event"] == "child_start"
                    && event["argv"].as_array().is_some_and(|args| {
                        args.iter().any(|arg| arg == "maintenance" || arg == "gc")
                    })
            })
            .collect::<Vec<_>>()
    };
    let implicit = trace_commit("fixture-default", false);
    assert!(implicit.is_empty(), "implicit maintenance: {implicit:?}");
    let first = repo.head();
    let explicit = trace_commit("foreground-positive-control", true);
    assert!(
        !explicit.is_empty(),
        "trace did not observe the positive control"
    );
    assert_ne!(repo.head(), first);
    assert!(repo.git(&["status", "--porcelain"]).is_empty());
    sandbox.finish();
}

#[test]
fn text_fixtures_land_in_the_repository() {
    let sandbox = sandbox("fixtures::text_fixtures_land_in_the_repository");
    let repo = RepoBuilder::new(&sandbox, "app").init();
    let item = WorkItemBuilder::new(7, "Seven").write(repo.path());
    assert!(item.ends_with("aspec/work-items/0007-seven.md"));
    let wf = WorkflowBuilder::new("Flow")
        .step("one", "do it", &[])
        .write(&repo.path().join("aspec/workflows"), "flow");
    assert!(wf.is_file());
    let paths = ConfigTree::new()
        .repo(serde_json::json!({"agent": "codex"}))
        .write(&sandbox, Some(repo.path()));
    assert_eq!(paths.repo.unwrap(), repo.path().join(".awman/config.json"));
}
