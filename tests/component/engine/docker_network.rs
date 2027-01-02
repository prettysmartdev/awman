//! awman's own Docker network, as the Docker CLI sees it: created once,
//! shared by parallel launches, and never replaced by another network.

use awman::engine::container::background::{BackgroundContainer, BackgroundLaunchRequest};
use awman::engine::container::ContainerRuntime;
use awman::engine::error::EngineError;
use awman_test_support::fakes::FakeCli;
use awman_test_support::TestSandbox;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;

const LIST: [&str; 6] = [
    "network",
    "ls",
    "--quiet",
    "--no-trunc",
    "--filter",
    "name=^awman-agents$",
];

fn id(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn network(digit: char, created: &str, label: serde_json::Value, traffic: &str) -> String {
    json!({"id": id(digit), "driver": "bridge", "created": created, "labels": label,
        "options": {"com.docker.network.bridge.enable_icc": traffic}})
    .to_string()
}

fn ours(digit: char) -> String {
    let created = "2026-01-01T00:00:00Z";
    network(digit, created, json!({"awman": "true"}), "false")
}

struct World {
    sandbox: TestSandbox,
    docker: FakeCli,
}

impl World {
    fn new(test: &'static str) -> Self {
        let mut sandbox = crate::support::sandbox(test);
        sandbox.env_mut().set("AWMAN_TEST_DOCKER", "1");
        let docker = sandbox.install_fake(crate::support::fake_cli_exe(), "docker");
        docker.on(&["run"]).stdout("started\n");
        for end in ["stop", "rm"] {
            docker.on(&[end]);
        }
        Self { sandbox, docker }
    }

    /// The networks of the name that Docker has from now on.
    fn has(&self, networks: &[String]) {
        let ids: String = networks
            .iter()
            .map(|row| {
                let row: serde_json::Value = serde_json::from_str(row).unwrap();
                format!("{}\n", row["id"].as_str().unwrap())
            })
            .collect();
        self.docker.on(&LIST).stdout(&ids);
        self.docker
            .on(&["network", "inspect", "--format"])
            .stdout(&(networks.join("\n") + "\n"));
    }

    fn launch(&self) -> Result<BackgroundContainer, EngineError> {
        let runtime = ContainerRuntime::docker_in(crate::support::env_snapshot(&self.sandbox));
        runtime.launch_background(&BackgroundLaunchRequest {
            host_access: false,
            private_git: None,
            labels: &[],
            secret_env: &[],
            name: None,
            image: "image",
            workdir: &self.sandbox.work(),
            env: &HashMap::new(),
            literal_env: &HashMap::new(),
            overlays: &[],
            builtin_launch: None,
        })
    }

    fn calls(&self, start: &[&str]) -> Vec<Vec<String>> {
        let calls = self.docker.calls().into_iter().map(|call| call.argv);
        calls
            .filter(|argv| {
                argv.starts_with(&start.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            })
            .collect()
    }

    /// The `--network` value of every `docker run`.
    fn joined(&self) -> Vec<String> {
        let value = |argv: Vec<String>| {
            let at = argv.iter().position(|arg| arg == "--network");
            argv[at.expect("a container joins a network") + 1].clone()
        };
        self.calls(&["run"]).into_iter().map(value).collect()
    }
}

#[test]
fn an_existing_network_is_reused() {
    let w = World::new("engine::docker_network::an_existing_network_is_reused");
    w.has(&[ours('a')]);
    for _ in 0..2 {
        w.launch().unwrap().kill().unwrap();
    }
    assert_eq!(w.joined(), [id('a'), id('a')]);
    assert!(w.calls(&["network", "create"]).is_empty());
}

/// Both launches find no network and ask for one. Docker refuses the second
/// request, and that launch joins the network of the first.
#[test]
fn a_launch_that_loses_the_creation_race_joins_the_winners_network() {
    let w = World::new(
        "engine::docker_network::a_launch_that_loses_the_creation_race_joins_the_winners_network",
    );
    w.docker.on(&LIST);
    w.docker
        .on(&["network", "inspect", "bridge"])
        .stdout("1400\n");
    w.docker
        .on(&["network", "create"])
        .stderr("Error response from daemon: network with name awman-agents already exists\n")
        .exit(1)
        .hold_until_released();
    std::thread::scope(|scope| {
        let launch = scope.spawn(|| w.launch().map(|container| container.kill()));
        w.docker.wait_until_held(Duration::from_secs(20));
        w.has(&[ours('a')]);
        w.docker.release();
        launch.join().unwrap().unwrap().unwrap();
    });
    assert_eq!(w.joined(), [id('a')]);
    // The daemon's own MTU goes along; Docker applies it to its default
    // network only.
    let create = [
        "network",
        "create",
        "--driver",
        "bridge",
        "--label",
        "awman=true",
        "--opt",
        "com.docker.network.bridge.enable_icc=false",
        "--opt",
        "com.docker.network.driver.mtu=1400",
        "awman-agents",
    ];
    assert_eq!(w.calls(&["network", "create"]), [create]);
}

/// An old engine can make one network for each of two parallel requests, and
/// starts no container while both are there.
#[test]
fn of_two_networks_the_oldest_is_used_and_the_other_removed() {
    let w = World::new(
        "engine::docker_network::of_two_networks_the_oldest_is_used_and_the_other_removed",
    );
    let label = json!({"awman": "true"});
    w.has(&[
        network('a', "2026-01-01T00:00:00.95Z", label.clone(), "false"),
        network('b', "2026-01-01T00:00:00.9Z", label.clone(), "false"),
    ]);
    w.docker.on(&["network", "rm"]);
    w.launch().unwrap().kill().unwrap();
    assert_eq!(w.joined(), [id('b')]);
    let removals = || w.calls(&["network", "rm"]);
    assert_eq!(removals(), [["network".into(), "rm".into(), id('a')]]);

    // None is removed when one of them is not awman's.
    w.has(&[
        network('a', "2026-01-01T00:00:00.95Z", json!({}), "false"),
        network('b', "2026-01-01T00:00:00.9Z", label, "false"),
    ]);
    assert!(w.launch().is_err());
    assert_eq!(removals().len(), 1);
}

/// Launches of one process never ask for two networks.
#[test]
fn parallel_launches_of_one_process_create_one_network() {
    let w =
        World::new("engine::docker_network::parallel_launches_of_one_process_create_one_network");
    w.docker.on(&LIST);
    w.docker
        .on(&["network", "inspect", "bridge"])
        .stdout("1400\n");
    w.docker
        .on(&["network", "create"])
        .stdout("created\n")
        .hold_until_released();
    std::thread::scope(|scope| {
        let launches =
            [(); 4].map(|()| scope.spawn(|| w.launch().map(|container| container.kill())));
        w.docker.wait_until_held(Duration::from_secs(20));
        // Every launch has found nothing and waits for the one that creates.
        awman_test_support::wait_for("the launches look", Duration::from_secs(20), || {
            (w.calls(&LIST).len() == 5).then_some(())
        });
        w.has(&[ours('a')]);
        w.docker.release();
        for launch in launches {
            launch.join().unwrap().unwrap().unwrap();
        }
    });
    assert_eq!(w.calls(&["network", "create"]).len(), 1);
    assert_eq!(w.joined(), [id('a'), id('a'), id('a'), id('a')]);
}

#[test]
fn a_network_awman_cannot_use_stops_the_launch() {
    let w = World::new("engine::docker_network::a_network_awman_cannot_use_stops_the_launch");
    let created = "2026-01-01T00:00:00Z";
    let label = json!({"awman": "true"});
    for (found, problem) in [
        (
            network('a', created, json!({}), "false"),
            "was not created by awman",
        ),
        (
            network('a', created, json!(null), "false"),
            "was not created by awman",
        ),
        (
            network('a', created, label, "true"),
            "allows traffic between containers",
        ),
    ] {
        w.has(&[found]);
        let error = w.launch().err().expect("the launch stops").to_string();
        for part in [problem, "awman-agents", "docker network rm"] {
            assert!(error.contains(part), "{part:?} is missing from {error}");
        }
    }
    // A network that cannot be made stops it too, with Docker's reason.
    w.docker.on(&LIST);
    w.docker.on(&["network", "inspect", "bridge"]).exit(1);
    w.docker
        .on(&["network", "create"])
        .stderr("all predefined address pools have been fully subnetted\n")
        .exit(1);
    let error = w.launch().err().expect("the launch stops").to_string();
    assert!(error.contains("fully subnetted"), "{error}");
    assert!(w.calls(&["run"]).is_empty(), "nothing was started");
}
