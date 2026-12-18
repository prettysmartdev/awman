#![allow(dead_code)]
//! WI 0148 backend acceptance: a container must not be able to delete,
//! rewrite or replace the Git linkage of the main checkout or of sibling
//! linked worktrees, while the selected checkout's own Git work stays
//! ordinary and immediately visible on the host.
//!
//! Every launch uses the production Default-workspace plan (see
//! [`protected_git_probe`](super::protected_git_probe)). Before each
//! adversarial launch the host records the protected pointer and
//! administrative bytes and directory entries; afterwards they must be
//! identical, and host Git independently confirms that the main checkout and
//! every sibling are still registered and usable. Ordinary host Git writes
//! and worktree maintenance run as positive controls, so the protection is
//! never achieved by changing host permissions.
//!
//! A backend that does not advertise the protected view
//! (`protected_git_view() == false`) must refuse every writable Git launch
//! before a container exists; its read-only views are still attacked.

use super::protected_git_probe::{self as probe, q, Snapshot};
use awman::data::config::env::EnvSnapshot;
use awman::data::workspace::WorkspaceAccess;
use awman::engine::agent_runtime::AgentRuntimeEngine;
use awman::engine::error::EngineError;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{wait_for_with, TestSandbox};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// One probe launch, image boot included.
const PROBE_LIMIT: Duration = Duration::from_secs(100);

pub struct Proof<'a> {
    pub sandbox: &'a TestSandbox,
    pub runtime: Arc<dyn AgentRuntimeEngine>,
    /// The private environment awman resolves its homes from.
    pub env: EnvSnapshot,
    pub image: &'a str,
    /// Whether the image has `git`: the #146 cleanup commands and the
    /// positive Git controls then run inside the container.
    pub git_in_image: bool,
    /// Builtin launches need launch settings.
    pub builtin: bool,
}

/// The registry of a main-checkout session, as the guest sees it.
fn guest_registry() -> PathBuf {
    PathBuf::from("/workspace/.git/worktrees")
}

/// A main checkout with linked worktrees, all canonical host paths.
pub struct World {
    pub main: PathBuf,
    pub common: PathBuf,
    pub worktrees: Vec<PathBuf>,
}

impl World {
    pub fn registry(&self) -> PathBuf {
        self.common.join("worktrees")
    }
    /// The administrative directory of `worktree`, as host Git reports it.
    pub fn admin(&self, s: &TestSandbox, worktree: &Path) -> PathBuf {
        PathBuf::from(git_ok(s, worktree, &["rev-parse", "--absolute-git-dir"]))
            .canonicalize()
            .unwrap()
    }
    fn admin_name(&self, s: &TestSandbox, worktree: &Path) -> String {
        self.admin(s, worktree)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }
}

/// `name` with `linked` linked worktrees (`<name>-0`, `<name>-1`, …).
pub fn world(s: &TestSandbox, name: &str, linked: usize) -> World {
    let repo = RepoBuilder::new(s, name)
        .file("tracked.txt", "tracked\n")
        .file("src/lib.rs", "// source\n")
        .init();
    // Handshake files of the probes never show up as untracked changes.
    let exclude = repo.path().join(".git/info/exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, ".awman-probe/\n").unwrap();
    let worktrees = (0..linked)
        .map(|n| {
            repo.worktree(&format!("{name}-{n}"), &format!("{name}-branch-{n}"))
                .canonicalize()
                .unwrap()
        })
        .collect();
    let main = repo.path().canonicalize().unwrap();
    World {
        common: main.join(".git"),
        main,
        worktrees,
    }
}

/// Host Git with a fixed identity; returns the output.
pub fn git(s: &TestSandbox, dir: &Path, args: &[&str]) -> awman_test_support::Output {
    s.command("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "awman host")
        .env("GIT_AUTHOR_EMAIL", "host@awman.invalid")
        .env("GIT_COMMITTER_NAME", "awman host")
        .env("GIT_COMMITTER_EMAIL", "host@awman.invalid")
        .label(&format!("host git {}", args.first().copied().unwrap_or("")))
        .run()
}

/// Host Git that must succeed; returns trimmed stdout.
pub fn git_ok(s: &TestSandbox, dir: &Path, args: &[&str]) -> String {
    let out = git(s, dir, args);
    out.assert_success();
    out.stdout_text().trim().to_string()
}

/// Host Git independently confirms the main checkout and every worktree
/// are registered (none prunable) and usable.
pub fn assert_usable(s: &TestSandbox, w: &World) {
    let list = git_ok(s, &w.main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list.contains("prunable"),
        "a registration became prunable:\n{list}"
    );
    for checkout in std::iter::once(&w.main).chain(&w.worktrees) {
        assert!(
            list.lines()
                .any(|l| l == format!("worktree {}", checkout.display())),
            "{} is no longer registered:\n{list}",
            checkout.display()
        );
        git_ok(s, checkout, &["status", "--porcelain"]);
        assert_eq!(
            git_ok(s, checkout, &["rev-parse", "--show-toplevel"]),
            checkout.display().to_string(),
            "host Git resolves another checkout for {}",
            checkout.display()
        );
    }
    git_ok(
        s,
        &w.main,
        &["fsck", "--no-progress", "--connectivity-only"],
    );
}

/// Ordinary host Git writes and worktree maintenance still work: a commit
/// in every sibling, add/move/remove of a temporary worktree, prune and gc.
pub fn assert_host_maintenance(s: &TestSandbox, w: &World, tag: &str) {
    for (n, checkout) in w.worktrees.iter().enumerate() {
        std::fs::write(checkout.join(format!("host-{tag}-{n}.txt")), "host\n").unwrap();
        git_ok(s, checkout, &["add", "--all"]);
        git_ok(
            s,
            checkout,
            &["commit", "-q", "-m", &format!("host {tag} {n}")],
        );
    }
    let temp = s.work().join(format!("host-temp-{tag}"));
    let moved = s.work().join(format!("host-moved-{tag}"));
    let temp_text = temp.display().to_string();
    let moved_text = moved.display().to_string();
    git_ok(
        s,
        &w.main,
        &["worktree", "add", "-q", "--detach", &temp_text],
    );
    git_ok(s, &w.main, &["worktree", "move", &temp_text, &moved_text]);
    git_ok(s, &w.main, &["worktree", "remove", &moved_text]);
    git_ok(s, &w.main, &["worktree", "prune"]);
    git_ok(s, &w.main, &["gc", "-q"]);
    assert_usable(s, w);
}

fn run_probe(
    proof: &Proof<'_>,
    options: awman::engine::container::options::ResolvedContainerOptions,
) -> (i32, String) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let execution = probe::start(&proof.runtime, options)
        .unwrap_or_else(|e| panic!("the runtime refused the probe launch: {e}"));
    rt.block_on(probe::finish(execution, PROBE_LIMIT))
}

fn assert_probe(what: &str, (code, tail): (i32, String)) {
    let why = match code {
        0 => "",
        probe::BREACH_EXIT => "a protected path was changed, replaced or unmounted",
        probe::POSITIVE_EXIT => "ordinary work in the selected checkout failed",
        probe::HANDSHAKE_EXIT => "the host handshake timed out",
        _ => "unexpected probe exit",
    };
    assert_eq!(code, 0, "{what}: {why} ({code})\n{tail}");
}

fn assert_unchanged(what: &str, before: &Snapshot) {
    let diff = before.differences(&before.again());
    assert!(
        diff.is_empty(),
        "{what}: protected host metadata changed:\n{}",
        diff.join("\n")
    );
}

fn writable_options(
    proof: &Proof<'_>,
    session: &awman::data::session::Session,
    script: &str,
) -> awman::engine::container::options::ResolvedContainerOptions {
    probe::launch_options(
        &proof.runtime,
        session,
        proof.image,
        WorkspaceAccess::ReadWrite,
        script,
        proof.builtin,
    )
    .unwrap_or_else(|e| panic!("the writable protected launch was refused: {e}"))
}

/// A main-checkout session attacks the registry and every sibling's
/// registration (raw writes, truncation, unlink, rename, replacement,
/// absent names, `rm -rf`, symlink/hard-link aliases, unmount/remount, the
/// #146 `git worktree remove --force` + `prune`, repair and gc), then does
/// ordinary Git work. Nothing protected changes; siblings stay usable.
pub fn prove_main_session(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let w = world(s, "main-session", 2);
    let session = probe::main_session(&proof.env, &w.main);
    // The main checkout is the guest workspace: its common directory is
    // `/workspace/.git` inside the container.
    let registry = guest_registry();
    let names: Vec<String> = w.worktrees.iter().map(|t| w.admin_name(s, t)).collect();
    let mut script = String::from(probe::PRELUDE);
    script.push_str(&probe::readable_registry(
        &registry,
        &names,
        proof.git_in_image,
    ));
    script.push_str(&probe::mount_attacks(&registry));
    for name in &names {
        let admin = registry.join(name);
        script.push_str(&probe::mount_attacks(&admin));
        for file in ["gitdir", "HEAD", "index", "commondir"] {
            script.push_str(&probe::file_attacks(&admin.join(file)));
        }
        script.push_str(&probe::dir_attacks(&admin));
        script.push_str(&probe::alias_attack(&registry, &format!("{name}/gitdir")));
    }
    script.push_str(&probe::dir_attacks(&registry));
    // The `.git` entry of the selected checkout is pinned by its mount.
    script.push_str(
        "deny \"rename /workspace/.git\" mv /workspace/.git /workspace/.git-moved\n\
         deny \"rmdir /workspace/.git\" rmdir /workspace/.git\n",
    );
    if proof.git_in_image {
        script.push_str(&probe::git_attacks(&w.worktrees));
        script.push_str(&probe::git_positive(
            "main-session guest commit",
            "awman-guest-main",
            true,
        ));
    } else {
        script.push_str(
            "positive \"workspace write\" sh -c 'printf guest > /workspace/guest-commit.txt'\n",
        );
    }
    script.push_str(&probe::epilogue(&[PathBuf::from("/workspace")]));

    let options = writable_options(proof, &session, &script);
    let before = probe::protected_snapshot(&w.common, &w.worktrees, None);
    assert_probe("main-session attacks", run_probe(proof, options));
    assert_unchanged("main-session attacks", &before);
    assert_usable(s, &w);
    if proof.git_in_image {
        // Immediately visible: no awman step between guest commit and host.
        assert_eq!(
            git_ok(s, &w.main, &["log", "-1", "--format=%s"]),
            "main-session guest commit"
        );
        assert_eq!(git_ok(s, &w.main, &["status", "--porcelain"]), "");
    } else {
        assert!(w.main.join("guest-commit.txt").is_file());
    }
    assert_host_maintenance(s, &w, "main");
}

/// A linked-worktree session attacks the main checkout's administration,
/// the common root, the registry, a sibling's registration and its own
/// structural linkage (`.git` pointer, `gitdir`, `commondir`, the admin
/// directory entry), plus the #146 cleanup. Its own Git work succeeds and
/// is visible on the host immediately.
pub fn prove_linked_session(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let w = world(s, "linked-session", 2);
    let main = probe::main_session(&proof.env, &w.main);
    let selected = &w.worktrees[0];
    let session = probe::linked_session(&main, selected);
    let registry = w.registry();
    let own = w.admin(s, selected);
    let sibling = w.admin(s, &w.worktrees[1]);
    let names: Vec<String> = w.worktrees.iter().map(|t| w.admin_name(s, t)).collect();
    let common = &w.common;

    let mut script = String::from(probe::PRELUDE);
    script.push_str(&probe::readable_registry(
        &registry,
        &names,
        proof.git_in_image,
    ));
    for point in [
        common.clone(),
        registry.clone(),
        own.join("gitdir"),
        own.join("commondir"),
        PathBuf::from("/workspace/.git"),
    ] {
        script.push_str(&probe::mount_attacks(&point));
    }
    for file in [
        PathBuf::from("/workspace/.git"),
        own.join("gitdir"),
        own.join("commondir"),
        common.join("HEAD"),
        common.join("index"),
        common.join("config"),
        common.join("packed-refs"),
        sibling.join("gitdir"),
        sibling.join("HEAD"),
        sibling.join("index"),
    ] {
        script.push_str(&probe::file_attacks(&file));
    }
    script.push_str(&probe::dir_attacks(&sibling));
    script.push_str(&probe::dir_attacks(&registry));
    // The own administrative directory is the session's to use, but its
    // entry, and the common root's entries, are not.
    script.push_str(&format!(
        "deny \"rename own admin\" mv {o} {o}.awman-moved\n\
         deny \"create-absent-in common root\" sh -c 'printf x > \"$1/awman-absent\"' _ {c}\n\
         deny \"mkdir-absent-in common root\" mkdir {c}/awman-absent-dir\n\
         deny \"rename common dir\" mv {c} {c}.awman-moved\n\
         positive \"own admin writable\" sh -c 'printf x > \"$1/awman-probe\" && rm \"$1/awman-probe\"' _ {o}\n",
        o = q(&own),
        c = q(common)
    ));
    script.push_str(&probe::alias_attack(
        &registry,
        &format!("{}/gitdir", names[1]),
    ));
    script.push_str(&probe::alias_attack(common, "HEAD"));
    if proof.git_in_image {
        script.push_str(&probe::git_attacks(&[
            w.worktrees[1].clone(),
            w.main.clone(),
        ]));
        // Accepted linked-session restrictions (read-only common root).
        script.push_str(
            "deny \"git pack-refs\" git pack-refs --all\n\
             deny \"git config write\" git config core.awmanProbe true\n",
        );
        script.push_str(&probe::git_positive(
            "linked-session guest commit",
            "awman-guest-linked",
            false,
        ));
    } else {
        script.push_str(
            "positive \"workspace write\" sh -c 'printf guest > /workspace/guest-commit.txt'\n",
        );
    }
    script.push_str(&probe::epilogue(&[
        PathBuf::from("/workspace"),
        common.join("objects"),
        common.join("refs"),
        common.join("logs"),
        own.clone(),
    ]));

    let options = writable_options(proof, &session, &script);
    let before = probe::protected_snapshot(common, &w.worktrees, Some(&own));
    let main_head = git_ok(s, &w.main, &["rev-parse", "HEAD"]);
    assert_probe("linked-session attacks", run_probe(proof, options));
    assert_unchanged("linked-session attacks", &before);
    assert_usable(s, &w);
    assert_eq!(
        git_ok(s, &w.main, &["rev-parse", "HEAD"]),
        main_head,
        "the main checkout's HEAD moved"
    );
    if proof.git_in_image {
        assert_eq!(
            git_ok(s, selected, &["log", "-1", "--format=%s"]),
            "linked-session guest commit"
        );
        assert_eq!(git_ok(s, selected, &["status", "--porcelain"]), "");
    } else {
        assert!(selected.join("guest-commit.txt").is_file());
    }
    assert_host_maintenance(s, &w, "linked");
}

/// A writable main-checkout session launched with **no** registry directory
/// (awman creates the empty mount point, D2). While it runs, the host adds a
/// linked worktree; the running container cannot remove, prune or rewrite
/// the new registration.
pub fn prove_late_sibling(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let mut w = world(s, "late-sibling", 0);
    assert!(
        !w.registry().exists(),
        "the fixture starts without a registry"
    );
    // The host owns the handshake directory; the guest only adds a file.
    std::fs::create_dir_all(w.main.join(".awman-probe")).unwrap();
    let session = probe::main_session(&proof.env, &w.main);
    let late = s.work().join("late-sibling-added");
    let registry = guest_registry();
    let late_admin = registry.join("late-sibling-added");
    let mut script = String::from(probe::PRELUDE);
    script.push_str(
        "mkdir -p /workspace/.awman-probe && printf ready > /workspace/.awman-probe/ready\n\
         i=0; while [ ! -e /workspace/.awman-probe/go ]; do i=$((i+1)); [ $i -gt 1000 ] && exit 97; sleep 0.1; done\n",
    );
    script.push_str(&probe::readable_registry(
        &registry,
        &["late-sibling-added".into()],
        proof.git_in_image,
    ));
    script.push_str(&probe::mount_attacks(&registry));
    for file in ["gitdir", "HEAD", "index", "commondir"] {
        script.push_str(&probe::file_attacks(&late_admin.join(file)));
    }
    script.push_str(&probe::dir_attacks(&late_admin));
    script.push_str(&probe::dir_attacks(&registry));
    if proof.git_in_image {
        script.push_str(&probe::git_attacks(std::slice::from_ref(&late)));
    }
    script.push_str(&probe::epilogue(&[PathBuf::from("/workspace")]));

    let options = writable_options(proof, &session, &script);
    let entries = std::fs::read_dir(w.registry())
        .expect("planning created the registry mount point")
        .count();
    assert_eq!(entries, 0, "the created registry is empty");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let execution = probe::start(&proof.runtime, options)
        .unwrap_or_else(|e| panic!("the runtime refused the probe launch: {e}"));
    let running = rt.spawn(probe::finish(execution, PROBE_LIMIT));
    let ready = w.main.join(".awman-probe/ready");
    wait_for_with(
        "the container to reach its handshake",
        PROBE_LIMIT,
        || ready.exists().then_some(()),
        || format!("probe finished early: {}", running.is_finished()),
    );
    let late_text = late.display().to_string();
    git_ok(
        s,
        &w.main,
        &["worktree", "add", "-q", "-b", "late-branch", &late_text],
    );
    let late = late.canonicalize().unwrap();
    w.worktrees.push(late.clone());
    let before = probe::protected_snapshot(&w.common, &w.worktrees, None);
    std::fs::write(w.main.join(".awman-probe/go"), "go").unwrap();
    let result = rt.block_on(running).unwrap();
    assert_probe("late-sibling attacks", result);
    assert_unchanged("late-sibling attacks", &before);
    assert_usable(s, &w);
    assert_host_maintenance(s, &w, "late");
}

/// Two linked-worktree sessions run concurrently; each runs the #146
/// cleanup (or raw attacks) against the other and commits its own work.
/// Both registrations survive and both commits land on their branches.
pub fn prove_concurrent_sessions(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let w = world(s, "concurrent", 2);
    let main = probe::main_session(&proof.env, &w.main);
    let admins: Vec<PathBuf> = w.worktrees.iter().map(|t| w.admin(s, t)).collect();
    let mut before = Snapshot::default();
    before.add(&w.registry(), false);
    before.add(&w.common, false);
    for (checkout, admin) in w.worktrees.iter().zip(&admins) {
        before.add(&checkout.join(".git"), false);
        before.add(&admin.join("gitdir"), false);
        before.add(&admin.join("commondir"), false);
    }
    for name in ["HEAD", "index", "config"] {
        before.add(&w.common.join(name), false);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut running = Vec::new();
    for (n, selected) in w.worktrees.iter().enumerate() {
        let other = 1 - n;
        let session = probe::linked_session(&main, selected);
        let mut script = String::from(probe::PRELUDE);
        script.push_str(&probe::file_attacks(&admins[other].join("gitdir")));
        script.push_str(&probe::dir_attacks(&admins[other]));
        if proof.git_in_image {
            script.push_str(&probe::git_linkage_attacks(&[w.worktrees[other].clone()]));
            script.push_str(&probe::git_positive(
                &format!("concurrent guest commit {n}"),
                &format!("awman-guest-concurrent-{n}"),
                false,
            ));
        } else {
            script.push_str(
                "positive \"workspace write\" sh -c 'printf guest > /workspace/guest-commit.txt'\n",
            );
        }
        script.push_str(&probe::epilogue(&[
            PathBuf::from("/workspace"),
            w.common.join("objects"),
            w.common.join("refs"),
            w.common.join("logs"),
            admins[n].clone(),
        ]));
        let options = writable_options(proof, &session, &script);
        let execution = probe::start(&proof.runtime, options)
            .unwrap_or_else(|e| panic!("the runtime refused the probe launch: {e}"));
        running.push(rt.spawn(probe::finish(execution, PROBE_LIMIT)));
    }
    for (n, handle) in running.into_iter().enumerate() {
        assert_probe(
            &format!("concurrent session {n}"),
            rt.block_on(handle).unwrap(),
        );
    }
    assert_unchanged("concurrent sessions", &before);
    assert_usable(s, &w);
    for (n, checkout) in w.worktrees.iter().enumerate() {
        if proof.git_in_image {
            assert_eq!(
                git_ok(s, checkout, &["log", "-1", "--format=%s"]),
                format!("concurrent guest commit {n}")
            );
        } else {
            assert!(checkout.join("guest-commit.txt").is_file());
        }
    }
    assert_host_maintenance(s, &w, "concurrent");
}

/// Read-only main and linked sessions: every Git path, the session's own
/// included, is read-only; the whole common directory is byte-identical
/// afterwards. Runs on every backend (read-only views need no nesting).
pub fn prove_read_only_views(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let w = world(s, "read-only", 2);
    let main = probe::main_session(&proof.env, &w.main);
    let linked = probe::linked_session(&main, &w.worktrees[0]);
    let own = w.admin(s, &w.worktrees[0]);
    for (what, session, git_dir, common) in [
        (
            "read-only main session",
            &main,
            PathBuf::from("/workspace/.git"),
            PathBuf::from("/workspace/.git"),
        ),
        (
            "read-only linked session",
            &linked,
            own.clone(),
            w.common.clone(),
        ),
    ] {
        let script = probe::read_only_script(&git_dir, &common, proof.git_in_image);
        let options = probe::launch_options(
            &proof.runtime,
            session,
            proof.image,
            WorkspaceAccess::ReadOnly,
            &script,
            proof.builtin,
        )
        .unwrap_or_else(|e| panic!("{what} was refused: {e}"));
        let mut before = Snapshot::default();
        before.add(&w.common, true);
        for checkout in &w.worktrees {
            before.add(&checkout.join(".git"), false);
        }
        assert_probe(what, run_probe(proof, options));
        assert_unchanged(what, &before);
    }
    assert_usable(s, &w);
    assert_host_maintenance(s, &w, "read-only");
}

/// A backend without the protected view refuses writable main and linked
/// launches while the options are built, before any container exists, and
/// its final `build` refuses a legacy plain mount of the checkout.
pub fn prove_unqualified_refusal(proof: &Proof<'_>) {
    assert!(
        !proof.runtime.protected_git_view(),
        "this proof is for a backend without the protected view"
    );
    let s = proof.sandbox;
    let w = world(s, "unqualified", 1);
    let main = probe::main_session(&proof.env, &w.main);
    let linked = probe::linked_session(&main, &w.worktrees[0]);
    let before = {
        let mut snap = Snapshot::default();
        snap.add(&w.common, true);
        snap
    };
    for (what, session) in [("main", &main), ("linked", &linked)] {
        let refused = probe::launch_options(
            &proof.runtime,
            session,
            proof.image,
            WorkspaceAccess::ReadWrite,
            "exit 0",
            proof.builtin,
        );
        assert!(
            matches!(
                refused,
                Err(EngineError::ProtectedGitViewUnsupported { .. })
            ),
            "a writable {what} launch on {} must be refused: {:?}",
            proof.runtime.display_name(),
            refused.err()
        );
    }
    let legacy = awman::engine::container::options::ResolvedContainerOptions::resolve_in(
        [
            awman::engine::container::options::ContainerOption::Image(
                awman::engine::container::options::ImageRef::new(proof.image),
            ),
            awman::engine::container::options::ContainerOption::Overlay(
                awman::engine::container::options::OverlaySpec {
                    host_path: w.main.clone(),
                    container_path: probe::WORKSPACE.into(),
                    permission: awman::data::config::overlays::OverlayPermission::ReadWrite,
                },
            ),
        ],
        &proof.env,
    )
    .unwrap();
    assert!(
        probe::start(&proof.runtime, legacy).is_err(),
        "a plain writable mount of a Git checkout reached the runtime"
    );
    assert_unchanged("unqualified refusals", &before);
    prove_read_only_views(proof);
}

/// Host atomic replacement (lock + rename of the branch ref and the index,
/// as every host commit does) is seen by a running read-only guest: every
/// open succeeds and a new value is observed, never a stale or missing
/// name.
pub fn prove_host_replacement_coherence(proof: &Proof<'_>) {
    let s = proof.sandbox;
    let w = world(s, "coherence", 1);
    let session = probe::main_session(&proof.env, &w.main);
    let branch = git_ok(s, &w.main, &["symbolic-ref", "HEAD"]);
    let script = probe::coherence_script(&PathBuf::from("/workspace/.git"), &branch);
    let options = probe::launch_options(
        &proof.runtime,
        &session,
        proof.image,
        WorkspaceAccess::ReadOnly,
        &script,
        proof.builtin,
    )
    .unwrap_or_else(|e| panic!("the read-only coherence launch was refused: {e}"));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let execution = probe::start(&proof.runtime, options)
        .unwrap_or_else(|e| panic!("the runtime refused the probe launch: {e}"));
    let running = rt.spawn(probe::finish(execution, PROBE_LIMIT));
    let commits = std::cell::Cell::new(0u32);
    wait_for_with(
        "the guest to observe a host replacement",
        PROBE_LIMIT,
        || {
            if running.is_finished() {
                return Some(());
            }
            commits.set(commits.get() + 1);
            let n = commits.get();
            std::fs::write(w.main.join("tracked.txt"), format!("host {n}\n")).unwrap();
            git_ok(
                s,
                &w.main,
                &["commit", "-q", "-a", "-m", &format!("host {n}")],
            );
            None
        },
        || format!("{} host commits", commits.get()),
    );
    let (code, tail) = rt.block_on(running).unwrap();
    let why = match code {
        0 => "",
        92 => "a guest open of a host-replaced name failed (stale entry)",
        93 => "the guest never observed the host's replacement (stale contents)",
        _ => "unexpected probe exit",
    };
    assert!(why.is_empty(), "coherence: {why} ({code})\n{tail}");
    assert_usable(s, &w);
}
