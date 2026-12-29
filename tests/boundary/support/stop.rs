#![allow(dead_code)]
//! #191 boundary proof, shared by Docker and Apple Containers: cancelling a
//! real agent stops and removes its container without a reported failure,
//! whether it ends on SIGTERM or has to be killed after the runtime's grace
//! period, and a container that is already gone is stopped.
//!
//! Everything goes through the runtime's own `build`, `stop` and listing, so
//! the proof is the same for every runtime CLI.

use awman::data::session::AgentHandle;
use awman::engine::agent_runtime::session::{self, SessionFrontend};
use awman::engine::agent_runtime::{
    AgentExecution, AgentFrontend, AgentIo, AgentProgress, AgentRuntimeEngine, AgentStatus,
    StopOutcome, StopRequest,
};
use awman::engine::container::options::{
    ContainerName, Entrypoint, ImageRef, ResolvedContainerOptions,
};
use awman::engine::container::ContainerRuntime;
use awman::engine::error::EngineError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ends on SIGTERM.
const ORDINARY: &str = "trap 'exit 0' TERM; echo ready; while :; do sleep 1; done";
/// Ignores SIGTERM, so only the kill after the grace period ends it.
const IGNORES_SIGTERM: &str = "trap '' TERM; echo ready; while :; do sleep 1; done";

pub struct Proof<'a> {
    pub runtime: Arc<ContainerRuntime>,
    pub image: &'a str,
    /// The runtime CLI's stop grace period.
    pub grace: Duration,
    /// A container name prefix unique to this test.
    pub name: String,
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
    handle: Arc<Mutex<Option<AgentHandle>>>,
    stop_failed: Vec<String>,
}
impl SessionFrontend for Session {
    fn started(&mut self, execution: &AgentExecution) {
        *self.handle.lock().unwrap() = Some(execution.handle().clone());
    }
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

/// How the running agent is ended.
#[derive(Clone, Copy)]
enum End {
    /// The session is cancelled, as Ctrl-C does.
    Cancel,
    /// Another caller stops it, as `agents kill` does.
    Kill,
    /// Another caller stops it without a grace period.
    KillAtOnce,
}

/// Run `script` as an agent, end it once its trap is installed, and return
/// how long the stop took. Panics when a stop fails or leaves the container.
async fn run_and_stop(proof: &Proof<'_>, label: &str, script: &str, end: End) -> Duration {
    let name = format!("{}-{label}", proof.name);
    let instance = proof
        .runtime
        .build(ResolvedContainerOptions {
            image: Some(ImageRef::new(proof.image)),
            name: Some(ContainerName::new(&name)),
            entrypoint: Some(Entrypoint::new(["sh", "-c", script])),
            startup_grace: Some(Duration::MAX),
            ..Default::default()
        })
        .unwrap();
    let (stdout, mut output) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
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
    let mut frontend = Session::default();
    let handle = frontend.handle.clone();
    let runtime = proof.runtime.clone();
    let stop_started = Arc::new(Mutex::new(None));
    let started = stop_started.clone();
    let (ready, is_ready) = tokio::sync::oneshot::channel();
    let cancel = async move {
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("ready") {
            seen.extend(output.recv().await.expect("the agent exited early"));
        }
        *started.lock().unwrap() = Some(Instant::now());
        if !matches!(end, End::Cancel) {
            let _ = ready.send(());
            std::future::pending::<()>().await;
        }
    };
    // `agents kill`: a stop from outside the session.
    let kill = tokio::spawn(async move {
        if is_ready.await.is_err() {
            return;
        }
        let handle = handle.lock().unwrap().clone().unwrap();
        let stop = tokio::task::spawn_blocking(move || {
            let request = match end {
                End::KillAtOnce => StopRequest::kill(Duration::from_secs(10)),
                _ => StopRequest::graceful(),
            };
            runtime.stop(&handle, &request)
        })
        .await
        .unwrap();
        assert_eq!(stop.unwrap(), StopOutcome::Gone);
    });
    let outcome = session::run(
        instance,
        proof.runtime.clone() as Arc<dyn AgentRuntimeEngine>,
        Box::new(io),
        cancel,
        &mut frontend,
    )
    .await
    .unwrap();
    kill.await.unwrap();
    let took = stop_started.lock().unwrap().unwrap().elapsed();
    assert_eq!(frontend.stop_failed, Vec::<String>::new(), "{label}");
    assert_eq!(outcome.cancelled, matches!(end, End::Cancel), "{label}");
    let handle = frontend.handle.lock().unwrap().clone().unwrap();
    let left = proof.runtime.list_all_with_name_prefix(&name).unwrap();
    assert!(left.is_empty(), "{label}: the container is still listed");
    // Stopping what is already gone succeeds.
    for request in [
        StopRequest::graceful(),
        StopRequest::kill(Duration::from_secs(10)),
    ] {
        let stop = proof.runtime.stop(&handle, &request).unwrap();
        assert_eq!(stop, StopOutcome::Gone, "{label}");
    }
    took
}

pub async fn prove(proof: &Proof<'_>) {
    let grace = proof.grace;
    let limit = grace + Duration::from_secs(10);

    let took = run_and_stop(proof, "ordinary", ORDINARY, End::Cancel).await;
    assert!(took < grace, "an ordinary cancel took {took:?}");

    let took = run_and_stop(proof, "ignores-cancel", IGNORES_SIGTERM, End::Cancel).await;
    assert!(
        took >= grace - Duration::from_secs(1) && took < limit,
        "cancelling an agent that ignores SIGTERM took {took:?}"
    );

    let took = run_and_stop(proof, "ignores-kill", IGNORES_SIGTERM, End::Kill).await;
    assert!(
        took >= grace - Duration::from_secs(1) && took < limit,
        "killing an agent that ignores SIGTERM took {took:?}"
    );

    let took = run_and_stop(proof, "ignores-grace", IGNORES_SIGTERM, End::KillAtOnce).await;
    assert!(
        took < grace - Duration::from_secs(1),
        "killing an agent without a grace period took {took:?}"
    );
}
