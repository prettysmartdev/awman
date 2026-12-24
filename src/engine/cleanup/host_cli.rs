//! Bounded calls to a runtime's own CLI for cleanup.
//!
//! Arguments are always a fixed list, never a shell string. Queries observe
//! the command's cancellation; a removal that was sent is waited for instead,
//! because killing the client would not tell whether the runtime did it.

use std::io::{Read, Seek};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::data::config::env::EnvSnapshot;
use crate::engine::cleanup::control::{CleanupControl, DEFAULT_PROBE_TIMEOUT};

/// Most output one query may return.
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;

/// How long one removal may take before its result is reported as unknown.
const REMOVAL_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// The last line the CLI wrote to stderr, for a user-visible reason.
    pub fn error(&self) -> String {
        self.stderr
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("no error was reported")
            .to_string()
    }
}

/// Run a read-only query.
pub(super) fn query(
    env: &EnvSnapshot,
    binary: &str,
    args: &[&str],
    control: &CleanupControl,
) -> Result<Output, String> {
    run(env, binary, args, DEFAULT_PROBE_TIMEOUT, Some(control))
}

/// Run one removal by identity.
pub(super) fn remove(env: &EnvSnapshot, binary: &str, args: &[&str]) -> Result<Output, String> {
    run(env, binary, args, REMOVAL_TIMEOUT, None)
}

fn run(
    env: &EnvSnapshot,
    binary: &str,
    args: &[&str],
    timeout: Duration,
    control: Option<&CleanupControl>,
) -> Result<Output, String> {
    let text = |e: std::io::Error| format!("{binary}: {e}");
    let mut out = tempfile::tempfile().map_err(text)?;
    let mut err = tempfile::tempfile().map_err(text)?;
    let mut command: Command = crate::engine::host_cli::command(env, binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(text)?)
        .stderr(err.try_clone().map_err(text)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("the {binary} CLI is not installed"),
        _ => text(e),
    })?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        let stop = match control.map_or(Ok(()), CleanupControl::check) {
            Err(interrupted) => Some(interrupted.to_string()),
            Ok(()) if Instant::now() >= deadline => Some(format!("{binary} timed out")),
            Ok(()) => None,
        };
        let failure = match (stop, child.try_wait()) {
            (_, Ok(Some(status))) => break status,
            (None, Ok(None)) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            (Some(reason), _) => reason,
            (None, Err(e)) => text(e),
        };
        #[cfg(unix)]
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(failure);
    };
    let read = |file: &mut std::fs::File| -> Result<String, String> {
        if file.metadata().map_err(text)?.len() > MAX_OUTPUT {
            return Err(format!("{binary} returned more output than expected"));
        }
        let mut bytes = Vec::new();
        file.rewind().map_err(text)?;
        file.read_to_end(&mut bytes).map_err(text)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    Ok(Output {
        ok: status.success(),
        stdout: read(&mut out)?,
        stderr: read(&mut err)?,
    })
}
