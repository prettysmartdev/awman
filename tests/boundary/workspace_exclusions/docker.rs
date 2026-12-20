use super::{host_install, pinned_image, probe};
use crate::docker::engine::Engine;
use crate::support;
use awman::engine::container::ContainerRuntime;

#[test]
fn offline_install_concurrent_containers_host_reinstall_forced_stop_and_retry() {
    let mut s = support::sandbox("workspace_exclusions::docker::offline_install_concurrent_containers_host_reinstall_forced_stop_and_retry");
    super::prepare_host_node_tools(&mut s);
    let engine = Engine::grant(&mut s);
    let root = engine.sandbox.work().join("workspace");
    probe::materialize(&root);
    let env = engine.snapshot();
    let runtime = ContainerRuntime::docker_in(env.clone());
    // Qualification is checked before asking for an operator's Node image.
    let plans = probe::plans(
        &root,
        &root,
        awman::data::workspace::WorkspaceAccess::ReadWrite,
        r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
    );
    let proof = probe::Proof {
        runtime: &runtime,
        env: &env,
        image: "unused",
        root: &root,
        builtin: false,
    };
    probe::require_qualified(&proof, &plans);
    let image = pinned_image(engine.sandbox);
    assert!(
        engine.has_image(&image),
        "BLOCKED[workspace-node-fixture]: the pinned Node image is not preloaded"
    );
    host_install(engine.sandbox, &root);
    let proof = probe::Proof {
        image: &image,
        ..proof
    };
    let ids = probe::prove_lifecycle(
        &proof,
        || host_install(engine.sandbox, &root),
        |container| {
            engine.run_ok(&["kill", "--signal", "KILL", container.container_id()]);
        },
    );
    for id in ids {
        assert!(
            !engine.container_exists(&id),
            "forced-stop storage owner survived cleanup"
        );
    }
    engine.sandbox.note(
        "workspace_exclusion_lifecycle",
        "completed; guest mountinfo reports tmpfs",
    );
    s.finish();
}

#[test]
fn files_and_missing_paths_refuse_without_modifying_the_checkout() {
    let mut s = support::sandbox("workspace_exclusions::docker::files_and_missing_paths_refuse_without_modifying_the_checkout");
    let engine = Engine::grant(&mut s);
    let root = engine.sandbox.work().join("unsupported");
    let env = engine.snapshot();
    probe::prove_refusals(&probe::Proof {
        runtime: &ContainerRuntime::docker_in(env.clone()),
        env: &env,
        image: "unused",
        root: &root,
        builtin: false,
    });
    s.finish();
}

#[test]
fn excluded_files_are_absent_and_guest_creation_does_not_change_host_files() {
    let mut s = support::sandbox("workspace_exclusions::docker::excluded_files_are_absent_and_guest_creation_does_not_change_host_files");
    let engine = Engine::grant(&mut s);
    let env = engine.snapshot();
    let runtime = ContainerRuntime::docker_in(env.clone());
    let root = engine.sandbox.work().join("selective-absence");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("host-only"), "original").unwrap();
    let plans = probe::plans(
        &root,
        &root,
        awman::data::workspace::WorkspaceAccess::ReadWrite,
        r#"{"workspace":{"excludedFiles":["host-only"]}}"#,
    );
    let proof = probe::Proof {
        runtime: &runtime,
        env: &env,
        image: "unused",
        root: &root,
        builtin: false,
    };
    probe::require_qualified(&proof, &plans);
    let image = pinned_image(engine.sandbox);
    probe::prove_selective_absence(&probe::Proof {
        image: &image,
        ..proof
    });
    s.finish();
}
