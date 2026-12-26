//! Stopping a Docker or Apple container (#191): one stop and one remove, a
//! container that is already gone is stopped, and a runtime that cannot be
//! asked is never read as gone.

use awman::data::session::AgentHandle;
use awman::engine::agent_runtime::session::{self, SessionFrontend};
use awman::engine::agent_runtime::{
    AgentExecution, AgentFrontend, AgentIo, AgentProgress, AgentRuntimeEngine, AgentStatus,
};
use awman::engine::container::options::{ContainerName, ImageRef, ResolvedContainerOptions};
use awman::engine::container::ContainerRuntime;
use awman::engine::error::EngineError;
use awman_test_support::fakes::FakeCli;

const NAME: &str = "awman-stop-fixture";

/// Each runtime's CLI, its stop grace in seconds, the first argument of its
/// listing, and that listing with the fixture container in it.
const RUNTIMES: [(&str, &str, &str, &str); 2] = [
    (
        "docker",
        "10",
        "ps",
        "0123456789abcdef\tawman-stop-fixture\n",
    ),
    (
        "container",
        "5",
        "list",
        r#"[{"status":"running","configuration":{"id":"awman-stop-fixture"}}]"#,
    ),
];

/// Let the fake stand in for the runtime CLI under test isolation.
fn opt_in(s: &mut awman_test_support::TestSandbox) {
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    s.env_mut().set("AWMAN_TEST_APPLE_CONTAINER", "1");
}

fn runtime(s: &awman_test_support::TestSandbox, bin: &str) -> ContainerRuntime {
    let env = crate::support::env_snapshot(s);
    if bin == "docker" {
        ContainerRuntime::docker_in(env)
    } else {
        ContainerRuntime::apple_in(env)
    }
}

fn handle() -> AgentHandle {
    AgentHandle {
        id: NAME.into(),
        name: NAME.into(),
        image_tag: "fixture".into(),
        started_at: awman_time::Utc::now(),
    }
}

/// The `stop`, `rm` and listing calls since `from`, as argv.
fn calls(fake: &FakeCli, from: usize) -> Vec<Vec<String>> {
    fake.calls()[from..]
        .iter()
        .map(|call| call.argv.clone())
        .collect()
}

#[test]
fn a_docker_stop_reports_gone_only_when_the_runtime_confirmed_it() {
    a_stop_reports_gone_only_when_the_runtime_confirmed_it(RUNTIMES[0]);
}

#[test]
fn an_apple_stop_reports_gone_only_when_the_runtime_confirmed_it() {
    a_stop_reports_gone_only_when_the_runtime_confirmed_it(RUNTIMES[1]);
}

fn a_stop_reports_gone_only_when_the_runtime_confirmed_it(
    (bin, grace, list, listed): (&str, &str, &str, &str),
) {
    {
        let mut s = crate::support::sandbox(if bin == "docker" {
            "engine::container_stop::a_docker_stop_reports_gone_only_when_the_runtime_confirmed_it"
        } else {
            "engine::container_stop::an_apple_stop_reports_gone_only_when_the_runtime_confirmed_it"
        });
        opt_in(&mut s);
        let fake = s.install_fake(crate::support::fake_cli_exe(), bin);
        let runtime = runtime(&s, bin);
        let stop = ["stop", "-t", grace, NAME].map(String::from).to_vec();
        let remove = ["rm", NAME].map(String::from).to_vec();
        let empty = if bin == "docker" { "" } else { "[]" };

        // Stopped: exactly one stop with the runtime's grace, one remove.
        fake.on(&["stop"]);
        fake.on(&["rm"]);
        runtime.stop(&handle()).unwrap();
        assert_eq!(calls(&fake, 0), [stop.clone(), remove.clone()], "{bin}");

        // Already gone: both refused, and the listing does not have it.
        let seen = fake.calls().len();
        fake.on(&["stop"]).stderr("no such container\n").exit(1);
        fake.on(&["rm"]).stderr("no such container\n").exit(1);
        fake.on(&[list]).stdout(empty);
        runtime.stop(&handle()).unwrap();
        assert_eq!(calls(&fake, seen)[..2], [stop.clone(), remove.clone()]);
        assert_eq!(calls(&fake, seen)[2][0], list, "{bin}: looked up");

        // Removed on exit by the runtime: the removal fails, but it is gone.
        fake.on(&["stop"]);
        runtime.stop(&handle()).unwrap();

        // Refused and still listed: it may still run.
        fake.on(&["stop"]).stderr("permission denied\n").exit(1);
        fake.on(&[list]).stdout(listed);
        let error = runtime.stop(&handle()).unwrap_err().to_string();
        assert!(
            error.contains("stop") && error.contains("permission denied"),
            "{bin}: {error}"
        );

        // Stopped but not removable: it no longer runs, so the stop worked,
        // and the leftover is for `remove_agent` to report.
        fake.on(&["stop"]);
        fake.on(&["rm"]).stderr("in use\n").exit(1);
        runtime.stop(&handle()).unwrap();

        // Stopped, and then the removal or the lookup gives no usable
        // answer: still stopped, the rest is cleanup.
        fake.on(&[list]).stderr("cannot connect\n").exit(1);
        runtime.stop(&handle()).unwrap();

        // The runtime is down: every call fails, which is not "gone".
        fake.on(&["stop"]).stderr("cannot connect\n").exit(1);
        fake.on(&["rm"]).stderr("cannot connect\n").exit(1);
        fake.on(&[list]).stderr("cannot connect\n").exit(1);
        runtime.stop(&handle()).unwrap_err();
        s.finish();

        // The CLI is not installed.
        let s = crate::support::sandbox(if bin == "docker" {
            "engine::container_stop::docker_is_not_installed"
        } else {
            "engine::container_stop::container_is_not_installed"
        });
        assert!(matches!(
            self::runtime(&s, bin).stop(&handle()),
            Err(EngineError::ContainerRuntimeUnavailable { .. })
        ));
        s.finish();
    }
}

/// A container removed between a listing and its inspect is "not found";
/// one that is still listed, or a runtime that cannot be asked, is an error.
#[test]
fn a_container_that_vanished_since_its_listing_is_not_found() {
    for (bin, _, list, listed) in RUNTIMES {
        let mut s = crate::support::sandbox(
            "engine::container_stop::a_container_that_vanished_since_its_listing_is_not_found",
        );
        opt_in(&mut s);
        let fake = s.install_fake(crate::support::fake_cli_exe(), bin);
        let runtime = runtime(&s, bin);
        let label = || runtime.resource_label(&handle(), "awman.execution");

        fake.on(&["inspect"]).stderr("no such object\n").exit(1);
        fake.on(&[list])
            .stdout(if bin == "docker" { "" } else { "[]" });
        assert!(
            matches!(label(), Err(EngineError::AgentNotFound { .. })),
            "{bin}"
        );

        if bin == "container" {
            // Apple Containers 0.12 answers an empty list instead of failing.
            fake.on(&["inspect"]).stdout("[]");
            assert!(matches!(label(), Err(EngineError::AgentNotFound { .. })));
            fake.on(&["inspect"]).stderr("not found\n").exit(1);
        }

        // Still listed: the inspect failed for another reason.
        fake.on(&[list]).stdout(listed);
        assert!(matches!(label(), Err(EngineError::Container(_))), "{bin}");

        // The runtime is down: that is never "gone".
        fake.on(&[list]).stderr("cannot connect\n").exit(1);
        assert!(matches!(label(), Err(EngineError::Container(_))), "{bin}");
        s.finish();
    }
}

struct Io(Option<AgentIo>);
impl awman::data::message::UserMessageSink for Io {
    fn write_message(&mut self, _: awman::data::message::UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl AgentFrontend for Io {
    fn report_status(&mut self, _: AgentStatus) {}
    fn report_progress(&mut self, _: AgentProgress) {}
    fn take_io(&mut self) -> AgentIo {
        self.0.take().unwrap()
    }
}

#[derive(Default)]
struct Session {
    stop_failed: Vec<String>,
}
impl SessionFrontend for Session {
    fn started(&mut self, _: &AgentExecution) {}
    fn stop_failed(&mut self, error: &EngineError) {
        self.stop_failed.push(error.to_string());
    }
    fn drain_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
    fn finished(&mut self, _: i32) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_run_stops_and_removes_its_container_once_without_a_failure() {
    cancel_a_run(
        "engine::container_stop::cancelling_a_run_stops_and_removes_its_container_once_without_a_failure",
        false,
    )
    .await;
}

/// `run` has started but its container does not exist yet: the runtime
/// refuses the stop and lists nothing. That is not "gone" while `run` lives,
/// so the stop is repeated and reaches the container once it appears.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_container_exists_stops_it_once_it_appears() {
    cancel_a_run(
        "engine::container_stop::a_cancel_before_the_container_exists_stops_it_once_it_appears",
        true,
    )
    .await;
}

async fn cancel_a_run(test: &'static str, before_the_container_exists: bool) {
    for (bin, grace, list, _) in RUNTIMES {
        let mut s = crate::support::sandbox(test);
        opt_in(&mut s);
        let fake = s.install_fake(crate::support::fake_cli_exe(), bin);
        fake.on(&["run"]).hold_until_released();
        // The stop ends the held `run`, as stopping a real container does.
        let exists = {
            let fake = fake.clone();
            move || {
                fake.on(&["stop"]).touch(&fake.dir().join("release"));
                fake.on(&["rm"]);
            }
        };
        if before_the_container_exists {
            fake.on(&["stop"]).stderr("no such container\n").exit(1);
            fake.on(&["rm"]).stderr("no such container\n").exit(1);
        } else {
            exists();
        }
        fake.on(&[list])
            .stdout(if bin == "docker" { "" } else { "[]" });
        let runtime = std::sync::Arc::new(runtime(&s, bin));
        let instance = runtime
            .build(ResolvedContainerOptions {
                image: Some(ImageRef::new("fixture")),
                name: Some(ContainerName::new(NAME)),
                startup_grace: Some(std::time::Duration::MAX),
                ..Default::default()
            })
            .unwrap();
        let (stdout, _stdout) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _stderr) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let io = Io(Some(AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        }));
        let started = fake.clone();
        let mut frontend = Session::default();
        let outcome = session::run(
            instance,
            runtime.clone() as std::sync::Arc<dyn AgentRuntimeEngine>,
            Box::new(io),
            async move {
                let limit = std::time::Duration::from_secs(20);
                tokio::task::spawn_blocking(move || {
                    started.wait_until_held(limit);
                    if before_the_container_exists {
                        // It appears after the first stop, removal and lookup.
                        std::thread::spawn(move || {
                            started.wait_for_calls(4, limit);
                            exists();
                        });
                    }
                })
                .await
                .unwrap();
            },
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(outcome.cancelled, "{bin}");
        assert_eq!(frontend.stop_failed, Vec::<String>::new(), "{bin}");
        let count = |verb: &str| {
            fake.calls()
                .iter()
                .filter(|call| call.argv.first().is_some_and(|arg| arg == verb))
                .count()
        };
        if before_the_container_exists {
            assert!(count("stop") > 1, "{bin}: the stop was repeated");
        } else {
            assert_eq!((count("stop"), count("rm")), (1, 1), "{bin}");
        }
        assert!(fake
            .calls()
            .iter()
            .any(|call| call.argv == ["stop", "-t", grace, NAME]));
        s.finish();
    }
}
