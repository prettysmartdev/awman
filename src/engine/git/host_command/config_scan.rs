//! Which configured settings name a program, and how a command overrides them.
//!
//! Git has no switch that turns every content driver off, so each driver is
//! overridden by name. The names are read from every configuration file the
//! command could read, including files that apply only in a linked worktree.
use super::super::transport::TransportGuard;
use crate::data::config::env::EnvSnapshot;
use crate::engine::error::EngineError;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, EngineError>;

/// The oldest host Git whose settings can be overridden through the
/// environment, which a name Git's `-c` option cannot spell needs.
const MINIMUM_GIT: &str = "2.31";

/// Returned by [`scan`] only by a Git that reads `GIT_CONFIG_COUNT`.
const MARKER: &str = "awman.settingsapplied";

/// Settings that name a program, make a repository a partial clone, or add
/// configuration files.
/// Git prints section and variable names in lower case.
const PATTERN: &str = "^(filter\\..*\\.(clean|smudge|process)|diff\\..*\\.(command|textconv)|merge\\..*\\.driver|hook\\..*\\.(command|event)|core\\.(sshcommand|gitproxy|askpass)|credential\\.(.*\\.)?helper|remote\\..*\\.(vcs|uploadpack|receivepack|promisor)|include\\.path|includeif\\..*\\.path|extensions\\.(worktreeconfig|partialclone)|awman\\.settingsapplied)$";

/// Conditional files followed for one command. A repository that names more
/// is refused, not partly read.
const MAX_FILES: usize = 64;

/// One setting awman overrides for one command.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Pin {
    key: Vec<u8>,
    value: &'static str,
}

/// The overrides one command needs.
#[derive(Debug, Default)]
pub(super) struct Pins {
    pins: BTreeSet<Pin>,
    /// `core.gitProxy` uses its first match, so only the environment
    /// variable outranks a repository's value.
    no_git_proxy: bool,
    /// The repository is a partial clone, so a local command could fetch a
    /// missing object from another repository on this machine.
    no_local_fetch: bool,
    includes_files: bool,
}

impl Pins {
    fn pin(&mut self, key: impl Into<Vec<u8>>, value: &'static str) {
        self.pins.insert(Pin {
            key: key.into(),
            value,
        });
    }

    /// Whether the repository's configuration names other files.
    pub(super) fn includes_files(&self) -> bool {
        self.includes_files
    }

    fn add(&mut self, entry: &Entry) {
        let key = &entry.key;
        let includes = key.starts_with(b"include.") || key.starts_with(b"includeif.");
        self.includes_files |= entry.from_repository && includes;
        let Some((section, name, variable)) = split_key(key) else {
            return;
        };
        match section {
            b"filter" => {
                self.pin(key.clone(), "");
                self.pin(join_key(section, name, b"required"), "false");
            }
            b"diff" => self.pin(key.clone(), ""),
            b"merge" => self.pin(key.clone(), "false"),
            b"hook" => self.pin(join_key(section, name, b"enabled"), "false"),
            // Only a fetch reads the settings below. A local command starts
            // one when a partial clone lacks an object and Git does not know
            // GIT_NO_LAZY_FETCH. The user's own values stay in force.
            _ if !entry.from_repository => {}
            b"core" if variable == b"sshcommand" => {
                self.pin(key.clone(), "ssh -o BatchMode=yes");
            }
            b"core" if variable == b"askpass" => self.pin(key.clone(), ""),
            b"core" if variable == b"gitproxy" => self.no_git_proxy = true,
            b"credential" => self.pin("credential.helper", ""),
            b"remote" if variable == b"vcs" => self.pin(key.clone(), ""),
            // The first configured value wins, so it cannot be overridden.
            // It names a local program only for a remote on this machine.
            b"remote" if variable != b"promisor" => self.pin("protocol.file.allow", "never"),
            b"remote" => self.no_local_fetch = true,
            b"extensions" if variable == b"partialclone" => self.no_local_fetch = true,
            _ => {}
        }
    }

    /// For a command that contacts a remote on purpose. The remote of a partial
    /// clone can be on this machine.
    pub(super) fn allow_local_fetch(&mut self) {
        self.no_local_fetch = false;
    }

    pub(super) fn apply(&self, command: &mut Command) -> Result<()> {
        if self.no_git_proxy {
            command.env("GIT_PROXY_COMMAND", "");
        }
        if self.no_local_fetch {
            command.args(["-c", "protocol.file.allow=never"]);
        }
        for Pin { key, value } in &self.pins {
            match std::str::from_utf8(key) {
                Ok(key) if !key.contains('=') => {
                    command.arg("-c").arg(format!("{key}={value}"));
                }
                // `-c` ends the key at its first `=`. This option ends it at
                // the last one and takes the value from the environment.
                _ => {
                    let (variable, text) = match *value {
                        "" => ("AWMAN_GIT_SETTING_EMPTY", ""),
                        _ => ("AWMAN_GIT_SETTING_FALSE", "false"),
                    };
                    let mut argument = OsString::from("--config-env=");
                    argument.push(os_string(key)?);
                    argument.push("=");
                    argument.push(variable);
                    command.arg(argument).env(variable, text);
                }
            }
        }
        Ok(())
    }
}

/// `(section, subsection, variable)`. A subsection may hold any byte but a
/// newline; the other two never contain a dot.
pub(super) fn split_key(key: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let first = key.iter().position(|b| *b == b'.')?;
    let last = key.iter().rposition(|b| *b == b'.')?;
    let name = if last > first {
        &key[first + 1..last]
    } else {
        &[]
    };
    Some((&key[..first], name, &key[last + 1..]))
}

fn join_key(section: &[u8], name: &[u8], variable: &[u8]) -> Vec<u8> {
    [section, name, variable].join(&b'.')
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes.to_vec()))
}

/// Windows passes arguments as UTF-16, which cannot carry other bytes.
#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> Result<OsString> {
    String::from_utf8(bytes.to_vec())
        .map(OsString::from)
        .map_err(|_| {
            EngineError::Git(format!(
                "Git configuration uses the name `{}`, which is not UTF-8 and cannot be overridden on this platform; rename it and retry",
                String::from_utf8_lossy(bytes)
            ))
        })
}

#[derive(Debug, Clone)]
struct Entry {
    from_repository: bool,
    /// The file that holds the setting, when it is one.
    file: Option<PathBuf>,
    key: Vec<u8>,
    value: Vec<u8>,
}

/// Read every setting [`Pins`] has to override for a Git command in `cwd`.
/// `view` is the environment the command itself will use. `git config` only
/// reads settings; it does not run their values.
pub(super) fn scan(
    snapshot: &EnvSnapshot,
    cwd: &Path,
    guard: &TransportGuard,
    view: &[(&str, OsString)],
) -> Result<Pins> {
    let mut probe = crate::engine::host_cli::command(snapshot, "git");
    probe.args([
        "config",
        "--null",
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        PATTERN,
    ]);
    read_only(&mut probe, cwd);
    probe.envs(view.iter().map(|(key, value)| (key, value)));
    add_marker(snapshot, &mut probe);
    let output = guard.output(&mut probe)?;
    let entries = match output.status.code() {
        Some(0) => entries(&output.stdout, true),
        // 1: no match, so not even the marker. 129: an unknown option.
        Some(1 | 129) => Vec::new(),
        _ => return Err(unreadable(&output)),
    };
    if !entries.iter().any(|e| e.key == MARKER.as_bytes()) {
        return Err(too_old(snapshot, guard));
    }

    let mut pins = Pins::default();
    let mut files = Files::new(snapshot, cwd, guard);
    for entry in &entries {
        pins.add(entry);
        // The probe reads the configuration that applies in `cwd`. A command
        // such as `worktree add` also reads what applies in a linked
        // worktree, so follow every condition the repository names.
        //
        // A view's overrides serve several commands. The branch can change
        // between them, so a condition of the user's own
        // configuration on the branch is followed as well.
        let on_branch = !view.is_empty() && entry.key.starts_with(b"includeif.onbranch:");
        if entry.from_repository || on_branch {
            files.follow(entry)?;
            if entry.key == b"extensions.worktreeconfig" {
                files.follow_worktree_configs()?;
            }
        }
    }
    for entry in files.read()? {
        pins.add(&entry);
    }
    Ok(pins)
}

/// Every setting that applies in `cwd`, as `git config --null --show-scope
/// --list` prints it.
#[cfg(unix)]
pub(super) fn list(snapshot: &EnvSnapshot, cwd: &Path, guard: &TransportGuard) -> Result<Vec<u8>> {
    let mut query = crate::engine::host_cli::command(snapshot, "git");
    query.args(["config", "--null", "--show-scope", "--list"]);
    read_only(&mut query, cwd);
    add_marker(snapshot, &mut query);
    let output = guard.output(&mut query)?;
    let marker = [MARKER.as_bytes(), b"\n1"].concat();
    match output.status.code() {
        Some(0) if output.stdout.split(|b| *b == 0).any(|f| f == marker) => Ok(output.stdout),
        Some(0 | 1 | 129) => Err(too_old(snapshot, guard)),
        _ => Err(unreadable(&output)),
    }
}

/// The environment shared by every query of Git's configuration.
pub(super) fn read_only(command: &mut Command, cwd: &Path) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .current_dir(cwd);
}

/// Add [`MARKER`] after the settings the user's environment already carries.
/// A count Git cannot parse is left alone: Git reports it.
fn add_marker(snapshot: &EnvSnapshot, probe: &mut Command) {
    let count = match snapshot.get_os("GIT_CONFIG_COUNT") {
        None => 0,
        Some(count) if count.is_empty() => 0,
        Some(count) => match count.to_str().and_then(|c| c.parse::<u32>().ok()) {
            Some(count) => count,
            None => return,
        },
    };
    probe
        .env("GIT_CONFIG_COUNT", (count + 1).to_string())
        .env(format!("GIT_CONFIG_KEY_{count}"), MARKER)
        .env(format!("GIT_CONFIG_VALUE_{count}"), "1");
}

fn too_old(snapshot: &EnvSnapshot, guard: &TransportGuard) -> EngineError {
    let mut version = crate::engine::host_cli::command(snapshot, "git");
    version.arg("--version").env("LC_ALL", "C");
    let found = match guard.output(&mut version) {
        Ok(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
        Err(error) => return error,
    };
    EngineError::Git(format!(
        "awman needs Git {MINIMUM_GIT} or newer on the host, because older versions ignore settings that awman passes; found `{found}`. Update Git and retry."
    ))
}

fn unreadable(output: &std::process::Output) -> EngineError {
    EngineError::Git(format!(
        "cannot read Git content driver configuration ({}); repair the Git configuration and retry: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// Parse `git config --null [--show-scope] --show-origin --get-regexp`.
fn entries(stdout: &[u8], scoped: bool) -> Vec<Entry> {
    let mut fields = stdout.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    loop {
        let from_repository = if scoped {
            match fields.next() {
                Some(scope) if !scope.is_empty() => {
                    !matches!(scope, b"global" | b"system" | b"command")
                }
                _ => break,
            }
        } else {
            true
        };
        let (Some(origin), Some(setting)) = (fields.next(), fields.next()) else {
            break;
        };
        // A setting without a value has no newline after its key.
        let (key, value) = match setting.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&setting[..end], &setting[end + 1..]),
            None => (setting, &[][..]),
        };
        entries.push(Entry {
            from_repository,
            file: origin
                .strip_prefix(b"file:")
                .and_then(|path| os_string(path).ok())
                .map(PathBuf::from),
            key: key.to_vec(),
            value: value.to_vec(),
        });
    }
    entries
}

/// Configuration files that a condition in the repository's configuration
/// names, whether or not the condition holds now.
struct Files<'a> {
    snapshot: &'a EnvSnapshot,
    cwd: &'a Path,
    guard: &'a TransportGuard,
    queue: VecDeque<PathBuf>,
    seen: HashSet<PathBuf>,
    top: Option<PathBuf>,
    common: Option<PathBuf>,
}

impl<'a> Files<'a> {
    fn new(snapshot: &'a EnvSnapshot, cwd: &'a Path, guard: &'a TransportGuard) -> Self {
        Self {
            snapshot,
            cwd,
            guard,
            queue: VecDeque::new(),
            seen: HashSet::new(),
            top: None,
            common: None,
        }
    }

    fn add(&mut self, path: PathBuf) -> Result<()> {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            // A pipe or device could answer Git differently on each read.
            Ok(meta) if !meta.is_dir() => {
                return Err(EngineError::Git(format!(
                    "the Git configuration includes {}, which is not a regular file; remove the include and retry",
                    path.display()
                )));
            }
            // Git skips a file that does not exist.
            _ => return Ok(()),
        }
        if self.seen.insert(path.clone()) {
            if self.seen.len() > MAX_FILES {
                return Err(EngineError::Git(format!(
                    "the Git configuration includes more than {MAX_FILES} conditional files; remove some and retry"
                )));
            }
            self.queue.push_back(path);
        }
        Ok(())
    }

    /// Queue the file an `include` or `includeIf` entry names.
    fn follow(&mut self, entry: &Entry) -> Result<()> {
        let conditional = entry.key.starts_with(b"includeif.");
        if !conditional && entry.key != b"include.path" {
            return Ok(());
        }
        let Some(origin) = entry.file.clone() else {
            return Ok(());
        };
        let value = PathBuf::from(os_string(&entry.value)?);
        let text = value.as_os_str().as_encoded_bytes();
        if text.starts_with(b"~") {
            let home = self
                .snapshot
                .get_os("HOME")
                .map(PathBuf::from)
                .or_else(|| self.snapshot.home_dir().map(PathBuf::from));
            return match (home, value.strip_prefix("~")) {
                (Some(home), Ok(rest)) => self.add(home.join(rest)),
                _ => Err(EngineError::Git(format!(
                    "the Git configuration includes `{}`, whose home directory awman cannot resolve; use an absolute path and retry",
                    value.display()
                ))),
            };
        }
        if value.is_absolute() {
            return self.add(value);
        }
        // `git worktree add` copies config.worktree into the new worktree's
        // directory, where a relative path starts from another place.
        if origin
            .file_name()
            .is_some_and(|name| name == "config.worktree")
        {
            let mut parts = value
                .components()
                .filter(|part| !matches!(part, std::path::Component::CurDir));
            if parts.next() == Some(std::path::Component::ParentDir) {
                let rest: PathBuf = parts.collect();
                let copied = self.common_dir()?.join("worktrees").join(rest);
                self.add(copied)?;
            }
        }
        let origin = if origin.is_absolute() {
            origin
        } else {
            self.top_dir()?.join(origin)
        };
        match origin.parent() {
            Some(dir) => self.add(dir.join(value)),
            None => Ok(()),
        }
    }

    /// Queue the per-worktree configuration of every worktree.
    fn follow_worktree_configs(&mut self) -> Result<()> {
        let common = self.common_dir()?;
        self.add(common.join("config.worktree"))?;
        let Ok(worktrees) = std::fs::read_dir(common.join("worktrees")) else {
            return Ok(());
        };
        for worktree in worktrees.flatten() {
            self.add(worktree.path().join("config.worktree"))?;
        }
        Ok(())
    }

    /// Every setting of interest in the queued files and in the files those
    /// name in turn.
    fn read(mut self) -> Result<Vec<Entry>> {
        let mut found = Vec::new();
        while let Some(path) = self.queue.pop_front() {
            let mut probe = crate::engine::host_cli::command(self.snapshot, "git");
            probe.args(["config", "--null", "--show-origin", "--includes", "--file"]);
            probe.arg(&path).args(["--get-regexp", PATTERN]);
            read_only(&mut probe, self.cwd);
            let output = self.guard.output(&mut probe)?;
            if !matches!(output.status.code(), Some(0 | 1)) {
                return Err(unreadable(&output));
            }
            for entry in entries(&output.stdout, false) {
                // The user's environment settings are not part of this file.
                if entry.file.is_some() {
                    self.follow(&entry)?;
                    found.push(entry);
                }
            }
        }
        Ok(found)
    }

    /// Where Git starts when it prints a relative configuration path.
    fn top_dir(&mut self) -> Result<PathBuf> {
        if self.top.is_none() {
            let up = self.rev_parse("--show-cdup")?;
            self.top = Some(self.cwd.join(up));
        }
        Ok(self.top.clone().expect("set above"))
    }

    fn common_dir(&mut self) -> Result<PathBuf> {
        if self.common.is_none() {
            let common = self.rev_parse("--git-common-dir")?;
            self.common = Some(self.cwd.join(common));
        }
        Ok(self.common.clone().expect("set above"))
    }

    fn rev_parse(&self, what: &str) -> Result<PathBuf> {
        let mut query = crate::engine::host_cli::command(self.snapshot, "git");
        query.args(["rev-parse", what]);
        read_only(&mut query, self.cwd);
        let output = self.guard.output(&mut query)?;
        if !output.status.success() {
            return Err(unreadable(&output));
        }
        let line = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        Ok(PathBuf::from(os_string(line)?))
    }
}
