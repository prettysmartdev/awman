//! A service on this machine under one name: what a real container resolves
//! and reaches, and the address that awman gives to the service.

use super::engine::{Cleanup, Engine};
use crate::support;
use awman::engine::agent_runtime::AgentRuntimeEngine;
use awman::engine::container::background::BackgroundLaunchRequest;
use awman::engine::container::ContainerRuntime;
use awman::engine::error::EngineError;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Answers one request.
fn serve_once(listener: TcpListener) -> (u16, std::thread::JoinHandle<()>) {
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().expect("a request");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut request = [0; 1024];
        let _ = client.read(&mut request);
        let answer = "HTTP/1.0 200 OK\r\nContent-Length: 14\r\n\r\nhost-reachable";
        client.write_all(answer.as_bytes()).unwrap();
    });
    (port, server)
}

/// A container reaches a service that listens at the address awman reports,
/// and at no other, also when its image brings its own `/etc/hosts`. Without
/// host access the name does not exist.
#[test]
fn the_host_name_reaches_a_service_at_the_reported_address() {
    let mut sandbox = support::sandbox(
        "docker::host_access::the_host_name_reaches_a_service_at_the_reported_address",
    );
    let engine = Engine::grant(&mut sandbox);
    let base = engine.base_image();
    let runtime = ContainerRuntime::docker_in(engine.snapshot());
    // Status deliberately omits the address when its short probe times out.
    // Arrange an available address as the component fixture does; the real
    // container traffic below still gets one attempt and its original limits.
    let address = awman_test_support::wait_for(
        "the local Docker host address",
        Duration::from_secs(20),
        || match AgentRuntimeEngine::host_access_address(&runtime) {
            Ok(Some(address)) => Some(address),
            Ok(None) => panic!("BLOCKED[docker]: the engine does not run on this machine"),
            Err(EngineError::Container(message)) if message == "docker timed out" => None,
            Err(error) => panic!("Docker host address: {error}"),
        },
    );
    assert!(
        !address.is_unspecified() && !address.is_loopback(),
        "{address}"
    );

    let cleanup = Cleanup::new(&engine);
    let image = engine.unique_tag("awman-boundary-hosts");
    let (dockerfile, context) = engine.write_context(
        "hosts",
        &format!("FROM {base}\nCOPY hosts /etc/hosts\nRUN true\n"),
    );
    std::fs::write(context.join("hosts"), "192.0.2.1 host.awman.internal\n").unwrap();
    cleanup.build_image(&image, &dockerfile, &context);

    let workdir = engine.sandbox.work();
    for host_access in [true, false] {
        let name = engine.unique_name("awman-boundary-host-access");
        cleanup.container(&name);
        let container = runtime
            .launch_background(&BackgroundLaunchRequest {
                host_access,
                private_git: None,
                labels: &[("awman.test.owner".into(), cleanup.owner_token().into())],
                secret_env: &[],
                name: Some(&name),
                image: &image,
                workdir: &workdir,
                env: &HashMap::new(),
                literal_env: &Default::default(),
                overlays: &[],
                builtin_launch: None,
            })
            .expect("a background container starts");
        cleanup.created_container(&name);
        let hosts = container.exec("cat /etc/hosts", None);
        let served = host_access.then(|| {
            let (port, server) = serve_once(engine.sandbox.ports().tcp_listener_at(address));
            let fetch = format!("wget -q -T 5 -O - http://host.awman.internal:{port}/");
            let answer = container.exec(&fetch, None);
            if answer.as_ref().is_ok_and(|answer| answer.exit_code == 0) {
                server.join().expect("the service answered");
            }
            answer
        });
        container.kill().expect("the container is removed");
        let hosts = hosts.expect("exec reads /etc/hosts").stdout;
        let line = format!("{address}\thost.awman.internal");
        assert_eq!(hosts.contains(&line), host_access, "{hosts}");
        assert!(!hosts.contains("192.0.2.1"), "the image's file is not used");
        if let Some(answer) = served {
            let answer = answer.expect("exec runs wget");
            assert_eq!(answer.stdout, "host-reachable", "{}", answer.stderr);
        }
    }
    drop(cleanup);
    sandbox.finish();
}
