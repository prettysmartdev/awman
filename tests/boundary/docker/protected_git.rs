//! WI 0148 on the real Docker Engine (the backend that advertises the
//! protected Git view): a main checkout and several linked worktrees are
//! launched through the production Default-workspace plan and attacked from
//! inside the container (#146 `git worktree remove --force && git worktree
//! prune`, gc, repair, raw writes, truncation, unlink, rename, replacement,
//! absent names, `rm -rf`, symlink and hard-link aliases, unmount and
//! remount as container root). The protected host bytes and directory
//! entries must be unchanged, host Git must still use every sibling, and the
//! selected checkout's own status/add/commit must be immediately visible on
//! the host. See `support::protected_git`.
//!
//! The `docker()` grant reaches only the test-owned daemon, only when
//! granted, and is refused for a read-only workspace before any container.

use super::engine::{Cleanup, Engine};
use crate::support;
use crate::support::protected_git::{self, Proof};
use crate::support::protected_git_probe as probe;
use awman::data::workspace::WorkspaceAccess;
use awman::engine::container::options::{OverlayPermission, OverlaySpec};
use awman::engine::container::ContainerRuntime;
use std::sync::Arc;

/// A shell image with Git and no entrypoint, owned by `cleanup`.
fn git_shell_image(engine: &Engine<'_>, cleanup: &Cleanup<'_, '_>) -> String {
    let git_image = super::git_image(engine);
    let image = engine.unique_tag("awman-boundary-protected-git");
    let (dockerfile, context) = engine.write_context(
        "protected-git-shell",
        &format!("FROM {git_image}\nENTRYPOINT []\n"),
    );
    cleanup.build_image(&image, &dockerfile, &context);
    image
}

fn with_proof(id: &'static str, prove: fn(&Proof<'_>)) {
    let mut sandbox = support::sandbox(id);
    let engine = Engine::grant(&mut sandbox);
    let images = Cleanup::new(&engine);
    let image = git_shell_image(&engine, &images);
    prove(&Proof {
        sandbox: engine.sandbox,
        runtime: Arc::new(ContainerRuntime::docker_in(engine.snapshot())),
        env: engine.snapshot(),
        image: &image,
        git_in_image: true,
        builtin: false,
    });
    drop(images);
    sandbox.finish();
}

#[test]
fn a_main_checkout_session_cannot_remove_prune_or_rewrite_sibling_registrations() {
    with_proof(
        "docker::protected_git::a_main_checkout_session_cannot_remove_prune_or_rewrite_sibling_registrations",
        protected_git::prove_main_session,
    );
}

#[test]
fn a_linked_worktree_session_cannot_damage_main_siblings_or_its_own_linkage() {
    with_proof(
        "docker::protected_git::a_linked_worktree_session_cannot_damage_main_siblings_or_its_own_linkage",
        protected_git::prove_linked_session,
    );
}

#[test]
fn a_sibling_added_on_the_host_after_launch_is_protected_too() {
    with_proof(
        "docker::protected_git::a_sibling_added_on_the_host_after_launch_is_protected_too",
        protected_git::prove_late_sibling,
    );
}

#[test]
fn concurrent_sessions_on_distinct_worktrees_keep_each_other_registered() {
    with_proof(
        "docker::protected_git::concurrent_sessions_on_distinct_worktrees_keep_each_other_registered",
        protected_git::prove_concurrent_sessions,
    );
}

#[test]
fn read_only_main_and_linked_views_expose_no_writable_git_metadata() {
    with_proof(
        "docker::protected_git::read_only_main_and_linked_views_expose_no_writable_git_metadata",
        protected_git::prove_read_only_views,
    );
}

#[test]
fn host_atomic_ref_and_index_replacement_is_seen_by_a_running_guest() {
    with_proof(
        "docker::protected_git::host_atomic_ref_and_index_replacement_is_seen_by_a_running_guest",
        protected_git::prove_host_replacement_coherence,
    );
}

/// Removes the test-owned volume even when the test panics.
struct Volume<'e, 'a> {
    engine: &'e Engine<'a>,
    name: String,
}

impl Drop for Volume<'_, '_> {
    fn drop(&mut self) {
        let _removed = self.engine.run(&["volume", "rm", "-f", &self.name]);
    }
}

/// `docker()` is the one explicit exception: with the grant the container
/// reaches the daemon (proved by inspecting a volume only this test created
/// on the test-owned engine); without it there is no socket; a read-only
/// workspace with the grant is refused before any container exists.
#[test]
fn the_docker_grant_reaches_the_daemon_only_when_granted_and_never_read_only() {
    let mut sandbox = support::sandbox(
        "docker::protected_git::the_docker_grant_reaches_the_daemon_only_when_granted_and_never_read_only",
    );
    let engine = Engine::grant(&mut sandbox);
    let images = Cleanup::new(&engine);
    let image = git_shell_image(&engine, &images);
    let volume = Volume {
        engine: &engine,
        name: engine.unique_name("awman-boundary-docker-grant"),
    };
    engine.run_ok(&["volume", "create", &volume.name]);
    // The host CLI, offered read-only to the guest as a client.
    let cli_dir = engine.sandbox.root().join("docker-cli");
    std::fs::create_dir_all(&cli_dir).unwrap();
    std::fs::copy(&engine.docker.cli, cli_dir.join("docker")).unwrap();
    let runtime: Arc<dyn awman::engine::agent_runtime::AgentRuntimeEngine> =
        Arc::new(ContainerRuntime::docker_in(engine.snapshot()));
    let workspace = engine.sandbox.work().join("docker-grant");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("retained"), b"host workspace").unwrap();
    let session = probe::main_session(&engine.snapshot(), &workspace);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let launch = |script: &str, grant: bool, access: WorkspaceAccess| {
        let mut options =
            probe::launch_options(&runtime, &session, &image, access, script, false).unwrap();
        options.allow_docker = grant;
        options.overlays.push(OverlaySpec {
            host_path: cli_dir.clone(),
            container_path: "/awman-test-cli".into(),
            permission: OverlayPermission::ReadOnly,
        });
        probe::start(&runtime, options)
    };

    let granted = format!(
        "test -S /var/run/docker.sock || exit 61\n\
         /awman-test-cli/docker -H unix:///var/run/docker.sock volume inspect '{}' >/dev/null\n",
        volume.name
    );
    let execution = launch(&granted, true, WorkspaceAccess::ReadWrite)
        .unwrap_or_else(|e| panic!("the granted launch was refused: {e}"));
    let (code, tail) = rt.block_on(probe::finish(
        execution,
        std::time::Duration::from_secs(100),
    ));
    assert!(
        code != 126 && code != 127,
        "BLOCKED[docker]: the host docker CLI cannot run in the test image ({code}): {tail}"
    );
    assert_eq!(
        code, 0,
        "the docker() grant did not reach the test-owned daemon (61: no socket): {tail}"
    );

    let execution = launch(
        "test ! -e /var/run/docker.sock",
        false,
        WorkspaceAccess::ReadWrite,
    )
    .unwrap_or_else(|e| panic!("the ungranted launch was refused: {e}"));
    let (code, tail) = rt.block_on(probe::finish(
        execution,
        std::time::Duration::from_secs(100),
    ));
    assert_eq!(
        code, 0,
        "an ungranted launch reached a Docker socket: {tail}"
    );

    let refused = launch("exit 0", true, WorkspaceAccess::ReadOnly);
    let error = refused
        .err()
        .expect("a read-only launch with docker() must be refused");
    assert!(
        error.to_string().contains("Docker"),
        "unexpected refusal: {error}"
    );
    assert_eq!(
        std::fs::read(workspace.join("retained")).unwrap(),
        b"host workspace"
    );
    drop(volume);
    drop(images);
    sandbox.finish();
}
