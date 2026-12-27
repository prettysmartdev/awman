//! The runtime's client process that a lost awman left behind.
//!
//! `docker run` (and `container run`) is a process of its own. When awman is
//! killed it can live on, and it can still create and start its container
//! long after a lookup found none. So the absence of a container proves
//! nothing while that client lives. It is found by the one thing that names
//! exactly one execution or command: the container name in its arguments. A
//! process id kept in a file could name another process by now, and a crash
//! could come before it is written.
//!
//! The arguments alone are not enough. A container's processes are ordinary
//! processes of this machine on Linux, often of the same user, and an agent
//! can choose their arguments. So a client also has to run in awman's own PID
//! namespace and be the runtime's CLI.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::engine::error::EngineError;

/// How often an ended client is looked for again.
const POLL: Duration = Duration::from_millis(20);

/// The CLIs that create a container by name.
const CLI_NAMES: [&str; 2] = ["docker", "container"];

/// The runtime clients that were asked to create the containers it names.
#[derive(Debug, Clone, Default)]
pub struct LaunchClient {
    names: Vec<String>,
    prefixes: Vec<String>,
    spared: Option<String>,
    cli: Option<PathBuf>,
}

impl LaunchClient {
    /// The client of exactly this container.
    pub fn of(container_name: impl Into<String>) -> Self {
        Self::default().and(container_name)
    }

    /// The clients of every container whose name starts with `prefix`.
    pub fn with_name_prefix(prefix: impl Into<String>) -> Self {
        Self {
            prefixes: vec![prefix.into()],
            ..Self::default()
        }
    }

    /// Also the client of exactly this container.
    pub fn and(mut self, container_name: impl Into<String>) -> Self {
        self.names.push(container_name.into());
        self
    }

    /// But none whose container's name starts with `prefix`.
    pub fn sparing_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.spared = Some(prefix.into());
        self
    }

    /// The CLI that awman launches containers with
    /// (`AgentRuntimeEngine::launch_cli`). Without it, a client is known by
    /// the file name of its executable.
    pub fn run_by(mut self, cli: impl Into<PathBuf>) -> Self {
        self.cli = Some(cli.into());
        self
    }

    /// End every client that could still create or start such a container, and
    /// return once none is left. It is awman's own child and never an agent;
    /// it is killed, because a client that is asked to exit forwards the
    /// request to its container instead of giving up on it.
    ///
    /// `Err` when a client outlives `deadline`, or when this platform cannot
    /// tell: then nothing is known about the container either.
    pub fn end(&self, deadline: Instant) -> Result<(), EngineError> {
        self.end_all(deadline).map(|_| ())
    }

    /// [`Self::end`], and whether there was a client. Its last request may
    /// still be under way in the runtime, so a container can appear shortly
    /// after a listing shows none.
    pub fn end_all(&self, deadline: Instant) -> Result<bool, EngineError> {
        let is_client = |process: &Process| self.runs(process);
        let mut any = false;
        loop {
            let clients = processes::matching(&is_client)?;
            if clients.is_empty() {
                return Ok(any);
            }
            any = true;
            for pid in clients {
                tracing::warn!(pid, containers = ?self, "ending the runtime client of a lost launch");
                processes::kill(pid, &is_client);
            }
            if Instant::now() >= deadline {
                return Err(EngineError::Container(format!(
                    "the runtime client that creates {} could not be ended",
                    [self.names.as_slice(), &self.prefixes].concat().join(", ")
                )));
            }
            std::thread::sleep(POLL);
        }
    }

    fn runs(&self, process: &Process) -> bool {
        let argv = process.argv.iter().map(String::as_str);
        container_name(argv).is_some_and(|name| self.names_container(name)) && self.is_cli(process)
    }

    fn names_container(&self, name: &str) -> bool {
        let spared = |prefix: &String| name.starts_with(prefix.as_str());
        !self.spared.as_ref().is_some_and(spared)
            && (self.names.iter().any(|own| own == name)
                || self
                    .prefixes
                    .iter()
                    .any(|prefix| name.starts_with(prefix.as_str())))
    }

    /// Whether the process is the runtime's CLI: the resolved file, or one
    /// with a CLI's file name, because a resolved launcher (a version manager,
    /// a packaged app) starts the real one from elsewhere. What a CLI that is
    /// a script runs can't be told, so there its arguments decide.
    fn is_cli(&self, process: &Process) -> bool {
        if self.cli.as_deref().is_some_and(is_script) {
            return true;
        }
        let known_name = |path: &Path| {
            path.file_name().is_some_and(|name| {
                CLI_NAMES.iter().any(|cli| name == *cli)
                    || self.cli.as_deref().and_then(Path::file_name) == Some(name)
            })
        };
        // The script of an interpreter is its first argument.
        let mut programs = process.exe.iter().map(PathBuf::as_path).chain(
            process
                .argv
                .get(1)
                .map(Path::new)
                .filter(|path| path.is_absolute() && is_script(path)),
        );
        programs.any(|path| {
            known_name(path)
                || self.cli.as_deref().is_some_and(|cli| {
                    cli.canonicalize()
                        .is_ok_and(|cli| path.canonicalize().is_ok_and(|path| path == cli))
                })
        })
    }
}

/// What is known of a running process.
struct Process {
    argv: Vec<String>,
    exe: Option<PathBuf>,
}

fn is_script(path: &Path) -> bool {
    use std::io::Read;
    let mut start = [0; 2];
    std::fs::File::open(path).is_ok_and(|mut file| file.read_exact(&mut start).is_ok())
        && &start == b"#!"
}

/// The name of the container that `argv` asks a runtime for.
fn container_name<'a>(argv: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut after_flag = false;
    for arg in argv {
        if after_flag {
            return Some(arg);
        }
        if let Some(name) = arg.strip_prefix("--name=") {
            return Some(name);
        }
        after_flag = arg == "--name";
    }
    None
}

#[cfg(target_os = "linux")]
mod processes {
    use super::{EngineError, Process};
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    /// This user's processes in awman's own PID namespace that `is_client`
    /// accepts. One that has ended and is not reaped yet has no arguments any
    /// more.
    pub(super) fn matching(is_client: &dyn Fn(&Process) -> bool) -> Result<Vec<u32>, EngineError> {
        let entries = std::fs::read_dir("/proc").map_err(|e| EngineError::io("/proc", e))?;
        Ok(entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .filter(|pid| is_ours(*pid, is_client))
            .collect())
    }

    /// Never hits a process that got the id of an ended client: the signal
    /// goes to the process that was checked while its handle was open.
    pub(super) fn kill(pid: u32, is_client: &dyn Fn(&Process) -> bool) {
        let Some(id) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return;
        };
        match pidfd_open(id, PidfdFlags::empty()) {
            Ok(process) => {
                if is_ours(pid, is_client) {
                    let _ = pidfd_send_signal(&process, Signal::KILL);
                }
            }
            // A kernel without process handles.
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {
                if is_ours(pid, is_client) {
                    super::kill(pid);
                }
            }
            Err(_) => {}
        }
    }

    /// A process that ends while it is read is not a client any more.
    fn is_ours(pid: u32, is_client: &dyn Fn(&Process) -> bool) -> bool {
        let dir = PathBuf::from(format!("/proc/{pid}"));
        let Ok(argv) = std::fs::read(dir.join("cmdline")) else {
            return false;
        };
        let argv: Vec<String> = argv
            .split(|byte| *byte == 0)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        // Another user's or a dying process has no readable executable; what
        // it was started as is the next best.
        let exe = std::fs::read_link(dir.join("exe"))
            .ok()
            .map(without_deleted_mark)
            .or_else(|| argv.first().map(PathBuf::from));
        is_client(&Process { argv, exe })
            && std::fs::metadata(&dir)
                .is_ok_and(|meta| meta.uid() == nix::unistd::geteuid().as_raw())
            && in_own_pid_namespace(&dir)
    }

    /// The kernel marks a running file that was replaced, as an update of the
    /// CLI does.
    fn without_deleted_mark(exe: PathBuf) -> PathBuf {
        match exe.to_str().and_then(|exe| exe.strip_suffix(" (deleted)")) {
            Some(path) => path.into(),
            None => exe,
        }
    }

    /// `NSpid` can be read of every process, and has one id for each
    /// namespace that the process is nested in. The link tells two namespaces
    /// of the same depth apart, but a process can make its own unreadable.
    fn in_own_pid_namespace(dir: &Path) -> bool {
        let own = Path::new("/proc/self");
        let depth = |dir: &Path| {
            let status = std::fs::read_to_string(dir.join("status")).ok()?;
            let ids = status
                .lines()
                .find_map(|line| line.strip_prefix("NSpid:"))?;
            Some(ids.split_whitespace().count())
        };
        let namespace = |dir: &Path| std::fs::read_link(dir.join("ns/pid")).ok();
        depth(dir) == depth(own)
            && namespace(dir).is_none_or(|theirs| namespace(own).is_none_or(|own| own == theirs))
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod processes {
    use super::{EngineError, Process};
    use crate::engine::host_cli::{checked_output, CLI_TIMEOUT};

    /// A container's processes run in a virtual machine here, so none of them
    /// is listed.
    pub(super) fn matching(is_client: &dyn Fn(&Process) -> bool) -> Result<Vec<u32>, EngineError> {
        // `-x`: also without a controlling terminal, as a daemon's children
        // are.
        listed(&["-ax"], is_client)
    }

    /// There is no handle on a process here. Its arguments are read again
    /// right before the signal, so that the id of a client that has ended
    /// meanwhile is not signalled.
    pub(super) fn kill(pid: u32, is_client: &dyn Fn(&Process) -> bool) {
        if listed(&["-p", &pid.to_string()], is_client).is_ok_and(|found| found == [pid]) {
            super::kill(pid);
        }
    }

    fn listed(
        which: &[&str],
        is_client: &dyn Fn(&Process) -> bool,
    ) -> Result<Vec<u32>, EngineError> {
        let uid = nix::unistd::geteuid().as_raw().to_string();
        // `-ww`: never cut a line. One `-o` for each column, because a header
        // text extends to the end of its argument.
        let output = checked_output(
            std::process::Command::new("/bin/ps")
                .args(which)
                .args(["-ww", "-o", "uid=", "-o", "pid=", "-o", "command="]),
            "ps",
            CLI_TIMEOUT,
        )?;
        // `-p` also fails when that process has ended.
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
                let argv: Vec<String> = words.map(Into::into).collect();
                let exe = program(line, &argv);
                (own && is_client(&Process { argv, exe })).then_some(pid)
            })
            .collect())
    }

    /// What the process was started as. Its path can have spaces, which the
    /// listing does not mark, and ends before the runtime's verb.
    fn program(line: &str, argv: &[String]) -> Option<std::path::PathBuf> {
        let start = line.find(argv.first()?.as_str())?;
        let end = line[start..]
            .find(" run ")
            .map_or(argv[0].len(), |length| length);
        Some(line[start..start + end].into())
    }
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
    use super::{EngineError, Process};

    pub(super) fn matching(_is_client: &dyn Fn(&Process) -> bool) -> Result<Vec<u32>, EngineError> {
        Err(EngineError::NotImplemented(
            "finding the runtime client of a lost launch",
        ))
    }
    pub(super) fn kill(_pid: u32, _is_client: &dyn Fn(&Process) -> bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(exe: &str, line: &str) -> Process {
        Process {
            argv: line.split(' ').map(Into::into).collect(),
            exe: Some(exe.into()),
        }
    }

    #[test]
    fn only_the_client_that_was_asked_for_the_container_is_named() {
        let client = LaunchClient::of("awman-profile-a");
        let named = |line: &str| client.runs(&started("/usr/bin/docker", line));
        assert!(named("docker run --rm --name awman-profile-a image"));
        assert!(named("container run --name=awman-profile-a image"));
        for other in [
            "docker inspect awman-profile-a",
            "docker run --name awman-profile-ab image",
            "docker run --name other image awman-profile-a",
            "docker run --name other image --name awman-profile-a",
            "docker run --name",
            "",
        ] {
            assert!(!named(other), "{other}");
        }
    }

    #[test]
    fn a_prefix_names_every_client_of_a_command_but_the_spared_ones() {
        let client = LaunchClient::with_name_prefix("awman-cmd-a-").and("awman-profile-x");
        let agents = client.clone().sparing_prefix("awman-cmd-a-phase-");
        for (name, any, agent) in [
            ("awman-cmd-a-0-1f", true, true),
            ("awman-cmd-a-phase-1f", true, false),
            ("awman-profile-x", true, true),
            ("awman-cmd-ab-0-1f", false, false),
            ("awman-profile-xy", false, false),
        ] {
            let process = started(
                "/usr/bin/docker",
                &format!("docker run --name {name} image"),
            );
            assert_eq!(client.runs(&process), any, "{name}");
            assert_eq!(agents.runs(&process), agent, "{name}");
        }
    }

    #[test]
    fn the_arguments_alone_do_not_make_a_client() {
        let dir = tempfile::tempdir().unwrap();
        let line = "docker run --name awman-profile-a image";
        let file = |name: &str, content: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let shell = file("sh", "ELF");
        let by_name = LaunchClient::of("awman-profile-a");
        assert!(!by_name.runs(&started(shell.to_str().unwrap(), line)));
        assert!(by_name.runs(&started("/opt/other/docker", line)));

        // The resolved file counts under whatever name.
        let cli = file("runtime-cli", "ELF");
        let resolved = by_name.clone().run_by(&cli);
        assert!(resolved.runs(&started(cli.to_str().unwrap(), line)));
        assert!(!by_name.runs(&started(cli.to_str().unwrap(), line)));
        assert!(!resolved.runs(&started(shell.to_str().unwrap(), line)));

        // A script is run by an interpreter, or replaces itself.
        let script = file("docker", "#!/bin/sh\n");
        let run = format!("/bin/sh {} run --name awman-profile-a", script.display());
        assert!(by_name.runs(&started("/bin/sh", &run)));
        assert!(by_name
            .run_by(&script)
            .runs(&started("/usr/bin/podman", line)));
    }

    #[cfg(unix)]
    #[test]
    fn a_container_no_client_was_asked_for_needs_no_waiting() {
        let name = format!("awman-profile-{}", uuid::Uuid::new_v4());
        assert!(!LaunchClient::of(name).end_all(Instant::now()).unwrap());
    }
}
