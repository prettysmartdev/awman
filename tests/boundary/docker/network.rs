//! awman's own network on a real engine: what containers on it reach.
//!
//! The network is shared by every test of the run, so no test removes it or
//! puts another one in its place.

use super::engine::{Cleanup, Engine};
use crate::support;
use awman::data::cleanup::{CleanupCategory, Disposition, ProtectedImages, ReferenceRoots};
use awman::engine::agent_runtime::AgentRuntimeEngine;
use awman::engine::cleanup::{
    docker::DockerCleanup, CleanupControl, CleanupRequest, CleanupSource,
};
use awman::engine::container::background::{BackgroundContainer, BackgroundLaunchRequest};
use awman::engine::container::ContainerRuntime;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

/// DNS and a connection, to the registry that the base image comes from.
const CONNECT: &str = "for i in 1 2 3; do \
    nc -w 5 registry-1.docker.io 443 </dev/null && exit 0; sleep 1; done; exit 1";

fn sh(container: &BackgroundContainer, command: &str) -> (i32, String) {
    let output = container.exec(command, None).expect("exec runs");
    (output.exit_code, output.stdout.trim().to_string())
}

/// Two containers launched at once join one network. Neither reaches a port
/// of the other; both reach the host service by name, and the
/// internet as a container on Docker's default network does.
#[test]
fn containers_reach_the_host_and_the_internet_but_not_each_other() {
    let mut sandbox = support::sandbox(
        "docker::network::containers_reach_the_host_and_the_internet_but_not_each_other",
    );
    let engine = Engine::grant(&mut sandbox);
    let image = engine.base_image();
    let runtime = ContainerRuntime::docker_in(engine.snapshot());
    let host = AgentRuntimeEngine::host_access_address(&runtime)
        .expect("Docker answers")
        .unwrap_or_else(|| panic!("BLOCKED[docker]: the engine does not run on this machine"));

    let cleanup = Cleanup::new(&engine);
    let workdir = engine.sandbox.work();
    let names = ["one", "two"].map(|n| engine.unique_name(&format!("awman-boundary-net-{n}")));
    for name in &names {
        cleanup.container(name);
    }
    let labels = [("awman.test.owner".into(), cleanup.owner_token().into())];
    let launched: Vec<BackgroundContainer> = std::thread::scope(|scope| {
        let (runtime, image, workdir, labels) = (&runtime, &image, &workdir, &labels);
        let launches = names.each_ref().map(|name| {
            scope.spawn(move || {
                runtime.launch_background(&BackgroundLaunchRequest {
                    host_access: true,
                    private_git: None,
                    labels,
                    secret_env: &[],
                    name: Some(name),
                    image,
                    workdir,
                    env: &HashMap::new(),
                    literal_env: &Default::default(),
                    overlays: &[],
                    builtin_launch: None,
                })
            })
        });
        launches
            .map(|launch| launch.join().unwrap().expect("a container starts"))
            .into()
    });

    let format = "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}";
    for name in &names {
        let joined = engine.run_ok(&["container", "inspect", "--format", format, name]);
        assert_eq!(joined, "awman-agents");
    }
    // Cleanup sees the real engine's description of them and keeps it.
    if engine.docker.host.starts_with("unix:///") {
        let source = DockerCleanup::with_env(engine.docker.host.clone(), engine.snapshot());
        let inventory = source.inventory(&CleanupRequest::new(
            Arc::new(ReferenceRoots::unknown()),
            Arc::new(ProtectedImages::none()),
            CleanupControl::unbounded(),
        ));
        let mut networks = inventory.candidates.iter();
        let network = networks.find(|item| item.category == CleanupCategory::RuntimeNetwork);
        let disposition = &network.expect("the network is listed").disposition;
        assert!(
            matches!(disposition, Disposition::Retained { reason }
                if reason.detail.contains("a container still uses it")),
            "{disposition:?}"
        );
    }

    let serve = "mkdir /tmp/www && echo peer-reachable > /tmp/www/index.html && \
                 httpd -p 8080 -h /tmp/www && hostname -i";
    let addresses: Vec<String> = launched
        .iter()
        .map(|container| {
            let (code, address) = sh(container, serve);
            assert_eq!(code, 0, "the container serves a port: {address}");
            address
        })
        .collect();
    // The same connection from Docker's default network, for comparison.
    let plain = engine.unique_name("awman-boundary-net-default");
    cleanup.container(&plain);
    let owner = cleanup.owner_label();
    let online = engine
        .run(&[
            "run", "--rm", "--name", &plain, "--label", &owner, &image, "sh", "-c", CONNECT,
        ])
        .exit
        .success();
    eprintln!("internet access from Docker's default network: {online}");
    for (at, container) in launched.iter().enumerate() {
        let fetch = |address: &str| {
            let url = format!("wget -q -T 3 -O - http://{address}:8080/");
            sh(container, &url)
        };
        // No second way to the peer: Docker's rule covers the IPv4 network.
        let (_, link_local) = sh(container, "grep fe80 /proc/net/if_inet6");
        assert_eq!(link_local, "", "a link-local IPv6 address");
        // The port is open at this address, so only the network is between.
        let own = fetch(&addresses[at]);
        assert_eq!(own, (0, "peer-reachable".into()));
        let (code, answer) = fetch(&addresses[1 - at]);
        assert!(code != 0 && answer.is_empty(), "peer answered: {answer}");

        let listener = engine.sandbox.ports().tcp_listener_at(host);
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().expect("a request");
            let limit = Some(Duration::from_secs(10));
            client.set_read_timeout(limit).unwrap();
            let _ = client.read(&mut [0; 1024]);
            let answer = "HTTP/1.0 200 OK\r\nContent-Length: 14\r\n\r\nhost-reachable";
            client.write_all(answer.as_bytes()).unwrap();
        });
        let url = format!("wget -q -T 5 -O - http://host.awman.internal:{port}/");
        assert_eq!(sh(container, &url), (0, "host-reachable".into()));
        server.join().expect("the service answered");

        assert_eq!(
            sh(container, CONNECT).0,
            i32::from(!online),
            "internet access differs"
        );
    }
    for container in launched {
        container.kill().expect("the container is removed");
    }
    drop(cleanup);
    sandbox.finish();
}
