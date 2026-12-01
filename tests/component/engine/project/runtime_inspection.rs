//! Labeled-container inspection through the runtime capability (WI 0118).
//! Sandboxes are named `engine::project::runtime_inspection::<test name>`.

use crate::support;
use awman::engine::{agent_runtime::AgentRuntimeEngine, container::runtime::ContainerRuntime};
use awman_test_support::fakes::{docker_cli_baseline, FakeCli};

fn runtime(
    id: &'static str,
    output: &str,
    exit: i32,
) -> (awman_test_support::TestSandbox, FakeCli, ContainerRuntime) {
    let mut sandbox = support::sandbox(id);
    sandbox.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    docker_cli_baseline(&docker);
    docker.on(&["ps"]).stdout(output).exit(exit);
    let env = support::env_snapshot(&sandbox);
    (sandbox, docker, ContainerRuntime::docker_in(env))
}

fn project_id() -> awman::data::project::ProjectId {
    "11111111-1111-4111-8111-111111111111".parse().unwrap()
}

#[test]
fn finds_any_project_container_including_stopped_ones() {
    let (_sandbox, docker, runtime) = runtime(
        "engine::project::runtime_inspection::finds_any_project_container_including_stopped_ones",
        "container-id\n",
        0,
    );
    assert!(runtime.project_resources_present(project_id()).unwrap());
    let query = docker
        .calls()
        .into_iter()
        .find(|c| c.argv.first().is_some_and(|a| a.as_str() == "ps"))
        .unwrap();
    assert!(
        query.argv.iter().any(|a| a.as_str() == "-a"),
        "{:?}",
        query.argv
    );
    // The project label alone: a narrower filter could miss a container the
    // crashed use started and report it absent.
    let filters: Vec<_> = query
        .argv
        .iter()
        .filter(|a| a.starts_with("label="))
        .collect();
    assert_eq!(
        filters,
        [&format!("label=awman.project={}", project_id())],
        "{:?}",
        query.argv
    );
}

#[test]
fn proves_absence_after_a_successful_query() {
    let (_sandbox, _docker, runtime) = runtime(
        "engine::project::runtime_inspection::proves_absence_after_a_successful_query",
        "",
        0,
    );
    assert!(!runtime.project_resources_present(project_id()).unwrap());
}

#[test]
fn runtime_query_failure_is_not_treated_as_absence() {
    let (_sandbox, _docker, runtime) = runtime(
        "engine::project::runtime_inspection::runtime_query_failure_is_not_treated_as_absence",
        "",
        1,
    );
    assert!(runtime.project_resources_present(project_id()).is_err());
}

/// Review finding H2: the endpoint identity a project-use marker records is
/// the daemon ID, and an unreadable identity is an error (never a guess).
#[test]
fn the_endpoint_identity_is_the_docker_daemon_id() {
    let (_sandbox, docker, runtime) = runtime(
        "engine::project::runtime_inspection::the_endpoint_identity_is_the_docker_daemon_id",
        "",
        0,
    );
    docker.on(&["info"]).stdout("ABCD:1234\n");
    assert_eq!(
        runtime.project_runtime_endpoint().unwrap(),
        "docker:ABCD:1234"
    );
    docker.on(&["info"]).stdout("").exit(1);
    assert!(runtime.project_runtime_endpoint().is_err());
}
