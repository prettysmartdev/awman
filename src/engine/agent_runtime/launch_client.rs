//! The runtime's client process that a lost awman left behind.
//!
//! `docker run` (and `container run`) is a process of its own. When awman is
//! killed it can live on, and it can still create and start its container
//! long after a lookup found none. So the absence of a container proves
//! nothing while that client lives. It is found by the one thing that names
//! exactly one execution: the container name in its arguments. A process id
//! kept in a file could name another process by now, and a crash could come
//! before it is written.

use std::time::{Duration, Instant};

use crate::engine::error::EngineError;

/// How often an ended client is looked for again.
const POLL: Duration = Duration::from_millis(20);

/// The runtime client that was asked to create the container `name`.
#[derive(Debug, Clone)]
pub struct LaunchClient {
    name: String,
}

impl LaunchClient {
    pub fn of(container_name: impl Into<String>) -> Self {
        Self {
            name: container_name.into(),
        }
    }

    /// End every client that could still create or start this container, and
    /// return once none is left. It is awman's own child and never an agent;
    /// it is killed, because a client that is asked to exit forwards the
    /// request to its container instead of giving up on it.
    ///
    /// `Err` when a client outlives `deadline`, or when this platform cannot
    /// tell: then nothing is known about the container either.
    pub fn end(&self, deadline: Instant) -> Result<(), EngineError> {
        loop {
            let clients = processes::naming(&self.name)?;
            if clients.is_empty() {
                return Ok(());
            }
            for pid in &clients {
                tracing::warn!(pid, container = %self.name, "ending the runtime client of a lost launch");
                processes::kill(*pid);
            }
            if Instant::now() >= deadline {
                return Err(EngineError::Container(format!(
                    "the runtime client that creates {} could not be ended",
                    self.name
                )));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// Whether `argv` asks a runtime for a container called `name`.
fn names_container<'a>(argv: impl IntoIterator<Item = &'a str>, name: &str) -> bool {
    let mut after_flag = false;
    for arg in argv {
        if (after_flag && arg == name) || arg.strip_prefix("--name=") == Some(name) {
            return true;
        }
        after_flag = arg == "--name";
    }
    false
}

#[cfg(target_os = "linux")]
mod processes {
    use super::{names_container, EngineError};
    use std::os::unix::fs::MetadataExt;

    /// This user's processes that were asked for the container `name`. One
    /// that has ended and is not reaped yet has no arguments any more.
    pub(super) fn naming(name: &str) -> Result<Vec<u32>, EngineError> {
        let own = nix::unistd::geteuid().as_raw();
        let entries = std::fs::read_dir("/proc").map_err(|e| EngineError::io("/proc", e))?;
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            // A process that ends while it is read is not a client any more.
            let Ok(argv) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let argv = String::from_utf8_lossy(&argv);
            if names_container(argv.split('\0'), name)
                && entry.metadata().is_ok_and(|meta| meta.uid() == own)
            {
                found.push(pid);
            }
        }
        Ok(found)
    }

    pub(super) use super::kill;
}

#[cfg(all(unix, not(target_os = "linux")))]
mod processes {
    use super::{names_container, EngineError};
    use crate::engine::host_cli::{checked_output, CLI_TIMEOUT};

    pub(super) fn naming(name: &str) -> Result<Vec<u32>, EngineError> {
        let uid = nix::unistd::geteuid().as_raw().to_string();
        // `-x`: also without a controlling terminal, as a daemon's children
        // are. `-ww`: never cut a line. One `-o` for each column, because a
        // header text extends to the end of its argument.
        let output = checked_output(
            std::process::Command::new("/bin/ps")
                .args(["-axww", "-o", "uid=", "-o", "pid=", "-o", "command="]),
            "ps",
            CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container(
                "the running processes could not be listed".into(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let own = words.next()? == uid;
                let pid = words.next()?.parse().ok()?;
                let ours = own && names_container(words, name);
                ours.then_some(pid)
            })
            .collect())
    }

    pub(super) use super::kill;
}

#[cfg(unix)]
fn kill(pid: u32) {
    if let Ok(pid) = i32::try_from(pid) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

/// Another process's arguments are not readable here, so whether a client is
/// left is unknown and the container cannot be proven gone.
#[cfg(not(unix))]
mod processes {
    use super::EngineError;

    pub(super) fn naming(_name: &str) -> Result<Vec<u32>, EngineError> {
        Err(EngineError::NotImplemented(
            "finding the runtime client of a lost launch",
        ))
    }
    pub(super) fn kill(_pid: u32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_client_that_was_asked_for_the_container_is_named() {
        let named = |line: &str| names_container(line.split(' '), "awman-profile-a");
        assert!(named("docker run --rm --name awman-profile-a image"));
        assert!(named("container run --name=awman-profile-a image"));
        assert!(named("/bin/sh /path/docker run --name awman-profile-a"));
        for other in [
            "docker inspect awman-profile-a",
            "docker run --name awman-profile-ab image",
            "docker run --name other image awman-profile-a",
            "docker run --name",
            "",
        ] {
            assert!(!named(other), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_container_no_client_was_asked_for_needs_no_waiting() {
        let name = format!("awman-profile-{}", uuid::Uuid::new_v4());
        LaunchClient::of(name).end(Instant::now()).unwrap();
    }
}
