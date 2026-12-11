//! `awman daemon start | stop | status | logs`: the one daemon's lifecycle.
//!
//! The daemon is `awman daemon start` in the foreground; `--background` spawns
//! that same command under the OS service manager (systemd user unit
//! `awman-daemon`, launchd label `io.awman.daemon`). Everything else talks to
//! the running daemon over its owner-only local listener.
use super::actions::Request;
use super::client::DaemonClient;
use crate::command::commands::api_server::{
    resolve_workdir_roots, resolve_workdirs, validate_root_mount_overlap,
};
use crate::command::commands::Command;
use crate::command::daemon_api::core::StatusResponse;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::daemon_state::FeatureName;
use crate::data::fs::DataPaths;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::engine::daemon::DaemonSupervisor;
#[cfg(not(windows))]
use crate::engine::daemon::Termination;
use async_trait::async_trait;
use serde::Serialize;
use std::time::Duration;

/// How long `start --background` waits for the daemon's local listener.
const BACKGROUND_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long `stop` waits for the daemon to drain and exit before reporting.
const STOP_WAIT: Duration = Duration::from_secs(40);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonVerb {
    Start { background: bool },
    Stop { now: bool },
    Status { json: bool },
    Logs { follow: bool },
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonStartOutcome {
    pub background: bool,
    /// The daemon's PID (background: the spawned process; foreground: this one).
    pub pid: u32,
    /// Background only: whether the local listener answered before the wait
    /// ran out.
    pub ready: bool,
    pub log_file: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonStopOutcome {
    /// The PID that was signalled, `None` when no daemon was running.
    pub stopped_pid: Option<u32>,
    /// `--now`: the job IDs cancelled before stopping.
    pub canceled: Vec<String>,
    /// Whether the process had exited by the time `stop` returned.
    pub exited: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonStatusOutcome {
    pub running: bool,
    /// `GET /v1/status`, when a daemon answered.
    #[serde(flatten)]
    pub status: Option<StatusResponse>,
    #[serde(skip)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonLogsOutcome {
    pub log_file: String,
    pub found: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum DaemonOutcome {
    Start(DaemonStartOutcome),
    Stop(DaemonStopOutcome),
    Status(Box<DaemonStatusOutcome>),
    Logs(DaemonLogsOutcome),
}

/// What `awman daemon` needs from a frontend.
#[async_trait]
pub trait DaemonCommandFrontend: UserMessageSink + Send + Sync {
    /// Become the daemon: bootstrap the runtime with this frontend's
    /// presentation adapters and serve its listeners until shutdown. Only the
    /// CLI hosts the daemon process; other frontends refuse.
    async fn host_daemon(
        &mut self,
        env: EnvSnapshot,
        set: crate::data::config::overrides::ConfigOverrides,
    ) -> Result<(), CommandError>;

    /// One line of the daemon log, for `logs` (stdout in the CLI).
    fn log_line(&mut self, line: &str) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: line.to_string(),
        });
    }
}

pub struct DaemonCommand {
    verb: DaemonVerb,
    session: Session,
    /// The invocation's interrupt (`Dispatch::with_cancellation`): it ends
    /// `logs --follow`.
    interrupt: tokio_util::sync::CancellationToken,
}

impl DaemonCommand {
    pub fn new(verb: DaemonVerb, session: Session) -> Self {
        Self {
            verb,
            session,
            interrupt: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Stop `logs --follow` when `interrupt` is cancelled.
    pub fn with_interrupt(mut self, interrupt: tokio_util::sync::CancellationToken) -> Self {
        self.interrupt = interrupt;
        self
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let verb = match ctx.caller.leaf() {
            "start" => DaemonVerb::Start {
                background: ctx.flags.bool("background"),
            },
            "stop" => DaemonVerb::Stop {
                now: ctx.flags.bool("now"),
            },
            "status" => DaemonVerb::Status {
                json: ctx.flags.bool("json"),
            },
            "logs" => DaemonVerb::Logs {
                follow: ctx.flags.bool("follow"),
            },
            _ => return Err(CommandError::unknown_command(&ctx.path())),
        };
        Ok(Self::new(verb, ctx.session.clone()).with_interrupt(ctx.cancel.clone()))
    }

    pub fn verb(&self) -> &DaemonVerb {
        &self.verb
    }
}

#[async_trait]
impl Command for DaemonCommand {
    type Frontend = Box<dyn DaemonCommandFrontend>;
    type Outcome = DaemonOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let outcome = match self.verb {
            DaemonVerb::Start { background } => {
                DaemonOutcome::Start(start(&self.session, background, &mut *frontend).await?)
            }
            DaemonVerb::Stop { now } => {
                DaemonOutcome::Stop(stop(self.session.env(), now, &mut *frontend).await?)
            }
            DaemonVerb::Status { json } => {
                DaemonOutcome::Status(Box::new(status(self.session.env(), json).await?))
            }
            DaemonVerb::Logs { follow } => {
                let stop = follow.then_some(&self.interrupt);
                DaemonOutcome::Logs(logs(self.session.env(), stop, &mut *frontend).await?)
            }
        };
        frontend.replay_queued();
        Ok(outcome)
    }
}

fn supervisor(env: &EnvSnapshot) -> Result<DaemonSupervisor, CommandError> {
    Ok(DaemonSupervisor::for_paths(
        DataPaths::from_env(env)?.daemon(),
    ))
}

/// The features `daemon.features.*.enabled` turns on.
pub fn enabled_features(session: &Session) -> Vec<FeatureName> {
    let daemon = session.effective_config().daemon();
    [
        (FeatureName::Squad, daemon.squad.enabled),
        (FeatureName::Worker, daemon.worker.enabled),
        (FeatureName::Engine, daemon.engine.enabled),
    ]
    .into_iter()
    .filter_map(|(feature, on)| on.then_some(feature))
    .collect()
}

/// Checks shared by both start modes, so `--background` reports a bad start
/// here rather than only in the log.
fn preflight(
    session: &Session,
    supervisor: &DaemonSupervisor,
    frontend: &mut dyn DaemonCommandFrontend,
) -> Result<(), CommandError> {
    if let Some(pid) = supervisor.running_pid()? {
        return Err(CommandError::DaemonAlreadyRunning { pid });
    }
    let features = enabled_features(session);
    if features.is_empty() {
        return Err(CommandError::DaemonNoFeatures);
    }
    if features.contains(&FeatureName::Worker) {
        let config = session.effective_config();
        let workdirs = resolve_workdirs(&[], &config.worker_push_work_dirs())?;
        let roots = resolve_workdir_roots(
            &[],
            &config.worker_push_work_dir_roots(),
            &crate::engine::git::GitEngine::new(),
            frontend,
        )?;
        validate_root_mount_overlap(&workdirs, &roots)?;
    }
    Ok(())
}

async fn start(
    session: &Session,
    background: bool,
    frontend: &mut dyn DaemonCommandFrontend,
) -> Result<DaemonStartOutcome, CommandError> {
    let env = session.env().clone();
    let supervisor = supervisor(&env)?;
    supervisor
        .process()
        .paths()
        .ensure_root()
        .map_err(CommandError::Data)?;
    preflight(session, &supervisor, frontend)?;
    let log_file = supervisor
        .process()
        .paths()
        .log_file()
        .display()
        .to_string();
    if !background {
        frontend
            .host_daemon(env, session.effective_config().layers().set.clone())
            .await?;
        return Ok(DaemonStartOutcome {
            background: false,
            pid: std::process::id(),
            ready: true,
            log_file,
        });
    }
    let binary = std::env::current_exe()
        .map_err(|e| CommandError::Other(format!("cannot determine the awman binary: {e}")))?;
    let args = background_args(&session.effective_config().layers().set.set_args());
    let pid = supervisor.spawn_detached(&binary, &args)?;
    let ready = wait_until_ready(&env, &supervisor, BACKGROUND_READY_TIMEOUT).await;
    let pid = supervisor.running_pid().ok().flatten().unwrap_or(pid);
    if !ready && supervisor.running_pid().ok().flatten().is_none() {
        return Err(CommandError::Other(format!(
            "the daemon exited during startup; see `awman daemon logs` ({log_file})"
        )));
    }
    Ok(DaemonStartOutcome {
        background: true,
        pid,
        ready,
        log_file,
    })
}

/// The detached child's argv: the originating `--set` overrides, then
/// `daemon start` in the foreground.
pub fn background_args(set_args: &[String]) -> Vec<String> {
    let mut args: Vec<String> = set_args
        .iter()
        .flat_map(|arg| ["--set".to_string(), arg.clone()])
        .collect();
    args.extend(["daemon".to_string(), "start".to_string()]);
    args
}

async fn wait_until_ready(
    env: &EnvSnapshot,
    supervisor: &DaemonSupervisor,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(Some(client)) = DaemonClient::discover(env) {
            let client = client.with_timeout(Duration::from_secs(2));
            if client.call(&Request::get("/v1/health")).await.is_ok()
                || client.call(&Request::get("/v1/status")).await.is_ok()
            {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        // A child that already failed leaves no live pidfile behind; give it a
        // moment to claim one before deciding.
        tokio::time::sleep(Duration::from_millis(200)).await;
        if tokio::time::Instant::now() + Duration::from_secs(1) >= deadline
            && supervisor.running_pid().ok().flatten().is_none()
        {
            return false;
        }
    }
}

async fn stop(
    env: &EnvSnapshot,
    now: bool,
    frontend: &mut dyn DaemonCommandFrontend,
) -> Result<DaemonStopOutcome, CommandError> {
    let supervisor = supervisor(env)?;
    let mut canceled = Vec::new();
    if now {
        // Cancel running work first, so the drain has nothing to wait for.
        match DaemonClient::discover(env)? {
            Some(client) => {
                let status: StatusResponse = client.call_as(&Request::get("/v1/status")).await?;
                if status
                    .features
                    .get("worker")
                    .is_some_and(|f| f.state != crate::data::daemon_state::FeatureState::Off)
                {
                    canceled.extend(super::api::running_jobs(&client, "worker").await?);
                    super::api::release_held_leases_for_shutdown(&client).await?;
                }
                for feature in ["worker", "squad"] {
                    let on = status
                        .features
                        .get(feature)
                        .is_some_and(|f| f.state != crate::data::daemon_state::FeatureState::Off);
                    if on {
                        let result = super::api::run_action(
                            &client,
                            "jobs.cancel",
                            &[("feature".into(), feature.into())],
                        )
                        .await?;
                        canceled.extend(
                            result["canceled"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|id| id.as_str().map(str::to_string)),
                        );
                    }
                }
            }
            None => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: "the daemon's local listener is not answering; stopping without cancelling jobs"
                        .into(),
                });
            }
        }
    }
    canceled.sort();
    canceled.dedup();
    #[cfg(windows)]
    let pid = {
        let client = DaemonClient::discover(env)?.ok_or(CommandError::DaemonNotRunning)?;
        let result = client
            .call(&Request::new("POST", "/v1/shutdown", None))
            .await?;
        result["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(|| CommandError::Other("invalid daemon shutdown response".into()))?
    };
    #[cfg(not(windows))]
    let pid = match supervisor.terminate_running()? {
        Termination::Terminated { pid } => pid,
        Termination::NotRunning => return Err(CommandError::DaemonNotRunning),
        Termination::StalePidFile { pid } | Termination::NotAwman { pid } => {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("removed a stale daemon pidfile (PID {pid} is not an awman daemon)"),
            });
            return Err(CommandError::DaemonNotRunning);
        }
    };
    let deadline = tokio::time::Instant::now() + STOP_WAIT;
    let mut exited = false;
    while !now || tokio::time::Instant::now() < deadline {
        if !DaemonSupervisor::is_process_alive(pid) || supervisor.running_pid()?.is_none() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(DaemonStopOutcome {
        stopped_pid: Some(pid),
        canceled,
        exited,
    })
}

async fn status(env: &EnvSnapshot, json: bool) -> Result<DaemonStatusOutcome, CommandError> {
    let Some(client) = DaemonClient::discover(env)? else {
        return Ok(DaemonStatusOutcome {
            running: false,
            status: None,
            json,
        });
    };
    let status: StatusResponse = client.call_as(&Request::get("/v1/status")).await?;
    Ok(DaemonStatusOutcome {
        running: true,
        status: Some(status),
        json,
    })
}

/// The outcome of one log read run off the executor.
enum LogRead<T> {
    Done(T),
    /// The invocation was cancelled while the read was outstanding. The
    /// blocking read finishes on its own; nothing waits for it.
    Cancelled,
}

/// Run one blocking log read on the blocking pool, so a slow disk never
/// stalls the executor, and stop waiting for it as soon as `stop` is
/// cancelled. `work` owns every input it touches.
async fn read_off_pool<T: Send + 'static>(
    stop: Option<&tokio_util::sync::CancellationToken>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<LogRead<T>, CommandError> {
    let read = tokio::task::spawn_blocking(work);
    let joined = match stop {
        Some(stop) => tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(LogRead::Cancelled),
            joined = read => joined,
        },
        None => read.await,
    };
    joined
        .map(LogRead::Done)
        .map_err(|e| CommandError::Other(format!("reading the daemon log failed: {e}")))
}

/// Print the daemon log; with `follow`, keep printing appended lines until
/// that token is cancelled.
///
/// Every file read runs on the blocking pool with owned inputs and is raced
/// against the cancellation token; lines reach the frontend on the calling
/// task afterwards. A truncated file restarts from the top, a vanished file
/// is waited for, and any other read error ends the follow with that error.
async fn logs(
    env: &EnvSnapshot,
    follow: Option<&tokio_util::sync::CancellationToken>,
    frontend: &mut dyn DaemonCommandFrontend,
) -> Result<DaemonLogsOutcome, CommandError> {
    let path = DataPaths::from_env(env)?.daemon().log_file();
    logs_at(path, follow, frontend).await
}

async fn logs_at(
    path: std::path::PathBuf,
    follow: Option<&tokio_util::sync::CancellationToken>,
    frontend: &mut dyn DaemonCommandFrontend,
) -> Result<DaemonLogsOutcome, CommandError> {
    let log_file = path.display().to_string();
    let initial = {
        let path = path.clone();
        read_off_pool(follow, move || std::fs::read(path)).await?
    };
    let LogRead::Done(initial) = initial else {
        return Ok(DaemonLogsOutcome {
            log_file,
            found: true,
        });
    };
    let mut offset = match initial {
        Ok(bytes) => {
            for line in String::from_utf8_lossy(&bytes).lines() {
                frontend.log_line(line);
            }
            bytes.len() as u64
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && follow.is_none() => {
            return Ok(DaemonLogsOutcome {
                log_file,
                found: false,
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(crate::data::error::DataError::io(&path, e).into()),
    };
    if let Some(stop) = follow {
        let mut pending = String::new();
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            let step = {
                let (path, mut owned) = (path.clone(), std::mem::take(&mut pending));
                read_off_pool(Some(stop), move || {
                    let mut lines = Vec::new();
                    let next = follow_once(&path, offset, &mut owned, &mut |line| {
                        lines.push(line.to_string())
                    });
                    (next, owned, lines)
                })
                .await?
            };
            let LogRead::Done((next, owned, lines)) = step else {
                break;
            };
            pending = owned;
            for line in &lines {
                frontend.log_line(line);
            }
            offset = next?;
        }
    }
    Ok(DaemonLogsOutcome {
        log_file,
        found: true,
    })
}

/// Emit every complete line appended to `path` since `offset`; returns the new
/// offset. A truncated (rotated) file is read again from the start.
pub fn follow_once(
    path: &std::path::Path,
    offset: u64,
    pending: &mut String,
    emit: &mut dyn FnMut(&str),
) -> Result<u64, CommandError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(offset),
        Err(e) => return Err(crate::data::error::DataError::io(path, e).into()),
    };
    let len = file
        .metadata()
        .map_err(|e| crate::data::error::DataError::io(path, e))?
        .len();
    let start = if len < offset {
        pending.clear();
        0
    } else {
        offset
    };
    file.seek(SeekFrom::Start(start))
        .map_err(|e| crate::data::error::DataError::io(path, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| crate::data::error::DataError::io(path, e))?;
    pending.push_str(&String::from_utf8_lossy(&bytes));
    while let Some(end) = pending.find('\n') {
        let line: String = pending.drain(..=end).collect();
        emit(line.trim_end_matches(['\n', '\r']));
    }
    Ok(start + bytes.len() as u64)
}

/// WI 0142 responsiveness: log reads run off the executor and never outlive
/// the invocation's cancellation. Barriers order every step; no timers.
#[cfg(test)]
mod responsiveness_tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct Lines(
        Vec<String>,
        Option<tokio::sync::mpsc::UnboundedSender<String>>,
    );
    impl UserMessageSink for Lines {
        fn write_message(&mut self, msg: UserMessage) {
            self.0.push(msg.text);
        }
        fn replay_queued(&mut self) {}
    }
    #[async_trait]
    impl DaemonCommandFrontend for Lines {
        async fn host_daemon(
            &mut self,
            _: EnvSnapshot,
            _: crate::data::config::overrides::ConfigOverrides,
        ) -> Result<(), CommandError> {
            Ok(())
        }
        fn log_line(&mut self, line: &str) {
            self.0.push(line.to_string());
            if let Some(tx) = &self.1 {
                let _ = tx.send(line.to_string());
            }
        }
    }

    /// A read held on the blocking pool leaves the one executor thread free
    /// and cancellation completes while the read is still held.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_read_neither_blocks_the_executor_nor_cancellation() {
        let stop = CancellationToken::new();
        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let read = {
            let (stop, held, release) = (stop.clone(), held.clone(), release.clone());
            tokio::spawn(async move {
                read_off_pool(Some(&stop), move || {
                    held.wait();
                    release.wait();
                })
                .await
            })
        };
        let at_barrier = held.clone();
        tokio::task::spawn_blocking(move || at_barrier.wait())
            .await
            .unwrap();
        assert_eq!(tokio::spawn(async { 1 }).await.unwrap(), 1);
        stop.cancel();
        assert!(matches!(read.await.unwrap().unwrap(), LogRead::Cancelled));
        // Let the abandoned read finish so the pool thread is returned.
        let release_read = release.clone();
        tokio::task::spawn_blocking(move || release_read.wait())
            .await
            .unwrap();
    }

    /// `logs --follow` over a real file: the initial lines, appended lines, a
    /// truncation (read again from the top) and a vanished file (waited for)
    /// each behave as before, and cancelling ends the follow.
    #[tokio::test(flavor = "current_thread")]
    async fn follow_reads_off_pool_handles_truncation_and_disappearance_and_cancels() {
        let sandbox = awman_test_support::TestSandbox::for_test(
            awman_test_support::TestCase::component(
                "command::commands::daemon::lifecycle::responsiveness_tests::follow_reads_off_pool_handles_truncation_and_disappearance_and_cancels",
            ),
        );
        let path = sandbox.work().join("awman.log");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let stop = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let follower = {
            let (path, stop) = (path.clone(), stop.clone());
            tokio::spawn(async move {
                let mut lines = Lines(Vec::new(), Some(tx));
                let outcome = logs_at(path, Some(&stop), &mut lines).await;
                (outcome, lines.0)
            })
        };
        async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>, expected: &str) {
            let line = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(line, expected);
        }
        next(&mut rx, "one").await;
        next(&mut rx, "two").await;
        {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"three\n")
                .unwrap();
        }
        next(&mut rx, "three").await;
        std::fs::write(&path, "x\n").unwrap();
        next(&mut rx, "x").await;
        std::fs::remove_file(&path).unwrap();
        // Exercise the vanished-file read deterministically, without waiting
        // for a timer or assuming the follower has reached its next poll.
        assert_eq!(
            follow_once(&path, 2, &mut String::new(), &mut |_| panic!(
                "vanished log emitted output"
            ))
            .unwrap(),
            2
        );
        stop.cancel();
        let (outcome, lines) = follower.await.unwrap();
        assert!(outcome.unwrap().found);
        assert_eq!(lines, ["one", "two", "three", "x"]);
        sandbox.finish();
    }
}
