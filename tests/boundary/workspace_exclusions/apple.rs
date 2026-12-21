use super::{host_install, pinned_image, probe};
use crate::support;
use awman::engine::container::ContainerRuntime;
use awman_test_support::capability::AppleContainers;

#[test]
fn offline_install_concurrent_containers_host_reinstall_forced_stop_and_retry() {
    let mut s = support::sandbox("workspace_exclusions::apple::offline_install_concurrent_containers_host_reinstall_forced_stop_and_retry");
    super::prepare_host_node_tools(&mut s);
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let root = s.work().join("workspace");
    probe::materialize(&root);
    let env = support::env_snapshot(&s);
    let runtime = ContainerRuntime::apple_in(env.clone());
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
    let image = pinned_image(&s);
    assert!(
        runtime.image_exists(&image),
        "BLOCKED[workspace-node-fixture]: immutable Node image is not preloaded"
    );
    host_install(&s, &root);
    probe::prove_lifecycle(
        &probe::Proof {
            image: &image,
            ..proof
        },
        || host_install(&s, &root),
        |container| {
            s.command("container")
                .args(["kill", "--signal", "KILL", container.container_id()])
                .run()
                .assert_success();
        },
    );
    s.finish();
}

#[test]
fn files_and_missing_paths_refuse_without_modifying_the_checkout() {
    let mut s = support::sandbox("workspace_exclusions::apple::files_and_missing_paths_refuse_without_modifying_the_checkout");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let env = support::env_snapshot(&s);
    probe::prove_refusals(&probe::Proof {
        runtime: &ContainerRuntime::apple_in(env.clone()),
        env: &env,
        image: "unused",
        root: &s.work().join("unsupported"),
        builtin: false,
    });
    s.finish();
}

#[test]
fn excluded_files_are_absent_and_guest_creation_does_not_change_host_files() {
    let mut s = support::sandbox("workspace_exclusions::apple::excluded_files_are_absent_and_guest_creation_does_not_change_host_files");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let env = support::env_snapshot(&s);
    let runtime = ContainerRuntime::apple_in(env.clone());
    let root = s.work().join("selective-absence");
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
    let image = pinned_image(&s);
    assert!(
        runtime.image_exists(&image),
        "BLOCKED[workspace-node-fixture]: immutable Node image is not preloaded"
    );
    probe::prove_selective_absence(&probe::Proof {
        image: &image,
        ..proof
    });
    s.finish();
}
