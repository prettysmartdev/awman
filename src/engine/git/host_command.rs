//! Host Git must not run repository-supplied hooks, monitors or content drivers.
use super::transport::TransportGuard;
use crate::data::config::env::EnvSnapshot;
use crate::engine::error::EngineError;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

mod config_scan;
#[cfg(unix)]
mod config_view;
mod kept_pins;
#[cfg(unix)]
pub(super) use config_view::ConfigView;
pub(super) use kept_pins::KeptPins;
#[cfg(all(test, unix))]
mod tests;

type Result<T> = std::result::Result<T, EngineError>;

/// Settings every host command overrides, whatever the repository says.
const FIXED_SETTINGS: [&str; 11] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "commit.gpgSign=false",
    "tag.gpgSign=false",
    "push.gpgSign=false",
    "maintenance.auto=false",
    "gc.auto=0",
    "diff.external=",
    "protocol.ext.allow=never",
    "submodule.recurse=false",
    "core.alternateRefsCommand=",
];

/// Hook events a Git command awman runs can raise. Since Git 2.54 a
/// configuration file can define hooks (`hook.<name>.command`), which
/// `core.hooksPath` does not cover. `hook.<event>.enabled` turns an event off
/// whatever the hook is called; versions that only know the per-name setting
/// are covered by [`config_scan`]. Earlier versions ignore both.
const HOOK_EVENTS: [&str; 20] = [
    "applypatch-msg",
    "commit-msg",
    "post-applypatch",
    "post-checkout",
    "post-commit",
    "post-index-change",
    "post-merge",
    "post-receive",
    "post-rewrite",
    "post-update",
    "pre-auto-gc",
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "pre-rebase",
    "pre-receive",
    "prepare-commit-msg",
    "push-to-checkout",
    "reference-transaction",
    "update",
];

pub(super) fn command(snapshot: &EnvSnapshot, cwd: &Path) -> Result<Command> {
    let mut command = discovery_command(snapshot, cwd)?;
    if cwd.join(".git").exists() {
        // The session/lifecycle owns the mount root. Writable core.worktree
        // configuration must never redirect host staging or checkout.
        command
            .arg("-c")
            .arg(format!("core.worktree={}", cwd.display()));
    }
    Ok(command)
}

/// Run a command that writes files of the checkout at `cwd`. On Unix it reads
/// its settings from a [`ConfigView`], so that they are the same from start to
/// end. What it writes to the repository's configuration is lost.
pub(super) fn settled_output<S: AsRef<OsStr>>(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    args: &[S],
) -> Result<Output> {
    #[cfg(unix)]
    let view = ConfigView::new(
        snapshot,
        cwd,
        &TransportGuard::new(tokio_util::sync::CancellationToken::new()),
    )?;
    #[cfg(unix)]
    let mut command = view.command(snapshot, cwd)?;
    #[cfg(not(unix))]
    let mut command = command(snapshot, cwd)?;
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            let name = args.first().map_or("".as_ref(), AsRef::as_ref);
            EngineError::Git(format!("invoke `git {}`: {e}", name.display()))
        })
}

/// A [`command`] that contacts a remote on purpose, also to get the missing
/// objects of a partial clone. The remote can be on this machine.
pub(super) fn remote_command(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    guard: &TransportGuard,
) -> Result<Command> {
    let mut pins = config_scan::scan(snapshot, cwd, guard, &[])?;
    pins.allow_local_fetch();
    checkout_command(snapshot, cwd, &pins)
}

/// A host Git command used only to observe repository state. Disabling
/// optional locks keeps commands such as `status` from refreshing and
/// replacing the index as a side effect. Commands that intentionally mutate
/// repository state must continue to use [`command`] so Git can take its
/// required locks normally.
pub(super) fn observation_command(snapshot: &EnvSnapshot, cwd: &Path) -> Result<Command> {
    let mut command = command(snapshot, cwd)?;
    command.env("GIT_OPTIONAL_LOCKS", "0");
    Ok(command)
}

/// Upper bound for one local query that looks at the work tree. Reading every
/// file of a large checkout takes a while, but an ignore file that is a FIFO
/// would hold Git for ever.
pub(super) const CONTENT_TIMEOUT: Duration = Duration::from_secs(60);

/// What the read-only porcelain commands of one operation share: a private
/// copy of the checkout's index and, on Unix, a private configuration.
///
/// `git diff` against the working tree refreshes stat data and rewrites the
/// index even when optional locks are disabled. Pointing `GIT_INDEX_FILE` at
/// this copy keeps that refresh away from the live index (which a running
/// guest may be using) while Git still reports accurate results. The copy is
/// removed when the value is dropped.
///
/// Open one for each operation, not for longer: the queries see the index and
/// the configuration as they were then.
pub(super) struct PrivateIndex {
    snapshot: EnvSnapshot,
    cwd: PathBuf,
    path: PathBuf,
    _dir: tempfile::TempDir,
    #[cfg(unix)]
    view: ConfigView,
}

impl PrivateIndex {
    pub(super) fn open(snapshot: &EnvSnapshot, cwd: &Path) -> Result<Self> {
        let guard = TransportGuard {
            timeout: CONTENT_TIMEOUT,
            ..TransportGuard::new(Default::default())
        };
        #[cfg(unix)]
        let view = ConfigView::new(snapshot, cwd, &guard)?;
        #[cfg(unix)]
        let live = view.index.clone();
        #[cfg(not(unix))]
        let live = live_index(snapshot, cwd, &guard)?;
        let (dir, path) = copy_index(&live)?;
        Ok(Self {
            snapshot: snapshot.clone(),
            cwd: cwd.to_path_buf(),
            path,
            _dir: dir,
            #[cfg(unix)]
            view,
        })
    }

    /// An [`observation_command`] with this index.
    ///
    /// On Unix the command also reads its configuration from the private
    /// [`ConfigView`], so later changes of the repository's
    /// configuration do not affect it. Use it for queries
    /// about content (`status`, `diff`, `ls-files`): queries about the layout
    /// (`rev-parse --git-common-dir`, `worktree list`) would name the view.
    ///
    /// Windows needs a privilege to create the links a view is made of, so the
    /// command there relies on the overridden settings alone, and reads the
    /// configuration for each command.
    fn command(&self) -> Result<Command> {
        #[cfg(unix)]
        let mut command = self.view.command(&self.snapshot, &self.cwd)?;
        #[cfg(not(unix))]
        let mut command = observation_command(&self.snapshot, &self.cwd)?;
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_INDEX_FILE", &self.path);
        Ok(command)
    }

    /// Run one query, for at most [`CONTENT_TIMEOUT`].
    pub(super) fn output<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output> {
        self.output_within(args, CONTENT_TIMEOUT)
    }

    pub(super) fn output_within<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        timeout: Duration,
    ) -> Result<Output> {
        let command = args.first().map_or("".as_ref(), AsRef::as_ref);
        let what = format!("`git {}` in {}", command.display(), self.cwd.display());
        bounded_output(self.command()?.args(args), timeout, &what)
    }
}

/// Copy the index at `live` into a private temporary file. A missing index is
/// copied as a missing index, but only when its directory exists, so a
/// mis-resolved path can never silently turn into an empty index that reports
/// every file deleted.
fn copy_index(live: &Path) -> Result<(tempfile::TempDir, PathBuf)> {
    let dir = tempfile::tempdir()
        .map_err(|error| EngineError::Git(format!("create private Git index: {error}")))?;
    let path = dir.path().join("index");
    // Git compares the index's time with each file's to notice a change made
    // in the same clock tick, so the copy keeps the time of the original.
    let copy = || {
        let mut source = open_regular(live)?;
        let modified = source.metadata()?.modified()?;
        let mut target = std::fs::File::create(&path)?;
        std::io::copy(&mut source, &mut target)?;
        target.set_modified(modified)
    };
    match copy() {
        Ok(()) => {}
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && live.parent().is_some_and(Path::is_dir) => {}
        Err(error) => {
            return Err(EngineError::Git(format!(
                "copy index {} for a read-only Git query: {error}",
                live.display()
            )));
        }
    }
    Ok((dir, path))
}

/// Open a file for reading, but nothing else: reading a FIFO or a device could
/// take for ever.
fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a FIFO would already wait for its other end.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let is_file = |metadata: std::fs::Metadata| match metadata.is_file() {
        true => Ok(()),
        false => Err(std::io::Error::other("it is not a regular file")),
    };
    // Before it is opened, too, because that alone has an effect on a device.
    is_file(std::fs::metadata(path)?)?;
    let file = options.open(path)?;
    is_file(file.metadata()?)?;
    Ok(file)
}

/// Where the checkout at `cwd` (the repository's or the linked worktree's
/// own) keeps its index.
#[cfg(not(unix))]
fn live_index(snapshot: &EnvSnapshot, cwd: &Path, guard: &TransportGuard) -> Result<PathBuf> {
    let mut command = observation_command(snapshot, cwd)?;
    let output = guard.output(command.args(["rev-parse", "--git-path", "index"]))?;
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "git rev-parse --git-path index failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let reported = String::from_utf8(output.stdout).map_err(|_| {
        EngineError::Git("git reported a non-UTF-8 index path; cannot observe it safely".into())
    })?;
    Ok(cwd.join(reported.trim_end_matches(['\n', '\r'])))
}

pub(super) fn discovery_command(snapshot: &EnvSnapshot, cwd: &Path) -> Result<Command> {
    let guard = TransportGuard::new(tokio_util::sync::CancellationToken::new());
    let pins = config_scan::scan(snapshot, cwd, &guard, &[])?;
    hardened_command(snapshot, cwd, &pins)
}

pub(super) fn command_guarded(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    guard: &TransportGuard,
) -> Result<Command> {
    let pins = config_scan::scan(snapshot, cwd, guard, &[])?;
    checkout_command(snapshot, cwd, &pins)
}

fn checkout_command(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    pins: &config_scan::Pins,
) -> Result<Command> {
    let mut command = hardened_command(snapshot, cwd, pins)?;
    if cwd.join(".git").exists() {
        command
            .arg("-c")
            .arg(format!("core.worktree={}", cwd.display()));
    }
    Ok(command)
}

/// A command with the fixed settings, and with `pins` for the programs that a
/// configuration names. `pins` has to come from the configuration that the
/// command will read.
fn hardened_command(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    pins: &config_scan::Pins,
) -> Result<Command> {
    let mut command = crate::engine::host_cli::command(snapshot, "git");
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        // Git 2.45 and maintained older releases know this variable. The scan
        // overrides the repository's transport programs for all versions.
        .env("GIT_NO_LAZY_FETCH", "1")
        // Host git runs behind frontends that cannot answer a credential
        // prompt (a TUI tab, the daemon). Fail instead of blocking on one.
        .env("GIT_TERMINAL_PROMPT", "0");
    for setting in FIXED_SETTINGS {
        command.args(["-c", setting]);
    }
    for event in HOOK_EVENTS {
        command.arg("-c").arg(format!("hook.{event}.enabled=false"));
    }
    pins.apply(&mut command)?;
    Ok(command)
}

/// Repository-scoped settings that select an executable, a credential
/// source or a network path for transport. Agents can write the repository's
/// `.git/config`, so a repo-local (or worktree-local) value for any of these
/// is refused before host git talks to a remote. Global settings are the
/// user's own and stay in force.
const UNTRUSTED_TRANSPORT_KEYS: &str = "^(core\\.(sshcommand|gitproxy|askpass)|credential\\..*helper|remote\\..*\\.(vcs|uploadpack|receivepack|proxy)|http\\..*(extraheader|proxy|sslverify|sslcainfo|sslcapath|sslcert|sslkey|cookiefile|curloptresolve))$";

/// Upper bound for one host network git operation (`ls-remote`, `fetch`).
pub(super) const NETWORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// A [`command`] for an operation that contacts `remote`. On top of the
/// local hardening it refuses repository-scoped transport executables and
/// credential sources, pins the remote's upload/receive-pack programs, and
/// makes SSH headless unless the user chose an SSH command through
/// their environment or global configuration.
pub(super) fn transport_command(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    remote: &str,
) -> Result<Command> {
    transport_command_guarded(
        snapshot,
        cwd,
        remote,
        &TransportGuard::new(tokio_util::sync::CancellationToken::new()),
    )
}
pub(super) fn transport_command_guarded(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    remote: &str,
    guard: &TransportGuard,
) -> Result<Command> {
    let mut command = remote_command(snapshot, cwd, guard)?;
    let mut user_ssh_command = false;
    for (scope, key) in config_keys_with_scope(snapshot, cwd, UNTRUSTED_TRANSPORT_KEYS, guard)? {
        if !matches!(scope.as_str(), "global" | "system" | "command") {
            return Err(EngineError::Git(format!(
                "refusing to contact remote '{remote}': repository configuration sets `{key}` ({scope} scope), which could run a program or redirect credentials on the host. Remove it from the repository's Git config (or move it to your global config) and retry."
            )));
        }
        user_ssh_command |= key == "core.sshcommand";
    }
    let env_ssh = snapshot
        .get_os(crate::data::config::env::GIT_SSH_COMMAND)
        .is_some()
        || snapshot.get_os(crate::data::config::env::GIT_SSH).is_some();
    if !env_ssh && !user_ssh_command {
        // ssh opens /dev/tty for host-key and passphrase prompts, which
        // GIT_TERMINAL_PROMPT does not cover.
        command.args(["-c", "core.sshCommand=ssh -o BatchMode=yes"]);
    }
    command
        .arg("-c")
        .arg(format!("remote.{remote}.uploadpack=git-upload-pack"))
        .arg("-c")
        .arg(format!("remote.{remote}.receivepack=git-receive-pack"))
        .args(["-c", "core.askPass="]);
    Ok(command)
}

/// `(scope, key)` for every configured key matching `pattern`. A failure to
/// read configuration is an error, never "nothing configured".
fn config_keys_with_scope(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    pattern: &str,
    guard: &TransportGuard,
) -> Result<Vec<(String, String)>> {
    let mut probe = crate::engine::host_cli::command(snapshot, "git");
    probe
        .args([
            "config",
            "--show-scope",
            "--null",
            "--name-only",
            "--get-regexp",
            pattern,
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .current_dir(cwd);
    let output = guard.output(&mut probe)?;
    // Exit 1 means no key matched.
    match output.status.code() {
        Some(0) => {}
        Some(1) => return Ok(Vec::new()),
        _ => {
            return Err(EngineError::Git(format!(
                "cannot read Git repository configuration ({}); repair the Git configuration and retry: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    let fields: Vec<String> = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .collect();
    Ok(fields
        .chunks(2)
        .filter(|pair| pair.len() == 2)
        .map(|pair| (pair[0].clone(), pair[1].to_ascii_lowercase()))
        .collect())
}

/// Run `command` with a null stdin, capturing output through files (so a
/// descendant holding a pipe cannot hang the read), and kill its process
/// group if it runs longer than `timeout`.
pub(super) fn bounded_output(
    command: &mut Command,
    timeout: std::time::Duration,
    what: &str,
) -> Result<Output> {
    use std::io::{Read, Seek};
    let io = |e: std::io::Error| EngineError::Git(format!("{what}: {e}"));
    let mut stdout = tempfile::tempfile().map_err(io)?;
    let mut stderr = tempfile::tempfile().map_err(io)?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().map_err(io)?)
        .stderr(stderr.try_clone().map_err(io)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(io)?;
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io)? {
            break status;
        }
        if start.elapsed() >= timeout {
            #[cfg(unix)]
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = child.kill();
            let _ = child.wait();
            return Err(EngineError::Git(format!(
                "{what} timed out after {} seconds",
                timeout.as_secs()
            )));
        }
        pause(start);
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout
        .rewind()
        .and_then(|_| stdout.read_to_end(&mut out))
        .map_err(io)?;
    stderr
        .rewind()
        .and_then(|_| stderr.read_to_end(&mut err))
        .map_err(io)?;
    Ok(std::process::Output {
        status,
        stdout: out,
        stderr: err,
    })
}

/// Wait a moment before looking again whether a process that started at `start`
/// has ended. Most local Git commands take a few milliseconds, and one
/// operation runs many of them.
pub(super) fn pause(start: Instant) {
    let time = start.elapsed() / 8;
    std::thread::sleep(time.clamp(Duration::from_micros(200), Duration::from_millis(10)));
}
