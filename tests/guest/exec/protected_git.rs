//! WI 0148 on the builtin microVM runtime. Builtin does not advertise the
//! protected Git view (Docker results do not transfer), so through the
//! production Default-workspace plan it must refuse writable main and
//! linked launches before any VM exists, and the final create boundary must
//! refuse a plain mount of a checkout. Read-only main and linked views do
//! run: the in-guest attacks (raw writes, truncation, unlink, rename,
//! replacement, absent names, `rm -rf`, hard links, unmount/remount as guest
//! root) must leave every Git byte and directory entry unchanged, and a
//! running guest must see host lock-and-rename replacement of a branch ref
//! and the index (the virtio-fs entry/attribute cache) without a failed
//! open or stale contents.
//!
//! The pinned guest image has no Git, so guest-side positive Git controls
//! are not possible here; host Git judges usability.

use crate::support;
use awman_test_support::capability::{Hypervisor, LocalGit};
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{wait_for_with, Exit, TestSandbox};
use std::path::Path;
use std::time::Duration;

#[path = "../../boundary/support/protected_git_probe.rs"]
mod probe;

fn git_ok(s: &TestSandbox, dir: &Path, args: &[&str]) -> String {
    let out = s
        .command("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "awman host")
        .env("GIT_AUTHOR_EMAIL", "host@awman.invalid")
        .env("GIT_COMMITTER_NAME", "awman host")
        .env("GIT_COMMITTER_EMAIL", "host@awman.invalid")
        .label(&format!("host git {}", args.first().copied().unwrap_or("")))
        .run();
    out.assert_success();
    out.stdout_text().trim().to_string()
}

#[test]
fn builtin_refuses_writable_git_views_and_read_only_views_keep_git_metadata_intact() {
    let s = support::sandbox(
        "exec::protected_git::builtin_refuses_writable_git_views_and_read_only_views_keep_git_metadata_intact",
    );
    s.require::<Hypervisor>();
    s.require::<LocalGit>();
    let archive = support::fixture(&s);
    support::watch(&s);
    let repo = RepoBuilder::new(&s, "main")
        .file("tracked.txt", "tracked\n")
        .init();
    let worktrees = [
        repo.worktree("main-0", "branch-0"),
        repo.worktree("main-1", "branch-1"),
    ];
    let common = repo.path().join(".git");
    let mut before = probe::Snapshot::default();
    before.add(&common, true);
    for worktree in &worktrees {
        before.add(&worktree.join(".git"), false);
    }
    let scripts = s.root().join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let mut driver = s
        .command(support::guest_driver_exe())
        .args(["--scenario", "protected-git", "--state-dir"])
        .arg(support::state(&s))
        .arg("--archive")
        .arg(archive)
        .args(["--tag", "awman-test/guest:fixture", "--work"])
        .arg(s.work())
        .arg("--scripts")
        .arg(&scripts)
        .label("guest driver protected-git")
        .spawn();

    // Read-only probes finish before the coherence guest starts.
    wait_for_with(
        "the read-only probes",
        Duration::from_secs(280),
        || {
            let out = driver.stdout_so_far();
            assert!(!out.contains("BLOCKED\t"), "BLOCKED[guest-driver]: {out}");
            assert!(
                !out.contains("FAILED\t"),
                "{out}\n{}",
                driver.stderr_so_far()
            );
            out.contains("COHERENCE_STARTED").then_some(())
        },
        || driver.stdout_so_far(),
    );
    let diff = before.differences(&before.again());
    assert!(
        diff.is_empty(),
        "read-only builtin probes changed Git metadata:\n{}",
        diff.join("\n")
    );

    // Host commits replace the branch ref and the index by rename until the
    // running guest reports what it observed.
    let mut commits = 0u32;
    wait_for_with(
        "the coherence guest",
        Duration::from_secs(250),
        || {
            if driver.stdout_so_far().contains("PROBE\tcoherence\t") {
                return Some(());
            }
            commits += 1;
            std::fs::write(repo.path().join("tracked.txt"), format!("host {commits}\n")).unwrap();
            git_ok(
                &s,
                repo.path(),
                &["commit", "-q", "-a", "-m", "host replacement"],
            );
            None
        },
        || driver.stdout_so_far(),
    );
    let exit = driver.wait(Duration::from_secs(120));
    let out = driver.stdout_so_far();
    assert_ne!(exit, Exit::Code(77), "BLOCKED[guest-driver]: {out}");
    assert_eq!(exit, Exit::Code(0), "{out}\n{}", driver.stderr_so_far());
    let tail = |name: &str| {
        std::fs::read_to_string(s.work().join(format!("protected-{name}.tail"))).unwrap_or_default()
    };
    for kind in ["main", "linked"] {
        assert!(
            !out.contains(&format!("ACCEPTED\t{kind}")),
            "builtin accepted a writable {kind} Git view it cannot protect: {out}"
        );
        let refused = out
            .lines()
            .find(|l| l.starts_with(&format!("REFUSED\t{kind}\t")))
            .unwrap_or_else(|| panic!("no refusal reported for {kind}: {out}"));
        assert!(refused.contains("read-only workspace"), "{refused}");
    }
    assert!(out.contains("LEGACY_REFUSED\ttrue"), "{out}");
    for name in ["ro-main", "ro-linked"] {
        assert!(
            out.contains(&format!("PROBE\t{name}\t0")),
            "{name}: a read-only builtin view allowed a change or failed a read:\n{out}\n{}",
            tail(name)
        );
    }
    assert!(
        out.contains("PROBE\tcoherence\t0"),
        "a running guest saw a stale or missing name after host replacement \
         (92: failed open, 93: stale contents):\n{out}\n{}",
        tail("coherence")
    );
    assert!(out.contains("LEFTOVER\t0"), "{out}");
    let list = git_ok(&s, repo.path(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
    for worktree in &worktrees {
        git_ok(&s, worktree, &["status", "--porcelain"]);
        std::fs::write(worktree.join("host.txt"), "host\n").unwrap();
        git_ok(&s, worktree, &["add", "host.txt"]);
        git_ok(&s, worktree, &["commit", "-q", "-m", "host after guest"]);
    }
}
