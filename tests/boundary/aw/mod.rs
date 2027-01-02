//! Boundary tests: the released aw, installed by the shipped template and
//! launched by the real `awman`, on Docker and on Apple Containers. The steps
//! are shared with the builtin runtime (`tests/guest/aw`).
use crate::support::{
    self,
    aw_journey::{Owned, Store, World},
};
use awman_test_support::capability::{AppleContainers, Docker};
use serde_json::json;

fn journey(id: &'static str, store: Store, steps: impl Fn(&World<'_>)) {
    // Before any capability, so that a missing release is named as such.
    support::aw_journey::release_pins();
    let mut sandbox = support::sandbox(id);
    let (cli, kind) = match store {
        Store::Docker => {
            let docker = sandbox.require::<Docker>();
            sandbox.grant(&docker);
            (docker.cli.clone(), "docker")
        }
        Store::Apple => {
            let apple = sandbox.require::<AppleContainers>();
            sandbox.grant(&apple);
            (apple.cli.clone(), "apple")
        }
    };
    {
        let world = World::new(
            &sandbox,
            support::awman_exe(),
            awman::data::templates::project_dockerfile_dev(),
            json!({ "kind": kind }),
        );
        let _owned = Owned {
            sandbox: &sandbox,
            cli,
            store,
            tags: world.tags(),
        };
        world.ready(support::aw_journey::BUILD);
        steps(&world);
    }
    sandbox.finish();
}

#[test]
fn docker_one_shot() {
    journey("aw::docker_one_shot", Store::Docker, |w| {
        w.one_shot_journey()
    });
}

#[test]
fn docker_interactive() {
    journey("aw::docker_interactive", Store::Docker, |w| {
        w.interactive_journey()
    });
}

#[test]
fn docker_resume_in_a_new_container() {
    journey("aw::docker_resume_in_a_new_container", Store::Docker, |w| {
        w.resume_journey()
    });
}

#[test]
fn apple_one_shot() {
    journey("aw::apple_one_shot", Store::Apple, |w| w.one_shot_journey());
}

#[test]
fn apple_interactive() {
    journey("aw::apple_interactive", Store::Apple, |w| {
        w.interactive_journey()
    });
}

#[test]
fn apple_resume_in_a_new_container() {
    journey("aw::apple_resume_in_a_new_container", Store::Apple, |w| {
        w.resume_journey()
    });
}

#[test]
fn docker_reviewed_workspace() {
    journey("aw::docker_reviewed_workspace", Store::Docker, |w| {
        w.reviewed_workspace_journey()
    });
}

#[test]
fn apple_reviewed_workspace() {
    journey("aw::apple_reviewed_workspace", Store::Apple, |w| {
        w.reviewed_workspace_journey()
    });
}

#[test]
fn docker_kept_fork() {
    journey("aw::docker_kept_fork", Store::Docker, |w| w.fork_journey());
}

#[test]
fn docker_widening_change() {
    journey("aw::docker_widening_change", Store::Docker, |w| {
        w.widening_journey()
    });
}

#[test]
fn apple_kept_fork() {
    journey("aw::apple_kept_fork", Store::Apple, |w| w.fork_journey());
}

#[test]
fn apple_widening_change() {
    journey("aw::apple_widening_change", Store::Apple, |w| {
        w.widening_journey()
    });
}
