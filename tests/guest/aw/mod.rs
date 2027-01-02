//! The released aw in the builtin runtime's microVM. The steps are the ones
//! Docker and Apple Containers pass (`tests/boundary/support/aw_journey.rs`);
//! the image is the same build, taken from the host's container store. The
//! guest has no network: aw starts from the image's own component cache.
#[path = "../../boundary/support/aw_journey.rs"]
mod aw_journey;

use crate::support;
use aw_journey::{Owned, Store, World};
#[cfg(target_os = "macos")]
use awman_test_support::capability::AppleContainers;
#[cfg(not(target_os = "macos"))]
use awman_test_support::capability::Docker;
use awman_test_support::capability::Hypervisor;
use serde_json::json;

fn journey(id: &'static str, steps: impl Fn(&World<'_>)) {
    // Before any capability, so that a missing release is named as such.
    aw_journey::release_pins();
    let mut sandbox = support::sandbox(id);
    let vm = sandbox.require::<Hypervisor>();
    sandbox.grant(&vm);
    #[cfg(target_os = "macos")]
    let (store, cli, source) = {
        let apple = sandbox.require::<AppleContainers>();
        sandbox.grant(&apple);
        (
            Store::Apple,
            apple.cli.clone(),
            json!({"type": "apple-local"}),
        )
    };
    #[cfg(not(target_os = "macos"))]
    let (store, cli, source) = {
        let docker = sandbox.require::<Docker>();
        sandbox.grant(&docker);
        (
            Store::Docker,
            docker.cli.clone(),
            json!({"type": "docker-local", "host": docker.host}),
        )
    };
    support::watch(&sandbox);
    {
        let world = World::new(
            &sandbox,
            support::awman_exe(),
            awman::data::templates::project_dockerfile_dev(),
            json!({"kind": "builtin", "builtin": {
                "stateDir": support::state(&sandbox),
                "imageSource": source,
                "builder": {"enabled": true},
                "network": {"mode": "none"},
            }}),
        );
        let _owned = Owned {
            sandbox: &sandbox,
            cli,
            store,
            tags: world.tags(),
        };
        world.ready(aw_journey::BUILD);
        steps(&world);
    }
}

#[test]
fn builtin_one_shot() {
    journey("aw::builtin_one_shot", |w| w.one_shot_journey());
}

#[test]
fn builtin_interactive() {
    journey("aw::builtin_interactive", |w| w.interactive_journey());
}

#[test]
fn builtin_resume_in_a_new_microvm() {
    journey("aw::builtin_resume_in_a_new_microvm", |w| {
        w.resume_journey()
    });
}

#[test]
fn builtin_reviewed_workspace() {
    journey("aw::builtin_reviewed_workspace", |w| {
        w.reviewed_workspace_journey()
    });
}

#[test]
fn builtin_kept_fork() {
    journey("aw::builtin_kept_fork", |w| w.fork_journey());
}

#[test]
fn builtin_widening_change() {
    journey("aw::builtin_widening_change", |w| w.widening_journey());
}
