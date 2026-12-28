//! The CLI-shaped backend operations Docker and Apple Containers share —
//! `pub(super)`.
//!
//! `ContainerBackend` has no default that shells out: every backend states
//! each operation explicitly. The two backends that drive a host CLI (`docker`,
//! Apple's `container`) spell these operations with identical argv, so their
//! implementations delegate here, parameterised by the backend's
//! [`ContainerCli`]. A backend that drives no CLI (builtin) never calls into
//! this module.
//!
//! Every spawn resolves its program through `host_cli::program`, so test
//! isolation applies exactly as it did when these bodies lived in
//! `backend.rs` and `runtime.rs`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::time::Instant;

use crate::engine::oci::CancelToken;

use crate::engine::agent_runtime::{StopOutcome, StopRequest};
use crate::engine::container::backend::ProbeRequest;
use crate::engine::container::process::ContainerCli;
use crate::engine::container::runtime::wait_with_timeout;
use crate::engine::error::EngineError;

/// How long a probe (`info`, `image inspect`) may take before the runtime is
/// treated as unreachable.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `<cli> <probe_args>`; `Ok` when it exits zero within the probe timeout.
///
/// The error says why: the CLI is missing, the probe timed out, or it exited
/// non-zero (daemon down, logged out, …).
pub(super) fn cli_is_available(cli: ContainerCli, probe_args: &[&str]) -> Result<(), EngineError> {
    crate::engine::host_cli::checked_output(
        cli.command().args(probe_args),
        cli.bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )
    .map(|_| ())
}

/// Whether `tag` exists in the CLI's local image store
/// (`<cli> image inspect <tag>`). Best-effort: a missing CLI, an unreachable
/// daemon or a timeout all answer `Ok(false)`, as they always have.
pub(super) fn cli_image_exists(cli: ContainerCli, tag: &str) -> Result<bool, EngineError> {
    let child = cli
        .command()
        .args(["image", "inspect", tag])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    Ok(match child {
        Ok(child) => wait_with_timeout(child, PROBE_TIMEOUT)
            .map(|s| s.success())
            .unwrap_or(false),
        Err(_) => false,
    })
}

pub(super) fn cli_run_probe(
    cli: ContainerCli,
    request: &ProbeRequest<'_>,
) -> Result<String, EngineError> {
    let mut command = cli.command();
    command.args(["run", "--rm", "--network", "none"]);
    command.args([
        "--entrypoint",
        "sh",
        request.image,
        "-c",
        request.script,
        "sh",
    ]);
    command.args(request.tools);
    let output = crate::engine::host_cli::checked_output(&mut command, cli.bin, request.timeout)?;
    if !output.status.success() {
        return Err(EngineError::Container(format!(
            "{} phase-tools probe exited with {}",
            cli.bin, output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn cli_image_id(cli: ContainerCli, tag: &str) -> Result<Option<String>, EngineError> {
    let output = crate::engine::host_cli::checked_output(
        cli.command()
            .args(["image", "inspect", "--format", "{{.Id}}", tag]),
        cli.bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    if !output.status.success() {
        return Ok(None);
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!id.is_empty()).then_some(id))
}

/// `<cli> build [--no-cache] -t <tag> -f <dockerfile> <context>`, streaming
/// stdout and stderr line-by-line through `on_line`. Both CLIs share the
/// `build` argv shape.
///
/// The ordinary Docker/Apple runtime build: no deadline (large images may
/// take hours), a missing CLI is `ContainerRuntimeUnavailable`, and a zero
/// exit status is success even if a descendant keeps the output pipes open.
pub(super) fn cli_build_image(
    cli: ContainerCli,
    request: &super::BuildRequest,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), EngineError> {
    let cli_bin = cli.bin;
    let mut command = cli.build_command();
    let argv = BuildArgv {
        labels: &request.labels,
        ..BuildArgv::new(
            &request.reference,
            &request.dockerfile,
            &request.context,
            request.no_cache,
        )
    };
    command.args(argv.to_args());
    let output = crate::engine::agent_runtime::OutputTail::new(20);
    let status = ProcessHostCommandRunner
        .run(
            command,
            &BuildControl::unbounded(request.cancel.clone()),
            &mut |line| {
                output.push_bytes(line.as_bytes());
                output.push_bytes(b"\n");
                on_line(line);
            },
        )
        .map_err(|e| match e {
            EngineError::ContainerRuntimeUnavailable { .. } => {
                EngineError::ContainerRuntimeUnavailable {
                    binary: cli_bin.to_string(),
                }
            }
            other => other,
        })?;
    if !status.success() {
        return Err(EngineError::ImageBuildExitNonzero {
            tag: request.reference.clone(),
            exit_code: status.code().unwrap_or(-1),
            output: output.snapshot_text(),
        });
    }
    Ok(())
}

/// Whether `docker buildx` answers: the BuildKit client a Docker CLI needs
/// to build with `DOCKER_BUILDKIT=1`. `None` when the probe itself could not
/// run (cancelled, or the CLI is missing).
pub(super) fn cli_buildx_available(cli: &ContainerCli, cancel: CancelToken) -> Option<bool> {
    let mut command = cli.command();
    command.args(["buildx", "version"]);
    ProcessHostCommandRunner
        .run(
            command,
            &BuildControl::new(cancel, PROBE_TIMEOUT),
            &mut |_| {},
        )
        .ok()
        .map(|status| status.success())
}

/// A cancellation token and optional wall-clock bound for host CLI calls.
#[derive(Clone)]
pub struct BuildControl {
    cancel: CancelToken,
    deadline: Option<Instant>,
}

impl BuildControl {
    pub fn source_build(cancel: CancelToken) -> Self {
        Self::new(cancel, SOURCE_BUILD_TIMEOUT)
    }

    /// Cancellable and bounded by `timeout` from now.
    pub fn new(cancel: CancelToken, timeout: Duration) -> Self {
        Self {
            cancel,
            deadline: Instant::now().checked_add(timeout),
        }
    }

    /// Cancellable, with no wall-clock bound.
    pub fn unbounded(cancel: CancelToken) -> Self {
        Self {
            cancel,
            deadline: None,
        }
    }

    /// The same cancellation, bounded by at most `timeout` from now (or this
    /// control's own deadline, if sooner). Probes and inspections inside a
    /// long build use it so a hung daemon cannot stall them for the build's
    /// whole budget.
    pub fn bounded(&self, timeout: Duration) -> Self {
        let mine = Instant::now().checked_add(timeout);
        let deadline = match (self.deadline, mine) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self {
            cancel: self.cancel.clone(),
            deadline,
        }
    }

    pub fn check(&self) -> Result<(), EngineError> {
        self.cancel.check()?;
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(EngineError::ImageBuildTimedOut);
        }
        Ok(())
    }

    /// When waiting must stop. An unbounded control reports a distant
    /// instant, for APIs that need one.
    pub fn deadline(&self) -> Instant {
        self.deadline.unwrap_or_else(|| {
            let now = Instant::now();
            now.checked_add(Duration::from_secs(365 * 24 * 3600))
                .unwrap_or(now)
        })
    }
}

/// Process seam for daemon-free ready tests. The caller builds `Command` so a
/// recording runner can examine argv, environment removals and executable.
pub trait HostCommandRunner: Send + Sync {
    fn run(
        &self,
        command: Command,
        control: &BuildControl,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<std::process::ExitStatus, EngineError>;
}

pub struct ProcessHostCommandRunner;

impl HostCommandRunner for ProcessHostCommandRunner {
    fn run(
        &self,
        mut command: Command,
        control: &BuildControl,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<std::process::ExitStatus, EngineError> {
        control.check()?;
        let program = command.get_program().to_string_lossy().to_string();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    EngineError::ContainerRuntimeUnavailable {
                        binary: program.clone(),
                    }
                } else {
                    EngineError::Container(format!("{program}: {e}"))
                }
            })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Bounded line queue; cancellation is polled even when the child emits
        // nothing. Readers are joined after the child is reaped.
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(64);
        let tx_out = tx.clone();
        let stdout_handle = std::thread::spawn(move || {
            if let Some(out) = stdout {
                let r = BufReader::new(out);
                for line in r.lines().map_while(Result::ok) {
                    let _ = tx_out.send(line);
                }
            }
        });
        let stderr_handle = std::thread::spawn(move || {
            if let Some(err) = stderr {
                let r = BufReader::new(err);
                for line in r.lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            }
        });
        let result = loop {
            while let Ok(line) = rx.try_recv() {
                on_line(&line);
            }
            if let Err(e) = control.check() {
                let _ = child.kill();
                let _ = child.wait();
                break Err(e);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(EngineError::Container(format!("wait for {program}: {e}")));
                }
            }
        };
        // Deliver the output still buffered after exit. A drain that is
        // making progress (a slow `on_line`) keeps going; only a quiet pipe
        // held open by a descendant ends it early.
        let mut quiet_since = Instant::now();
        let mut disconnected = false;
        while quiet_since.elapsed() < DRAIN_QUIET {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => {
                    on_line(&line);
                    quiet_since = Instant::now();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        // A child that leaves descendants holding its pipes must not stall
        // ready forever. Closing the receiver releases blocked senders; the
        // reader threads then detach if an inherited pipe remains open. The
        // exit status still decides success: losing trailing output is not a
        // build failure.
        drop(rx);
        if disconnected {
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
        } else {
            tracing::warn!(
                program = %program,
                "host command exited but its output pipes stayed open; detaching readers"
            );
        }
        result
    }
}

/// How long the post-exit drain waits without receiving a line.
const DRAIN_QUIET: Duration = Duration::from_secs(2);

/// How long a source-matched build may run.
pub(crate) const SOURCE_BUILD_TIMEOUT: Duration = Duration::from_secs(3600);

/// The last few lines of a command's output, for error messages.
pub(crate) fn tail(lines: &[String]) -> String {
    let start = lines.len().saturating_sub(3);
    let text = lines[start..]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    if text.is_empty() {
        "no output".to_string()
    } else {
        text.chars().take(400).collect()
    }
}

/// The one `build` argv shared by the Docker/Apple runtimes and the
/// source-matched builder. Options the ordinary runtime build does not use
/// are absent from its argv, which is unchanged.
pub(crate) struct BuildArgv<'a> {
    pub tag: &'a str,
    pub dockerfile: &'a Path,
    pub context: &'a Path,
    pub no_cache: bool,
    /// `docker buildx build` with the endpoint's `docker`-driver builder,
    /// without attestation manifests (so the stored image is one platform
    /// manifest, not an index), instead of plain `build`.
    pub buildx: bool,
    pub platform: Option<&'a str>,
    pub iidfile: Option<&'a Path>,
    pub build_args: &'a [(String, String)],
    pub labels: &'a std::collections::BTreeMap<String, String>,
}

impl<'a> BuildArgv<'a> {
    pub fn new(tag: &'a str, dockerfile: &'a Path, context: &'a Path, no_cache: bool) -> Self {
        Self {
            tag,
            dockerfile,
            context,
            no_cache,
            buildx: false,
            platform: None,
            iidfile: None,
            build_args: &[],
            labels: empty_labels(),
        }
    }

    /// The argv, without the leading CLI binary (or its global flags).
    pub fn to_args(&self) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if self.buildx {
            args.extend([
                "buildx".into(),
                "build".into(),
                "--builder".into(),
                "default".into(),
                "--provenance=false".into(),
                "--sbom=false".into(),
            ]);
        } else {
            args.push("build".into());
        }
        if let Some(platform) = self.platform {
            args.extend(["--platform".into(), platform.to_string()]);
        }
        if let Some(iidfile) = self.iidfile {
            args.extend(["--iidfile".into(), iidfile.display().to_string()]);
        }
        if self.no_cache {
            args.push("--no-cache".into());
        }
        for (key, value) in self.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        for (key, value) in self.build_args {
            args.extend(["--build-arg".into(), format!("{key}={value}")]);
        }
        args.extend([
            "-t".into(),
            self.tag.to_string(),
            "-f".into(),
            self.dockerfile.display().to_string(),
            self.context.display().to_string(),
        ]);
        args
    }
}

fn empty_labels() -> &'static std::collections::BTreeMap<String, String> {
    static LABELS: std::sync::OnceLock<std::collections::BTreeMap<String, String>> =
        std::sync::OnceLock::new();
    LABELS.get_or_init(Default::default)
}

/// `<cli> <subcommand> <target>` — container removal (`rm`) or image removal
/// (`rmi`). Errors on a non-zero exit so callers can count per-item failures.
pub(super) fn cli_remove(
    cli: ContainerCli,
    subcommand: &'static str,
    target: &str,
) -> Result<(), EngineError> {
    let cli_bin = cli.bin;
    let output = crate::engine::host_cli::checked_output(
        cli.command()
            .args([subcommand, target])
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
        cli_bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(EngineError::Container(format!(
            "{cli_bin} {subcommand} {target} failed: {stderr}"
        )));
    }
    Ok(())
}

/// `inspect` one container. A refusal for a container the runtime no longer
/// lists is `AgentNotFound`: it was removed since the caller listed it. Any
/// other refusal, and a runtime that cannot be asked, stays an error.
pub(super) fn cli_inspect(
    cli: &ContainerCli,
    format: &[&str],
    id: &str,
) -> Result<std::process::Output, EngineError> {
    let out = crate::engine::host_cli::bounded_output(
        cli.command().arg("inspect").args(format).arg(id),
        cli.bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    if out.status.success() {
        return Ok(out);
    }
    if !(cli.exists)(cli, id, crate::engine::host_cli::CLI_TIMEOUT)? {
        return Err(EngineError::AgentNotFound { id: id.into() });
    }
    Err(EngineError::Container(
        "resource identity inspection failed".into(),
    ))
}

/// How long a refused stop waits for the container to leave the runtime's
/// listing before it is reported as still there.
const REMOVAL_SETTLE: Duration = Duration::from_secs(2);

/// Stop a container, then remove it: the one place Docker and Apple do so.
/// The request's grace is how long the runtime waits after SIGTERM before it
/// kills; without a grace, `rm -f` kills and removes at once. Every call ends
/// at the request's one deadline, and none starts after it.
///
/// `Gone` means the runtime removed the container or does not list it. A
/// container it still lists, a refusal it cannot explain and no answer
/// (stopped daemon, deadline reached) are `NotConfirmed`, never read as gone.
/// A missing CLI is an error.
///
/// A launch whose `run` process is still alive is stopped through
/// `process::stop_launch`, since its container may not exist yet.
pub(super) fn cli_stop_and_remove(
    cli: &ContainerCli,
    id: &str,
    request: &StopRequest,
) -> Result<StopOutcome, EngineError> {
    use crate::engine::host_cli::{bounded_output, CLI_TIMEOUT};
    let window = request.begin(cli.stop_grace);
    // `Some(reason)` when the call did not succeed.
    let call = |args: &[&str], normal: Duration| -> Result<Option<String>, EngineError> {
        let step = format!("{} {} {id}", cli.bin, args[0]);
        let Some(limit) = window.limit(normal) else {
            return Ok(Some(format!("{step}: the stop's deadline was reached")));
        };
        match bounded_output(cli.command().args(args), cli.bin, limit) {
            Ok(output) if output.status.success() => Ok(None),
            Ok(output) => Ok(Some(format!(
                "{step} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))),
            Err(error @ EngineError::ContainerRuntimeUnavailable { .. }) => Err(error),
            Err(error) => Ok(Some(format!("{step}: {error}"))),
        }
    };
    let (reason, settled) = if window.is_kill() {
        match call(&["rm", "-f", id], CLI_TIMEOUT)? {
            None => return Ok(StopOutcome::Gone),
            // The runtime may be removing it already (a remove-on-exit
            // container): wait for that as long as the request allows.
            Some(refused) => (refused, window.deadline()),
        }
    } else {
        let seconds = window.grace().as_secs().to_string();
        let stop = call(&["stop", "-t", &seconds, id], window.grace() + CLI_TIMEOUT)?;
        match (stop, call(&["rm", id], CLI_TIMEOUT)?) {
            (None, None) => return Ok(StopOutcome::Gone),
            // A container the runtime removes on exit can stay listed for a
            // moment while that removal finishes.
            (None, Some(leftover)) => (leftover, window.deadline()),
            (Some(refused), _) => (refused, Instant::now() + REMOVAL_SETTLE),
        }
    };
    loop {
        let Some(limit) = window.limit(CLI_TIMEOUT) else {
            return Ok(StopOutcome::NotConfirmed { reason });
        };
        match (cli.exists)(cli, id, limit) {
            Ok(false) => return Ok(StopOutcome::Gone),
            Ok(true) if Instant::now() < settled => {
                std::thread::sleep(Duration::from_millis(100).min(limit));
            }
            Ok(true) => return Ok(StopOutcome::NotConfirmed { reason }),
            Err(error @ EngineError::ContainerRuntimeUnavailable { .. }) => return Err(error),
            Err(error) => {
                return Ok(StopOutcome::NotConfirmed {
                    reason: format!("{reason}; its lookup failed: {error}"),
                })
            }
        }
    }
}

/// The image-store operations every host-CLI build backend (Docker, Apple)
/// performs identically, stated once inside each `impl ContainerBackend`: a
/// build backend keeps no notices, records no content identity, never
/// matches an import source, and imports synchronously after one
/// cancellation check (the environment changes nothing for a host CLI).
macro_rules! host_cli_build_backend_ops {
    () => {
        fn take_notices(&self) -> Vec<String> {
            Vec::new()
        }
        fn image_identity(
            &self,
            _tag: &str,
        ) -> Result<Option<$crate::data::oci_identity::ImageIdentity>, $crate::engine::error::EngineError>
        {
            Ok(None)
        }
        fn image_matches_source(
            &self,
            _request: &$crate::engine::agent_runtime::ImageImportRequest,
        ) -> Result<bool, $crate::engine::error::EngineError> {
            Ok(false)
        }
        fn import_image_cancellable(
            &self,
            request: &$crate::engine::agent_runtime::ImageImportRequest,
            sink: &mut dyn $crate::data::message::UserMessageSink,
            cancel: &$crate::engine::oci::CancelToken,
        ) -> Result<$crate::engine::agent_runtime::ImportedImage, $crate::engine::error::EngineError>
        {
            cancel.check()?;
            self.import_image(request, sink)
        }
        fn import_image_cancellable_in(
            &self,
            request: &$crate::engine::agent_runtime::ImageImportRequest,
            _env: &$crate::data::config::env::EnvSnapshot,
            sink: &mut dyn $crate::data::message::UserMessageSink,
            cancel: &$crate::engine::oci::CancelToken,
        ) -> Result<$crate::engine::agent_runtime::ImportedImage, $crate::engine::error::EngineError>
        {
            self.import_image_cancellable(request, sink, cancel)
        }
    };
}
pub(super) use host_cli_build_backend_ops;

#[cfg(all(test, unix))]
mod deadline_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A `docker` that never answers.
    fn hung_cli(s: &awman_test_support::TestSandbox) -> ContainerCli {
        let bin = s.root().join("hung");
        std::fs::create_dir_all(&bin).unwrap();
        let docker = bin.join("docker");
        std::fs::write(&docker, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env: std::collections::BTreeMap<String, String> = s
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        env.insert("PATH".into(), bin.display().to_string());
        // Test isolation admits a fake only under the snapshot's temp root.
        env.insert("TMPDIR".into(), s.root().display().to_string());
        ContainerCli::DOCKER.in_env(
            crate::data::config::env::EnvSnapshot::from_full_env(env)
                .with_invocation(s.work(), vec!["awman".into()]),
        )
    }

    #[test]
    fn a_hung_cli_ends_at_the_deadline_its_call_was_given() {
        let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "container::a_hung_cli_ends_at_the_deadline_its_call_was_given",
        ));
        let cli = hung_cli(&s);

        // The probe's own timeout, not the ten seconds of other calls.
        let started = Instant::now();
        let error = cli_run_probe(
            cli.clone(),
            &ProbeRequest {
                tools: &[],
                image: "fixture",
                script: "true",
                timeout: Duration::from_millis(300),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // The one deadline covers every call of a stop, whatever its grace.
        // No answer is "not confirmed", never "gone".
        for request in [
            || StopRequest::kill(Duration::from_millis(600)),
            || StopRequest::with_grace(Duration::from_secs(10), Duration::from_millis(600)),
        ] {
            let started = Instant::now();
            let outcome = cli_stop_and_remove(&cli, "awman-hung", &request()).unwrap();
            let took = started.elapsed();
            assert!(
                matches!(&outcome, StopOutcome::NotConfirmed { reason } if reason.contains("timed out")),
                "{outcome:?}"
            );
            assert!(
                (Duration::from_millis(500)..Duration::from_secs(5)).contains(&took),
                "{took:?}"
            );
        }
        s.finish();
    }
}
