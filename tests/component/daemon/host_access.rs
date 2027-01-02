//! One host address: what `GET /v1/status` says about it, and which
//! containers get the name.
#![cfg(unix)]
use super::lease_exec::{Host, Options};
use super::support::{Api, Served};
use crate::support;
use awman::command::daemon_api::keys;
use awman_test_support::fakes::{Call, FakeCli};
use awman_test_support::{wait_for_async, TestSandbox};
use serde_json::{json, Value};
use std::time::Duration;

const NAME: &str = "host.awman.internal";
const MAPPING: &str = "host.awman.internal:host-gateway";

/// Docker's answers about the daemon's machine and its default bridge.
fn daemon_on(docker: &FakeCli, machine: &str) {
    docker
        .on(&["info", "--format", "{{.Name}}\t{{json .SecurityOptions}}"])
        .stdout(&format!("{machine}\t[\"name=seccomp,profile=builtin\"]\n"));
}

fn gateway(docker: &FakeCli, address: &str) {
    docker
        .on(&["network", "inspect", "bridge"])
        .stdout(&format!("{address}\n"));
}

fn this_machine() -> String {
    let name = nix::unistd::gethostname().unwrap();
    name.into_string().unwrap()
}

/// A daemon whose Docker runs on this machine and has a loopback gateway,
/// which a test can bind on every host.
struct World {
    server: Api,
    owner: Served,
    docker: FakeCli,
}

impl World {
    async fn start(s: &mut TestSandbox, config: Value) -> Self {
        // awman takes a `docker` below the temp directory for a fake.
        let temp_root = s.root().display().to_string();
        s.env_mut().set("TMPDIR", temp_root);
        let mut fake = None;
        let server = Api::with_docker(s, config, |docker| {
            daemon_on(docker, &this_machine());
            gateway(docker, "127.0.0.1");
            fake = Some(docker.clone());
        })
        .await;
        // Every request asks Docker again.
        server.api.host_access.set_window(Duration::ZERO);
        let owner = server.serve_owner_on_private_address(s).await;
        let docker = fake.unwrap();
        Self {
            server,
            owner,
            docker,
        }
    }

    async fn status(&self) -> Value {
        let request =
            self.server
                .request_at(&self.owner.base, "GET", "/v1/status", None, None, None);
        let (code, status) = request.await;
        assert_eq!(code, 200, "{status}");
        // The field and the capability always come together.
        let advertised = capabilities(&status).contains(&"host_access".to_string());
        assert_eq!(advertised, status.get("host_access").is_some(), "{status}");
        status
    }

    /// Wait for `address`. A loaded machine can take longer to answer than
    /// one status request waits.
    async fn reports(&self, address: Option<&str>) {
        let expected = address.map(|address| json!({"name": NAME, "address": address}));
        wait_for_async("the host address", Duration::from_secs(20), || async {
            (self.status().await.get("host_access") == expected.as_ref()).then_some(())
        })
        .await;
    }

    async fn stop(self) {
        self.owner.stop().await;
        self.server.shutdown().await;
    }
}

fn capabilities(status: &Value) -> Vec<String> {
    let mut found = Vec::new();
    collect(status, &mut found);
    found
}

fn collect(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "capabilities" {
                    let names = value.as_array().into_iter().flatten();
                    found.extend(names.filter_map(|name| name.as_str().map(String::from)));
                }
                collect(value, found);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_tells_the_owner_the_address_that_docker_has_now() {
    let mut s = support::sandbox(
        "daemon::host_access::status_tells_the_owner_the_address_that_docker_has_now",
    );
    let world = World::start(&mut s, json!({"network": {"hostPorts": [4100]}})).await;
    world.reports(Some("127.0.0.1")).await;

    // A key from the network learns neither the address nor that there is one.
    let key = keys::keys_create(&world.server.api, "reader").unwrap().key;
    s.redact(&key);
    let (code, status) = world.server.get("/v1/status", Some(&key)).await;
    assert_eq!(code, 200, "{status}");
    assert_eq!(status.get("host_access"), None);
    assert!(!capabilities(&status).contains(&"host_access".into()));

    // Neither does a web page that the owner has open.
    let request = world.server.request_at(
        &world.owner.base,
        "GET",
        "/v1/status",
        None,
        Some("https://page.example"),
        None,
    );
    let (code, status) = request.await;
    assert_eq!(code, 200, "{status}");
    assert_eq!(status.get("host_access"), None);
    assert!(!capabilities(&status).contains(&"host_access".into()));

    // A restarted Docker has another bridge.
    gateway(&world.docker, "127.0.0.2");
    #[cfg(target_os = "linux")]
    world.reports(Some("127.0.0.2")).await;

    // An address of another machine, any address and no answer are no address.
    for answer in ["192.0.2.1", "0.0.0.0", ""] {
        gateway(&world.docker, "127.0.0.1");
        world.reports(Some("127.0.0.1")).await;
        gateway(&world.docker, answer);
        world.reports(None).await;
    }
    gateway(&world.docker, "127.0.0.1");
    world.reports(Some("127.0.0.1")).await;
    world
        .docker
        .on(&["network", "inspect", "bridge"])
        .stderr("Cannot connect to the Docker daemon\n")
        .exit(127);
    world.reports(None).await;

    // The daemon runs in a virtual machine: its bridge is not here.
    gateway(&world.docker, "127.0.0.1");
    world.reports(Some("127.0.0.1")).await;
    daemon_on(&world.docker, "docker-desktop");
    world.reports(None).await;
    world.stop().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_docker_that_hangs_costs_status_little_and_gives_no_address() {
    let mut s = support::sandbox(
        "daemon::host_access::a_docker_that_hangs_costs_status_little_and_gives_no_address",
    );
    let world = World::start(&mut s, json!({"network": {"hostPorts": [4100]}})).await;
    world.reports(Some("127.0.0.1")).await;
    world
        .docker
        .on(&["network", "inspect", "bridge"])
        .hold_until_released();
    // Clients of the readiness probe wait five seconds, as `request_at` does.
    assert_eq!(world.status().await.get("host_access"), None);
    world.docker.release();
    world.stop().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_host_ports_docker_is_not_asked() {
    let mut s = support::sandbox("daemon::host_access::without_host_ports_docker_is_not_asked");
    let world = World::start(&mut s, json!({})).await;
    assert_eq!(world.status().await.get("host_access"), None);
    let calls = world.docker.calls();
    assert!(calls.iter().all(|call| call.argv[0] != "network"));
    world.stop().await;
    s.finish();
}

/// One agent step and one teardown step, which runs in its own container.
const WORKFLOW: &str = r#"
[[steps]]
name = "only"
prompt = "do it"

[[teardown]]
type = "run_shell"
command = "echo done"
"#;

/// The containers that a workflow starts with `config`: agent and phase.
async fn containers(id: &'static str, config: Value) -> [Call; 2] {
    let options = Options {
        pull: false,
        push_sessions: true,
        extra: config,
        ..Options::default()
    };
    let host = Host::start(
        id,
        options,
        |_| {},
        |docker| {
            docker.on(&["exec"]).stdout("phase step finished\n");
        },
    )
    .await;
    std::fs::write(host.seed.join("host.toml"), WORKFLOW).unwrap();
    let run = json!({
        "session": {"session_type": "local", "workdir": host.seed},
        "command": {"subcommand": "exec workflow", "args": ["host.toml", "--agent", "claude"]},
    });
    let (code, run) = host
        .api()
        .request("POST", "/v1/worker/runs", Some(&host.key), None, Some(run))
        .await;
    assert_eq!(code, 202, "{run}");
    let path = format!(
        "/v1/worker/commands/{}",
        run["command_id"].as_str().unwrap()
    );
    let done = wait_for_async("command finished", Duration::from_secs(30), || async {
        let (_, command) = host.api().get(&path, Some(&host.key)).await;
        matches!(command["status"].as_str(), Some("done" | "error")).then_some(command)
    })
    .await;
    assert_eq!(done["status"], "done", "{done}");
    let mut agents = host.runs();
    let mut phases = host.docker.calls();
    phases.retain(|call| call.argv[0] == "run" && call.argv.iter().any(|arg| arg == "-d"));
    assert_eq!((agents.len(), phases.len()), (1, 1), "{phases:#?}");
    host.finish(|_, _| {}).await;
    let containers = [agents.remove(0), phases.remove(0)];
    // Both join awman's own network, with or without host access.
    for call in &containers {
        let at = call.argv.iter().position(|arg| arg == "--network");
        assert_eq!(call.argv[at.expect("a network") + 1], "a9".repeat(32));
    }
    containers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn docker_containers_get_the_name_when_host_ports_are_set() {
    let id = "daemon::host_access::docker_containers_get_the_name_when_host_ports_are_set";
    for call in containers(id, json!({"network": {"hostPorts": [4100]}})).await {
        let argv = &call.argv;
        let at = argv.iter().position(|arg| arg == "--add-host");
        let at = at.unwrap_or_else(|| panic!("no mapping: {argv:?}"));
        assert_eq!(argv[at + 1], MAPPING);
        let image = argv.iter().position(|arg| arg.ends_with(":latest"));
        assert!(at < image.unwrap(), "an option comes before the image");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn docker_containers_do_not_get_the_name_without_host_ports() {
    let id = "daemon::host_access::docker_containers_do_not_get_the_name_without_host_ports";
    for call in containers(id, json!({})).await {
        assert!(!call.argv.iter().any(|arg| arg.contains(NAME)));
        assert!(!call.argv.iter().any(|arg| arg == "--add-host"));
    }
}
