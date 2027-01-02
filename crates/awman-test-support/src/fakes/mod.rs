//! Verified fakes. Each fake has a conformance pair in the gate manifest
//! (`[fakes.<id>] fake_test = …, real_test = …`): the same
//! [`crate::conformance`] checks run against the fake in `component` and
//! against the real thing in `boundary`, so hermetic tests cannot drift from
//! reality.

mod cli;
mod git_http;
mod registry;
mod work_server;

pub use cli::{Call, FakeCli, Rule, FAKE_PROTOCOL};
pub use git_http::{FakeGitHttp, GitHttpBuilder, GitHttpFault, GitHttpRequest};
pub use registry::FakeRegistry;
pub use work_server::FakeWorkServer;

/// awman's own Docker network exists already, so a launch creates none.
pub fn docker_network(docker: &FakeCli) {
    let network = "a9".repeat(32);
    docker
        .on(&["network", "ls"])
        .stdout(&format!("{network}\n"));
    docker
        .on(&["network", "inspect", "--format"])
        .stdout(&format!(
            concat!(
                r#"{{"id":"{}","driver":"bridge","created":"2026-01-01T00:00:00Z","#,
                r#""options":{{"com.docker.network.bridge.enable_icc":"false"}},"#,
                r#""labels":{{"awman":"true"}}}}"#,
                "\n"
            ),
            network
        ));
}

/// Install the rules a fake `docker` needs to pass
/// [`crate::conformance::docker_cli`]. Engine tests add their own rules on
/// top (a longer argument prefix wins).
pub fn docker_cli_baseline(docker: &FakeCli) {
    docker
        .on(&["version", "--format", "{{.Client.Version}}"])
        .stdout("27.5.1\n");
    docker
        .on(&["info", "--format", "{{.ServerVersion}}"])
        .stdout("27.5.1\n");
    // Not this machine's name: a test that wants the bridge to be reachable
    // says so.
    docker
        .on(&["info", "--format", "{{.Name}}\t{{json .SecurityOptions}}"])
        .stdout("fake-docker\t[]\n");
    docker
        .on(&["network", "inspect", "bridge"])
        .stdout("172.17.0.1\n\n");
    docker_network(docker);
    docker
        .on(&["image", "inspect"])
        .stderr("Error response from daemon: No such image: awman-conformance-missing:none\n")
        .exit(1);
    // Only for the conformance name: a test states its own containers.
    let missing = "awman-conformance-missing";
    docker.on(&[
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        &format!("name={missing}"),
    ]);
    docker.on(&[
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        &format!("label={missing}=yes"),
    ]);
    for stop in [vec!["stop", "-t", "1", missing], vec!["rm", missing]] {
        docker
            .on(&stop)
            .stderr(&format!(
                "Error response from daemon: No such container: {missing}\n"
            ))
            .exit(1);
    }
    docker.on(&["rm", "-f", missing]).stderr(&format!(
        "Error response from daemon: No such container: {missing}\n"
    ));
}
