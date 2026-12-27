//! `engine::git` — `GitEngine`. Consolidates every git operation awman performs.
//!
//! Provides one typed object for git operations. Its methods are the public
//! surface. It implements Layer 0's
//! `GitRootResolver` trait so `Session::open` can use it.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::data::error::DataError;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::GitRootResolver;
use crate::engine::error::{EngineError, MergeFailedDetail};

pub mod auth_classify;
pub mod checkout_allocation;
mod command_result;
pub mod credential_socket;
mod file_list;
pub mod frontend;
mod host_command;
mod index_times;
pub mod lease_transport;
mod live_commit;
mod merge;
mod merge_config;
mod nested;
mod nested_head;
mod orphans;
mod protected_layout;
pub mod pull_request;
pub mod push_publish;
pub mod push_retry;
pub mod remote_push;
mod session_worktree;
pub mod snapshot;
pub mod snapshot_methods;
mod snapshot_record;
mod snapshot_submodule;
pub mod teardown;
pub mod transport;

pub use checkout_allocation::{
    BranchMode, CheckoutCreateError, CheckoutNameProbe, CreatedCheckout, NameConflict,
    ALLOCATION_RACE_RETRIES,
};
use file_list::nul_separated;
pub use frontend::{GitCommand, GitFrontend};
use host_command::PrivateIndex;
use live_commit::{Commit, CommitResult, LogSink};
use merge::{FastForward, Merge, Merged, Squashed};
pub use merge::{StagedAs, UnmergedSides};
pub use nested::NestedRepositories;
use nested::IGNORE_NESTED_EDITS;
pub use protected_layout::plan_layout;
pub use session_worktree::{FetchLocalOutcome, WorktreeChanges, WorktreeEntry, WorktreeUpdate};
pub use teardown::{DirectoryOutcome, TeardownMode, WorktreeTeardown};

fn path_from_git_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
    }
}

/// Run a git command, reporting it to the frontend and streaming its output.
fn run_git_logged(
    snapshot: &crate::data::config::env::EnvSnapshot,
    args: &[&str],
    cwd: &Path,
    sink: &mut dyn GitFrontend,
) -> Result<std::process::Output, EngineError> {
    let command = |snapshot: &_, cwd: &_| host_command::command(snapshot, cwd);
    run_git_logged_as(command, snapshot, args, cwd, sink)
}

/// Run a read-only Git query through the normal frontend path, with optional
/// index refresh locks disabled. Used before and after a merge, where a large
/// checkout may take its time. Intentional mutations keep using
/// [`run_git_logged`] and therefore retain Git's normal locking behavior.
fn run_git_logged_observation(
    snapshot: &crate::data::config::env::EnvSnapshot,
    args: &[&str],
    cwd: &Path,
    sink: &mut dyn GitFrontend,
) -> Result<std::process::Output, EngineError> {
    sink.command_started(&GitCommand::new(args));
    let output = PrivateIndex::open(snapshot, cwd)?.output_within(args, live_commit::TIMEOUT)?;
    log_git_output(&output, sink);
    Ok(output)
}

/// [`run_git_logged`] for a command that contacts a remote, with extra
/// environment variables for the child.
fn run_git_logged_env(
    snapshot: &crate::data::config::env::EnvSnapshot,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    sink: &mut dyn GitFrontend,
) -> Result<std::process::Output, EngineError> {
    let command = |snapshot: &_, cwd: &_| {
        let mut command = remote_command(snapshot, cwd)?;
        command.envs(env.iter().copied());
        Ok(command)
    };
    run_git_logged_as(command, snapshot, args, cwd, sink)
}

fn remote_command(
    snapshot: &crate::data::config::env::EnvSnapshot,
    cwd: &Path,
) -> Result<std::process::Command, EngineError> {
    let guard = transport::TransportGuard::new(Default::default());
    host_command::remote_command(snapshot, cwd, &guard)
}

fn run_git_logged_as(
    build: impl FnOnce(
        &crate::data::config::env::EnvSnapshot,
        &Path,
    ) -> Result<std::process::Command, EngineError>,
    snapshot: &crate::data::config::env::EnvSnapshot,
    args: &[&str],
    cwd: &Path,
    sink: &mut dyn GitFrontend,
) -> Result<std::process::Output, EngineError> {
    let command = GitCommand::new(args);
    let cmd_str = command.display();
    // The engine reports the fact; the frontend draws it. The default impl
    // writes the same `$ git …` line this function used to compose itself
    // (F-45), so nothing changes for a frontend that has not opted in.
    sink.command_started(&command);
    let output = build(snapshot, cwd)?
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| EngineError::Git(format!("invoke `{cmd_str}`: {e}")))?;
    log_git_output(&output, sink);
    Ok(output)
}

/// [`run_git_logged`] for a command that can wait on the network forever (a
/// clone from an origin that accepts but never answers): the git process
/// group is killed as soon as `cancel` fires. Output goes to files rather
/// than pipes so a descendant holding them open cannot hang the wait.
fn run_git_logged_cancellable(
    snapshot: &crate::data::config::env::EnvSnapshot,
    args: &[&str],
    cwd: &Path,
    sink: &mut dyn GitFrontend,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<std::process::Output, EngineError> {
    use std::io::{Read, Seek};
    let command = GitCommand::new(args);
    let cmd_str = command.display();
    sink.command_started(&command);
    let io = |e: std::io::Error| EngineError::Git(format!("invoke `{cmd_str}`: {e}"));
    let mut stdout = tempfile::tempfile().map_err(io)?;
    let mut stderr = tempfile::tempfile().map_err(io)?;
    let mut git = host_command::remote_command(
        snapshot,
        cwd,
        &transport::TransportGuard::new(cancel.clone()),
    )?;
    git.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().map_err(io)?)
        .stderr(stderr.try_clone().map_err(io)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        git.process_group(0);
    }
    let mut child = git.spawn().map_err(io)?;
    let status = loop {
        if cancel.is_cancelled() {
            #[cfg(unix)]
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = child.kill();
            let _ = child.wait();
            return Err(EngineError::Git(format!("`{cmd_str}` cancelled")));
        }
        match child.try_wait().map_err(io)? {
            Some(status) => break status,
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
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
    let output = std::process::Output {
        status,
        stdout: out,
        stderr: err,
    };
    log_git_output(&output, sink);
    Ok(output)
}

/// Stream a finished git command's non-blank output lines through `sink`:
/// `Info` on success, `Warning` on failure.
fn log_git_output(output: &std::process::Output, sink: &mut dyn GitFrontend) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for line in stdout.lines().chain(stderr.lines()) {
        if !line.trim().is_empty() {
            sink.write_message(UserMessage {
                level: if output.status.success() {
                    MessageLevel::Info
                } else {
                    MessageLevel::Warning
                },
                text: line.to_string(),
            });
        }
    }
}

/// Host-side committer identity awman uses in a clone it owns (WI 0133).
pub const FALLBACK_COMMIT_NAME: &str = "awman";
pub const FALLBACK_COMMIT_EMAIL: &str = "awman@localhost";

/// The identity a host-side commit in a clone will be recorded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
    /// `true` when at least one of the two came from awman's fallback rather than
    /// git's own config resolution for the clone.
    pub fallback: bool,
    /// Extra `git` arguments to put *before* the subcommand: `-c user.name=…` and/or
    /// `-c user.email=…` for exactly the keys the clone could not resolve. Empty when
    /// both resolve.
    pub overrides: Vec<String>,
}

impl CommitIdentity {
    /// One line for the setup log / status stream.
    pub fn describe(&self) -> String {
        if self.fallback {
            format!(
                "committing as {} <{}> (no git identity in the clone)",
                self.name, self.email
            )
        } else {
            format!("committing as {} <{}> (git config)", self.name, self.email)
        }
    }
}

/// Result of [`GitEngine::merge_ref_logged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeRefOutcome {
    Merged { sha: String },
    AlreadyUpToDate,
}

/// Result of [`GitEngine::commit_all_with_identity_logged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitAllOutcome {
    Committed { sha: String },
    NothingToCommit,
}

/// The commit message a squash merge of `branch` is recorded with.
pub fn squash_commit_message(branch: &str) -> String {
    format!("Implement {branch}")
}

/// `EngineError::MergeFailed` for a merge command (`args`, after `git`) that
/// exited non-zero with `output` after the merge was in the checkout.
fn merge_failed(
    branch: &str,
    worktree_path: &Path,
    git_root: &Path,
    args: &[&str],
    output: &std::process::Output,
) -> EngineError {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A signal-terminated git has no exit code; report it as a failure.
    let exit_code = output.status.code().unwrap_or(1);
    let output = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    merge_failed_with(
        branch,
        worktree_path,
        git_root,
        args,
        exit_code,
        output,
        true,
    )
}

fn merge_failed_with(
    branch: &str,
    worktree_path: &Path,
    git_root: &Path,
    args: &[&str],
    exit_code: i32,
    output: String,
    started: bool,
) -> EngineError {
    EngineError::MergeFailed(Box::new(MergeFailedDetail {
        branch: branch.to_string(),
        worktree_path: worktree_path.to_path_buf(),
        git_root: git_root.to_path_buf(),
        // Quoted where needed so it can be pasted into a shell: the plain
        // merge's `-m "Merge <branch>"` contains a space.
        command: std::iter::once("git".to_string())
            .chain(args.iter().map(|a| {
                if a.contains(char::is_whitespace) {
                    format!("\"{a}\"")
                } else {
                    a.to_string()
                }
            }))
            .collect::<Vec<_>>()
            .join(" "),
        exit_code,
        output,
        started,
    }))
}

/// How a sparse clone ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseCloneOutcome {
    /// Shallow, blob-less clone with only the requested subdirectory checked out.
    Sparse,
    /// git is older than 2.25; a plain `--depth 1` clone was made instead.
    FellBackToShallow,
}

/// Warning shown when a sparse clone falls back to a plain shallow clone.
pub const SPARSE_FALLBACK_WARNING: &str = "this git does not support sparse checkout (git 2.25 or newer is required); fell back to a plain shallow clone, which downloads more data";

/// Whether a clone failure's stderr indicates git lacks `--sparse` / `sparse-checkout`.
fn is_sparse_unsupported(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("sparse-checkout")
        || lower.contains("unknown option")
        || lower.contains("--sparse")
        || lower.contains("not a git command")
}

/// Parsed `git --version` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
}

/// How a file changed relative to `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitFileChangeType {
    Added,
    Modified,
    Deleted,
}

/// A single changed file with its per-file line counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileEntry {
    pub path: String,
    pub change: GitFileChangeType,
    pub added: u32,
    pub removed: u32,
    /// `git diff --numstat` reports `-\t-\tpath` for binary files. We surface
    /// these as `+0 -0` with a `(binary)` suffix rather than dropping them.
    pub binary: bool,
}

/// The full diff snapshot returned by [`GitEngine::diff_summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDiffSummary {
    pub branch: Option<String>,
    pub files: Vec<GitFileEntry>,
    pub added: u32,
    pub removed: u32,
}

/// One parsed `git diff --numstat` row. `added`/`removed` are `None` for
/// binary files (git prints `-` in those columns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumstatEntry {
    pub path: String,
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct GitEngine {
    env: crate::data::config::env::EnvSnapshot,
    snapshot_methods: snapshot_methods::SnapshotMethods,
}
impl Default for GitEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// The committer identity git resolves for a given directory. Either field is
/// `None` when git cannot resolve it at any level (repo, global, system).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitIdentity {
    pub name: Option<String>,
    pub email: Option<String>,
}

impl GitIdentity {
    /// The `user.*` keys that are not set, in the order a message should list
    /// them. Empty when the identity is complete.
    pub fn missing_keys(&self) -> Vec<&'static str> {
        [
            self.name.is_none().then_some("user.name"),
            self.email.is_none().then_some("user.email"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Whether git has everything it needs to create a commit here.
    pub fn is_complete(&self) -> bool {
        self.name.is_some() && self.email.is_some()
    }
}

/// Runs one git argv in a working directory (the sparse-clone seam).
type GitRunner<'a> = dyn FnMut(&[&str], &Path) -> Result<std::process::Output, EngineError> + 'a;

impl GitEngine {
    pub fn new() -> Self {
        Self::with_env(crate::engine::host_cli::process_env())
    }
    pub fn with_env(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self {
            env,
            snapshot_methods: Default::default(),
        }
    }
    /// Other methods than the built-in one, from whoever hosts this engine.
    pub fn with_snapshot_methods(self, methods: snapshot_methods::SnapshotMethods) -> Self {
        Self {
            snapshot_methods: methods,
            ..self
        }
    }
    pub fn snapshot_methods(&self) -> &snapshot_methods::SnapshotMethods {
        &self.snapshot_methods
    }
    pub fn env(&self) -> &crate::data::config::env::EnvSnapshot {
        &self.env
    }

    /// Verify `git` is installed and version >= 2.5 (worktree support).
    pub fn version_check(&self) -> Result<GitVersion, EngineError> {
        let output = crate::engine::host_cli::command(&self.env, "git")
            .args(["--version"])
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git --version`: {e}")))?;
        let s = String::from_utf8_lossy(&output.stdout);
        let ver_str = s.trim().strip_prefix("git version ").ok_or_else(|| {
            EngineError::Git(format!("could not parse git version from: {}", s.trim()))
        })?;
        let parts: Vec<&str> = ver_str.split('.').collect();
        let major = parts
            .first()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| EngineError::Git(format!("malformed git version: {ver_str}")))?;
        let minor = parts
            .get(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if major > 2 || (major == 2 && minor >= 5) {
            Ok(GitVersion { major, minor })
        } else {
            Err(EngineError::Git(format!(
                "git >= 2.5 is required for --worktree support (found {ver_str})"
            )))
        }
    }

    /// Resolve the git root for the given working directory via `git rev-parse
    /// --show-toplevel`.
    pub fn resolve_root(&self, working_dir: &Path) -> Result<PathBuf, EngineError> {
        let output = host_command::discovery_command(&self.env, working_dir)?
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(working_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git rev-parse`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.starts_with("fatal: not a git repository") {
                return Err(EngineError::Data(DataError::GitRootNotFound {
                    working_dir: working_dir.to_path_buf(),
                }));
            }
            return Err(EngineError::Git(format!(
                "git root discovery failed: {}",
                stderr.trim()
            )));
        }
        let s = String::from_utf8_lossy(&output.stdout);
        Ok(PathBuf::from(s.trim()))
    }

    /// Returns whether the worktree at `path` has zero uncommitted changes.
    /// Edits inside a submodule do not count; see [`Self::nested_repositories`].
    pub fn is_clean(&self, path: &Path) -> Result<bool, EngineError> {
        Ok(self.uncommitted_files(path)?.is_empty())
    }

    /// Fingerprint HEAD and file bytes, including dirty/untracked paths. Status
    /// letters alone miss rewrites of already-dirty files and clean commits.
    pub fn checkout_fingerprint(&self, root: &Path) -> Result<Vec<u8>, EngineError> {
        use sha2::{Digest, Sha256};
        fn hash_path(hash: &mut Sha256, path: &Path) -> Result<(), EngineError> {
            let io = |e: std::io::Error| EngineError::Git(e.to_string());
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    hash.update(b"symlink");
                    hash.update(
                        std::fs::read_link(path)
                            .map_err(io)?
                            .as_os_str()
                            .as_encoded_bytes(),
                    );
                }
                Ok(meta) if meta.is_file() => {
                    hash.update(b"file");
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        hash.update((meta.permissions().mode() & 0o111).to_le_bytes());
                    }
                    hash.update(meta.len().to_le_bytes());
                    hash.update(std::fs::read(path).map_err(io)?);
                }
                Ok(meta) if meta.is_dir() => {
                    // A tracked directory is a submodule. Its dirty contents
                    // must remain guarded, including an already-dirty submodule.
                    hash.update(b"directory");
                    let mut entries = std::fs::read_dir(path)
                        .map_err(io)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(io)?;
                    entries.sort_by_key(|entry| entry.file_name());
                    for entry in entries {
                        if entry.file_name() != ".git" {
                            hash.update(entry.file_name().as_encoded_bytes());
                            hash_path(hash, &entry.path())?;
                        }
                    }
                }
                Ok(_) => {
                    return Err(EngineError::Git(
                        "unsupported file in leader mutation guard".into(),
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => hash.update(b"missing"),
                Err(e) => return Err(io(e)),
            }
            Ok(())
        }
        let output = host_command::bounded_output(
            host_command::command(&self.env, root)?.args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ]),
            host_command::CONTENT_TIMEOUT,
            "`git ls-files`",
        )?;
        if !output.status.success() {
            return Err(EngineError::Git(
                String::from_utf8_lossy(&output.stderr).into(),
            ));
        }
        let mut hash = Sha256::new();
        hash.update(self.head_sha(root)?);
        let mut paths: Vec<&[u8]> = nul_separated(&output.stdout).collect();
        paths.sort_unstable();
        paths.dedup();
        for path in paths {
            let name = std::str::from_utf8(path).map_err(|e| EngineError::Git(e.to_string()))?;
            hash.update(path.len().to_le_bytes());
            hash.update(path);
            hash_path(&mut hash, &root.join(name))?;
        }
        Ok(hash.finalize().to_vec())
    }

    /// `git status --porcelain` lines (one per uncommitted file). A submodule
    /// is listed when it is at another commit, not for edits inside it.
    pub fn uncommitted_files(&self, path: &Path) -> Result<Vec<String>, EngineError> {
        let args = ["status", "--porcelain", IGNORE_NESTED_EDITS];
        let output = PrivateIndex::open(&self.env, path)?.output(&args)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git status failed: {}",
                stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect())
    }

    /// Which of `paths` (`/`-separated, relative to the repository root
    /// `root`) are untracked or differ from HEAD — what a commit would
    /// pick up. Ignored files are not reported.
    pub fn uncommitted_paths(
        &self,
        root: &Path,
        paths: &[String],
    ) -> Result<std::collections::HashSet<String>, EngineError> {
        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            IGNORE_NESTED_EDITS,
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let stdout = query(&PrivateIndex::open(&self.env, root)?, &args)?;
        let mut out = std::collections::HashSet::new();
        let mut records = stdout.split('\0');
        while let Some(record) = records.next() {
            if record.len() < 4 {
                continue;
            }
            // `XY PATH`; a rename or copy is followed by its source record.
            if matches!(record.as_bytes()[0], b'R' | b'C') {
                records.next();
            }
            out.insert(record[3..].to_string());
        }
        Ok(out)
    }

    /// Return the branch, changed files, and line counts for `root`.
    ///
    /// Porcelain status remains the source of truth for the file set, while
    /// numstat supplies tracked-file counts. Untracked files are counted from
    /// the working tree, and a repository without commits reports every
    /// status entry as Added with zero counts, matching the sidebar's former
    /// behavior exactly.
    pub fn diff_summary(&self, root: &Path) -> Result<GitDiffSummary, EngineError> {
        // One configuration and index for every query below.
        let private = PrivateIndex::open(&self.env, root)?;
        let porcelain_out = query(&private, &["status", "--porcelain", IGNORE_NESTED_EDITS])?;
        let porcelain = parse_porcelain_status(&porcelain_out);

        // Empty output means detached HEAD; surface it as None so callers can
        // choose their own presentation fallback.
        let branch = query(&private, &["branch", "--show-current"])
            .ok()
            .map(|out| out.trim().to_string())
            .filter(|name| !name.is_empty());

        // Without a line above, nothing differs from HEAD either.
        if porcelain.is_empty() {
            let mut summary = build_summary(&[], &[], &HashMap::new());
            summary.branch = branch;
            return Ok(summary);
        }

        // numstat fails when there are no commits (no HEAD). Fall back to an
        // empty list + "no commits" flag so we still render the file set.
        let (numstat, has_commits) = match query(
            &private,
            &["diff", IGNORE_NESTED_EDITS, "--numstat", "HEAD"],
        ) {
            Ok(out) => (parse_numstat(&out), true),
            Err(numstat_error) => {
                if query(&private, &["rev-parse", "--verify", "HEAD"]).is_ok() {
                    return Err(numstat_error);
                }
                (Vec::new(), false)
            }
        };

        // No-commits fallback: treat every file as Added with 0 line counts.
        if !has_commits {
            let porcelain: Vec<(String, GitFileChangeType)> = porcelain
                .into_iter()
                .map(|(path, _)| (path, GitFileChangeType::Added))
                .collect();
            let mut summary = build_summary(&porcelain, &[], &HashMap::new());
            summary.branch = branch;
            return Ok(summary);
        }

        // Count lines for untracked files (`??`) not covered by numstat.
        let mut untracked_lines = HashMap::new();
        for (path, change) in &porcelain {
            if *change == GitFileChangeType::Added && !numstat.iter().any(|n| &n.path == path) {
                let count = match repo_relative_file_path(root, path) {
                    Some(file_path) => count_file_lines(&file_path),
                    None => 0,
                };
                untracked_lines.insert(path.clone(), count);
            }
        }

        let mut summary = build_summary(&porcelain, &numstat, &untracked_lines);
        summary.branch = branch;
        Ok(summary)
    }

    /// Paths of every worktree of `git_root` (including the main checkout,
    /// always first), parsed from `git worktree list --porcelain -z`. Stale
    /// (`prunable`) registrations are left out; see
    /// [`Self::list_worktree_entries`] for the full records.
    pub fn list_worktrees(&self, git_root: &Path) -> Result<Vec<PathBuf>, EngineError> {
        let output = host_command::command(&self.env, git_root)?
            .args(["worktree", "list", "--porcelain", "-z"])
            .current_dir(git_root)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git worktree list`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git worktree list failed: {}",
                stderr.trim()
            )));
        }
        Ok(session_worktree::parse_worktree_entries(&output.stdout)
            .into_iter()
            .filter(|entry| !entry.prunable)
            .map(|entry| entry.path)
            .collect())
    }

    /// Validate both sides of a linked-worktree registration. A stale list
    /// entry alone cannot prove ownership of a replaced directory.
    pub fn validate_worktree_owner(
        &self,
        git_root: &Path,
        worktree: &Path,
    ) -> Result<PathBuf, EngineError> {
        let invalid = || {
            EngineError::Git(format!(
                "worktree does not belong to this repository: {}",
                worktree.display()
            ))
        };
        let common_output = host_command::command(&self.env, git_root)?
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(git_root)
            .output()
            .map_err(|_| invalid())?;
        if !common_output.status.success() {
            return Err(invalid());
        }
        let common =
            PathBuf::from(String::from_utf8_lossy(&common_output.stdout).trim_end_matches('\n'))
                .canonicalize()
                .map_err(|_| invalid())?;
        if !std::fs::symlink_metadata(worktree).is_ok_and(|m| m.is_dir()) {
            return Err(invalid());
        }
        let dot_git = worktree.join(".git");
        if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
            return Err(invalid());
        }
        let pointer = std::fs::read_to_string(&dot_git).map_err(|_| invalid())?;
        let pointer = pointer
            .trim_end_matches('\n')
            .strip_prefix("gitdir: ")
            .ok_or_else(invalid)?;
        let admin = worktree
            .join(pointer)
            .canonicalize()
            .map_err(|_| invalid())?;
        if git_root.join(".git").is_dir()
            && git_root
                .join(".git")
                .canonicalize()
                .map_err(|_| invalid())?
                != common
        {
            return Err(invalid());
        }
        let registrations = common
            .join("worktrees")
            .canonicalize()
            .map_err(|_| invalid())?;
        if registrations != common.join("worktrees")
            || admin.parent() != Some(registrations.as_path())
        {
            return Err(invalid());
        }
        let backlink = std::fs::read(admin.join("gitdir")).map_err(|_| invalid())?;
        if path_from_git_bytes(backlink.strip_suffix(b"\n").unwrap_or(&backlink))
            .canonicalize()
            .map_err(|_| invalid())?
            != dot_git.canonicalize().map_err(|_| invalid())?
        {
            return Err(invalid());
        }
        let commondir = std::fs::read_to_string(admin.join("commondir")).map_err(|_| invalid())?;
        if admin
            .join(commondir.trim())
            .canonicalize()
            .map_err(|_| invalid())?
            != common
        {
            return Err(invalid());
        }
        Ok(common)
    }

    /// Delete the branch before removing its checkout. Detaching HEAD with
    /// update-ref preserves the index and every working file (no checkout,
    /// hooks or filters). Any deletion failure restores the symbolic HEAD.
    pub fn delete_recreated_branch_logged(
        &self,
        git_root: &Path,
        worktree: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let actual = self.try_current_branch(worktree)?;
        if actual.as_deref() != Some(branch) {
            return Err(EngineError::Git(format!(
                "cannot recreate {}: branch '{}' is not checked out here (current branch: {}); check whether it is checked out elsewhere",
                worktree.display(),
                branch,
                actual.as_deref().unwrap_or("detached HEAD"),
            )));
        }
        {
            let out = run_git_logged(
                &self.env,
                &["update-ref", "--no-deref", "HEAD", "HEAD"],
                worktree,
                sink,
            )?;
            if !out.status.success() {
                return Err(EngineError::Git(
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                ));
            }
        }
        if self.try_branch_exists(git_root, branch)? {
            if let Err(error) = self.delete_branch_logged(git_root, branch, sink) {
                {
                    let restore = run_git_logged(
                        &self.env,
                        &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
                        worktree,
                        sink,
                    )?;
                    if !restore.status.success() {
                        return Err(EngineError::Git(format!(
                            "{error}; could not restore original branch; worktree files preserved at {}",
                            worktree.display()
                        )));
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// `git worktree add <path> [-b] <branch>`.
    pub fn create_worktree(
        &self,
        git_root: &Path,
        worktree_path: &Path,
        branch: &str,
    ) -> Result<(), EngineError> {
        std::fs::create_dir_all(worktree_path.parent().unwrap_or(worktree_path))
            .map_err(|e| EngineError::io(worktree_path, e))?;
        let wt_str = worktree_path
            .to_str()
            .ok_or_else(|| EngineError::Git("worktree path not UTF-8".into()))?;
        let args: Vec<&str> = if self.try_branch_exists(git_root, branch)? {
            vec!["worktree", "add", wt_str, branch]
        } else {
            vec!["worktree", "add", wt_str, "-b", branch]
        };
        let output = self.add_worktree(git_root, worktree_path, &args)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git worktree add failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Run `args`, a `git worktree add` for `path`, in two steps: register the
    /// worktree, then check its files out with settled settings. As with Git,
    /// nothing is left of the worktree if the second step fails.
    pub(in crate::engine::git) fn add_worktree<S: AsRef<std::ffi::OsStr>>(
        &self,
        repo: &Path,
        path: &Path,
        args: &[S],
    ) -> Result<std::process::Output, EngineError> {
        let added = host_command::command(&self.env, repo)?
            .args(&args[..2])
            .arg("--no-checkout")
            .args(&args[2..])
            .current_dir(repo)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git worktree add`: {e}")))?;
        if !added.status.success() {
            return Ok(added);
        }
        // What `git worktree add` itself runs.
        let reset = ["reset", "--hard", "--no-recurse-submodules"];
        let filled = host_command::settled_output(&self.env, path, &reset);
        if !matches!(&filled, Ok(output) if output.status.success()) {
            let _ = self.teardown_worktree(repo, path, TeardownMode::Discard, None);
            return filled;
        }
        let mut output = added;
        output.stdout.extend(filled?.stdout);
        Ok(output)
    }

    /// Remove a worktree, discarding its contents: registration and
    /// directory. A directory that could not be deleted is an error.
    pub fn remove_worktree(
        &self,
        git_root: &Path,
        worktree_path: &Path,
    ) -> Result<(), EngineError> {
        self.teardown_worktree(git_root, worktree_path, TeardownMode::Discard, None)?
            .complete()
    }

    /// [`Self::merge_branch_logged`] as one squash commit, for callers without a
    /// frontend.
    pub fn merge_branch(
        &self,
        git_root: &Path,
        branch: &str,
        worktree_path: &Path,
    ) -> Result<(), EngineError> {
        self.merge_branch_logged(git_root, branch, worktree_path, true, &mut LogSink)
    }

    /// As [`Self::commit_all_logged`], with warnings in awman's own log.
    pub fn commit_all(&self, path: &Path, message: &str) -> Result<(), EngineError> {
        self.commit_all_logged(path, message, &mut LogSink)
    }

    pub fn delete_branch(&self, git_root: &Path, branch: &str) -> Result<(), EngineError> {
        let output = host_command::command(&self.env, git_root)?
            .args(["branch", "-D", branch])
            .current_dir(git_root)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git branch -D`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git branch -D failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// `git clone [-b <branch>] <url> <dest>`.
    /// When `branch` is `None`, clones the repository's default branch.
    pub fn clone_repo(
        &self,
        url: &str,
        branch: Option<&str>,
        dest: &Path,
    ) -> Result<(), EngineError> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
        }
        let dest_str = dest
            .to_str()
            .ok_or_else(|| EngineError::Git("clone dest path not UTF-8".into()))?;
        let mut args: Vec<&str> = vec!["clone"];
        if let Some(b) = branch {
            args.push("-b");
            args.push(b);
        }
        args.push(url);
        args.push(dest_str);
        let output = crate::engine::host_cli::command(&self.env, "git")
            .args(&args)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git clone`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git clone failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// The argv `clone_repo_sparse` runs: `(clone_args, sparse_checkout_args)`.
    pub fn sparse_clone_argv(url: &str, dest: &str, subdir: &str) -> (Vec<String>, Vec<String>) {
        let clone = [
            "clone",
            "--depth",
            "1",
            "--filter=blob:none",
            "--sparse",
            url,
            dest,
        ]
        .map(String::from)
        .to_vec();
        let sparse = ["-C", dest, "sparse-checkout", "set", subdir]
            .map(String::from)
            .to_vec();
        (clone, sparse)
    }

    /// Shallow, blob-less, sparse clone of `url` into `dest`, checking out only
    /// `subdir`. When git is too old for `--sparse` / `sparse-checkout` (< 2.25),
    /// retries once as a plain `--depth 1` clone and reports
    /// [`SparseCloneOutcome::FellBackToShallow`].
    pub fn clone_repo_sparse(
        &self,
        url: &str,
        dest: &Path,
        subdir: &str,
    ) -> Result<SparseCloneOutcome, EngineError> {
        let outcome = self.clone_repo_sparse_inner(url, dest, subdir, &mut |args, cwd| {
            remote_command(&self.env, cwd)?
                .args(args)
                // Blob-filtered checkouts fetch selected blobs from the
                // promisor remote; ordinary host Git operations disallow it.
                .env("GIT_NO_LAZY_FETCH", "0")
                .current_dir(cwd)
                .output()
                .map_err(|e| EngineError::Git(format!("invoke `git {}`: {e}", args.join(" "))))
        })?;
        if outcome == SparseCloneOutcome::FellBackToShallow {
            tracing::warn!("{SPARSE_FALLBACK_WARNING}");
        }
        Ok(outcome)
    }

    /// Logged variant of [`clone_repo_sparse`](Self::clone_repo_sparse).
    pub fn clone_repo_sparse_logged(
        &self,
        url: &str,
        dest: &Path,
        subdir: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<SparseCloneOutcome, EngineError> {
        let outcome = self.clone_repo_sparse_inner(url, dest, subdir, &mut |args, cwd| {
            run_git_logged_env(
                &self.env,
                args,
                cwd,
                &[("GIT_NO_LAZY_FETCH", "0")],
                &mut *sink,
            )
        })?;
        if outcome == SparseCloneOutcome::FellBackToShallow {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: SPARSE_FALLBACK_WARNING.to_string(),
            });
        }
        Ok(outcome)
    }

    /// Shared clone logic; `run` executes one git argv in a working directory.
    fn clone_repo_sparse_inner(
        &self,
        url: &str,
        dest: &Path,
        subdir: &str,
        run: &mut GitRunner<'_>,
    ) -> Result<SparseCloneOutcome, EngineError> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
        }
        let dest_str = dest
            .to_str()
            .ok_or_else(|| EngineError::Git("clone dest path not UTF-8".into()))?;
        let cwd = dest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.env.temp_dir().into());
        let (clone, sparse) = Self::sparse_clone_argv(url, dest_str, subdir);

        let clone_refs: Vec<&str> = clone.iter().map(String::as_str).collect();
        let output = run(&clone_refs, &cwd)?;
        let failed = if output.status.success() {
            let sparse_refs: Vec<&str> = sparse.iter().map(String::as_str).collect();
            let output = run(&sparse_refs, &cwd)?;
            if output.status.success() {
                return Ok(SparseCloneOutcome::Sparse);
            }
            output
        } else {
            output
        };
        let stderr = String::from_utf8_lossy(&failed.stderr).trim().to_string();
        if !is_sparse_unsupported(&stderr) {
            return Err(EngineError::Git(format!("git clone failed: {stderr}")));
        }
        if dest.exists() {
            std::fs::remove_dir_all(dest).map_err(|e| EngineError::io(dest, e))?;
        }
        let output = run(&["clone", "--depth", "1", url, dest_str], &cwd)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git clone failed: {}",
                stderr.trim()
            )));
        }
        Ok(SparseCloneOutcome::FellBackToShallow)
    }

    /// Like [`pull_latest`](Self::pull_latest) but keeps the clone shallow:
    /// `git fetch --depth 1 origin`, then `reset --hard origin/HEAD`.
    pub fn pull_latest_shallow(&self, repo_dir: &Path) -> Result<(), EngineError> {
        self.pull_latest_with(repo_dir, &["fetch", "--depth", "1", "origin"])
    }

    /// Logged variant of [`pull_latest_shallow`](Self::pull_latest_shallow).
    pub fn pull_latest_shallow_logged(
        &self,
        repo_dir: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let fetch_args = ["fetch", "--depth", "1", "origin"];
        let lazy_fetch = [("GIT_NO_LAZY_FETCH", "0")];
        let fetch = run_git_logged_env(&self.env, &fetch_args, repo_dir, &lazy_fetch, sink)?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            return Err(EngineError::Git(format!(
                "git fetch --depth 1 origin failed: {}",
                stderr.trim()
            )));
        }
        let reset = run_git_logged_env(
            &self.env,
            &["reset", "--hard", "origin/HEAD"],
            repo_dir,
            &lazy_fetch,
            sink,
        )?;
        if !reset.status.success() {
            let stderr = String::from_utf8_lossy(&reset.stderr);
            return Err(EngineError::Git(format!(
                "git reset --hard origin/HEAD failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn pull_latest_with(&self, repo_dir: &Path, fetch_args: &[&str]) -> Result<(), EngineError> {
        let fetch = remote_command(&self.env, repo_dir)?
            .args(fetch_args)
            .env("GIT_NO_LAZY_FETCH", "0")
            .current_dir(repo_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git {}`: {e}", fetch_args.join(" "))))?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            return Err(EngineError::Git(format!(
                "git {} failed: {}",
                fetch_args.join(" "),
                stderr.trim()
            )));
        }
        let reset = remote_command(&self.env, repo_dir)?
            .args(["reset", "--hard", "origin/HEAD"])
            .env("GIT_NO_LAZY_FETCH", "0")
            .current_dir(repo_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git reset --hard origin/HEAD`: {e}")))?;
        if !reset.status.success() {
            let stderr = String::from_utf8_lossy(&reset.stderr);
            return Err(EngineError::Git(format!(
                "git reset --hard origin/HEAD failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// The URL git would actually use for `remote` in `repo_dir`, with the
    /// user's `url.*.insteadOf` rewrites applied — `git remote get-url`.
    ///
    /// `None` when there is no such remote, or when git cannot be run at all.
    /// This is the value the `context(repo)` directory slug is derived from
    /// (WI 0114 F-29 moved that read out of Layer 0's `ContextDirResolver`),
    /// and it must stay `get-url` rather than [`remote_url`](Self::remote_url):
    /// a user with an `insteadOf` rewrite configured has a context directory
    /// named after the rewritten URL, and switching to the stored value would
    /// silently orphan it.
    pub fn remote_effective_url(&self, repo_dir: &Path, remote: &str) -> Option<String> {
        self.try_remote_effective_url(repo_dir, remote)
            .ok()
            .flatten()
    }

    /// Fallible query: a configuration probe failure is never absence.
    pub fn try_remote_effective_url(
        &self,
        repo_dir: &Path,
        remote: &str,
    ) -> Result<Option<String>, EngineError> {
        let output = host_command::command(&self.env, repo_dir)?
            .args(["remote", "get-url", remote])
            .current_dir(repo_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))?;
        if !output.status.success() {
            return Ok(None);
        }
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!url.is_empty()).then_some(url))
    }

    /// Read the URL configured for `remote` in `repo_dir`, exactly as stored
    /// in that repository's git config.
    ///
    /// Deliberately uses `git config --get remote.<name>.url` rather than
    /// `git remote get-url`: the latter applies the user's `url.*.insteadOf`
    /// rewrites, which would mask the stored value this is meant to inspect.
    pub fn remote_url(&self, repo_dir: &Path, remote: &str) -> Result<String, EngineError> {
        let key = format!("remote.{remote}.url");
        let output = host_command::command(&self.env, repo_dir)?
            .args(["config", "--get", &key])
            .current_dir(repo_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git config --get {key}`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git config --get {key} failed: {}",
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Fetch the latest commit from `origin` and reset the worktree to the
    /// remote's default branch. This intentionally discards local changes in
    /// a managed library clone.
    pub fn pull_latest(&self, repo_dir: &Path) -> Result<(), EngineError> {
        let fetch = remote_command(&self.env, repo_dir)?
            .args(["fetch", "origin"])
            .current_dir(repo_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git fetch origin`: {e}")))?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            return Err(EngineError::Git(format!(
                "git fetch origin failed: {}",
                stderr.trim()
            )));
        }

        let reset = host_command::command(&self.env, repo_dir)?
            .args(["reset", "--hard", "origin/HEAD"])
            .current_dir(repo_dir)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git reset --hard origin/HEAD`: {e}")))?;
        if !reset.status.success() {
            let stderr = String::from_utf8_lossy(&reset.stderr);
            return Err(EngineError::Git(format!(
                "git reset --hard origin/HEAD failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Check out `branch` if it already exists locally or on a remote;
    /// otherwise create it from HEAD. Returns the disposition:
    /// `"checked-out"` for an existing branch (local or remote-tracking) or
    /// `"created"` for a new one. Errors propagate as `EngineError::Git`.
    pub fn checkout_or_create_branch(
        &self,
        path: &Path,
        branch: &str,
    ) -> Result<&'static str, EngineError> {
        // Plain `git checkout <branch>` succeeds when (a) the local branch
        // exists or (b) exactly one remote has the branch (git auto-creates
        // a tracking branch). Try this first so we don't need a separate
        // remote-branch probe.
        //
        // Every `checkout` here has `-q`: without it, Git ends with a list of
        // the local changes, and starts `git status` in each submodule for it.
        let output = host_command::command(&self.env, path)?
            .args(["checkout", "-q", branch])
            .current_dir(path)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git checkout`: {e}")))?;
        if output.status.success() {
            return Ok("checked-out");
        }

        // Fall back: branch exists neither locally nor on any remote — create
        // it from the current HEAD.
        let output = host_command::command(&self.env, path)?
            .args(["checkout", "-q", "-b", branch])
            .current_dir(path)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git checkout -b`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git checkout -b {branch} failed: {}",
                stderr.trim()
            )));
        }
        Ok("created")
    }

    /// Recursively delete a directory, ignoring missing paths. Used to clean up
    /// a cloned repo when remote-session setup fails.
    pub fn delete_directory(&self, path: &Path) -> Result<(), EngineError> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(EngineError::io(path, e)),
        }
    }

    pub fn branch_exists(&self, git_root: &Path, branch: &str) -> bool {
        self.try_branch_exists(git_root, branch).unwrap_or(false)
    }

    /// Fallible query: callers making launch or mutation decisions must propagate errors.
    pub fn try_branch_exists(&self, git_root: &Path, branch: &str) -> Result<bool, EngineError> {
        host_command::command(&self.env, git_root)?
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .current_dir(git_root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))
    }

    pub fn is_detached_head(&self, git_root: &Path) -> bool {
        self.try_is_detached_head(git_root).unwrap_or(true)
    }

    /// Fallible query: callers making launch or mutation decisions must propagate errors.
    pub fn try_is_detached_head(&self, git_root: &Path) -> Result<bool, EngineError> {
        host_command::command(&self.env, git_root)?
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .current_dir(git_root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| !s.success())
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))
    }

    /// Return the current branch name at `git_root` (the branch HEAD points
    /// to). Returns `None` if HEAD is detached or git invocation fails.
    pub fn current_branch(&self, git_root: &Path) -> Option<String> {
        self.try_current_branch(git_root).ok().flatten()
    }

    /// Fallible query: a configuration probe failure is never absence.
    pub fn try_current_branch(&self, git_root: &Path) -> Result<Option<String>, EngineError> {
        let output = host_command::command(&self.env, git_root)?
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(git_root)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))?;
        if !output.status.success() {
            return Ok(None);
        }
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if name.is_empty() || name == "HEAD" {
            Ok(None)
        } else {
            Ok(Some(name))
        }
    }

    /// The `user.name` / `user.email` git resolves **for `path`**.
    ///
    /// `git -C <path> config user.name` applies the normal precedence —
    /// repo-local `.git/config` over `~/.gitconfig` over system — so a repo
    /// that configures its own identity is honoured. A probe run without
    /// `current_dir` (as `exec workflow` did before F-39) only ever saw the
    /// global value and warned about a repo that was in fact configured.
    ///
    /// A field git cannot resolve comes back as `None` rather than an error:
    /// an unset identity is a normal state the caller reports on, not a
    /// failure to interrogate git.
    pub fn identity_configured(&self, path: &Path) -> Result<GitIdentity, EngineError> {
        Ok(GitIdentity {
            name: self.config_value(path, "user.name")?,
            email: self.config_value(path, "user.email")?,
        })
    }

    /// One `git -C <path> config <key>`, `None` when unset or empty.
    fn config_value(&self, path: &Path, key: &str) -> Result<Option<String>, EngineError> {
        let output = host_command::command(&self.env, path)?
            .args(["config", key])
            .current_dir(path)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git config {key}`: {e}")))?;
        if !output.status.success() {
            // Exit 1 is git's "key not set", which is not an error here.
            return Ok(None);
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(if value.is_empty() { None } else { Some(value) })
    }

    // ─── Workflow prerequisites (WI 0149) ─────────────────────────────

    /// The identity the **repository** configures: `git config --local` at
    /// `repo`, falling back to the worktree's common-dir config file (a
    /// linked worktree shares it). Never reads global or system config, and
    /// `include.*` directives are not followed, so this is exactly what a
    /// container that sees only the repository would resolve.
    pub fn local_identity(&self, repo: &Path) -> Result<GitIdentity, EngineError> {
        let common_config = self.git_common_dir(repo).ok().map(|d| d.join("config"));
        let read = |key: &str| -> Result<Option<String>, EngineError> {
            if let Some(value) = self.scoped_config_value(repo, &["--local"], key)? {
                return Ok(Some(value));
            }
            match &common_config {
                Some(file) if file.is_file() => {
                    let file = file.to_string_lossy();
                    self.scoped_config_value(repo, &["--file", &file], key)
                }
                _ => Ok(None),
            }
        };
        Ok(GitIdentity {
            name: read("user.name")?,
            email: read("user.email")?,
        })
    }

    /// The host's `git config --global` identity, run from a private scratch
    /// directory so no repository config can contribute. Offered to the user
    /// only; never assumed to reach a container.
    pub fn host_identity(&self) -> Result<GitIdentity, EngineError> {
        let scratch = tempfile::Builder::new()
            .prefix("awman-git-identity-")
            .tempdir()
            .map_err(|e| EngineError::Git(format!("create scratch dir: {e}")))?;
        let read = |key: &str| -> Result<Option<String>, EngineError> {
            let output = host_command::discovery_command(&self.env, scratch.path())?
                .args(["config", "--global", "--get", key])
                .current_dir(scratch.path())
                .stderr(std::process::Stdio::null())
                .output()
                .map_err(|e| {
                    EngineError::Git(format!("invoke `git config --global {key}`: {e}"))
                })?;
            Ok(config_output_value(&output))
        };
        Ok(GitIdentity {
            name: read("user.name")?,
            email: read("user.email")?,
        })
    }

    /// `git config --local user.name <name>` + `user.email <email>` through the
    /// hardened command. Rejects empty values, newlines/control characters, a
    /// leading `-` and an email without `@`. In a linked worktree `--local`
    /// writes the repository's shared config.
    pub fn set_local_identity(
        &self,
        repo: &Path,
        name: &str,
        email: &str,
    ) -> Result<(), EngineError> {
        validate_identity_value("user.name", name)?;
        validate_identity_value("user.email", email)?;
        if !email.contains('@') {
            return Err(EngineError::Git("user.email must contain '@'".to_string()));
        }
        for (key, value) in [("user.name", name), ("user.email", email)] {
            let output = host_command::command(&self.env, repo)?
                .args(["config", "--local", key, value])
                .current_dir(repo)
                .output()
                .map_err(|e| EngineError::Git(format!("invoke `git config --local {key}`: {e}")))?;
            if !output.status.success() {
                return Err(EngineError::Git(format!(
                    "git config --local {key} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    /// Rendered `git -C <repo> config --local user.name '<name>' …` shown
    /// before [`Self::set_local_identity`] runs. Display only; never executed.
    pub fn set_local_identity_command_display(repo: &Path, name: &str, email: &str) -> String {
        let repo = shell_words::quote(&repo.to_string_lossy()).into_owned();
        let render = |key: &str, value: &str| {
            let value: String = value
                .chars()
                .map(|c| {
                    if c.is_control() {
                        c.escape_default().to_string()
                    } else {
                        c.to_string()
                    }
                })
                .collect();
            format!(
                "git -C {repo} config --local {key} {}",
                shell_words::quote(&value)
            )
        };
        format!(
            "{} && {}",
            render("user.name", name),
            render("user.email", email)
        )
    }

    /// `git rev-parse --path-format=absolute --git-common-dir`.
    pub fn git_common_dir(&self, repo: &Path) -> Result<PathBuf, EngineError> {
        let output = host_command::command(&self.env, repo)?
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(repo)
            .output()
            .map_err(|e| {
                EngineError::Git(format!("invoke `git rev-parse --git-common-dir`: {e}"))
            })?;
        if !output.status.success() {
            return Err(EngineError::Git(format!(
                "git rev-parse --git-common-dir failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(PathBuf::from(
            String::from_utf8_lossy(&output.stdout).trim_end_matches('\n'),
        ))
    }

    /// `git rev-parse --abbrev-ref <branch>@{upstream}`; None when unset.
    pub fn branch_upstream(&self, repo: &Path, branch: &str) -> Option<String> {
        self.try_branch_upstream(repo, branch).ok().flatten()
    }

    /// Fallible query: a configuration probe failure is never absence.
    pub fn try_branch_upstream(
        &self,
        repo: &Path,
        branch: &str,
    ) -> Result<Option<String>, EngineError> {
        if branch.is_empty() || branch.starts_with('-') {
            return Ok(None);
        }
        let output = host_command::command(&self.env, repo)?
            .args(["rev-parse", "--abbrev-ref"])
            .arg(format!("{branch}@{{upstream}}"))
            .current_dir(repo)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))?;
        if !output.status.success() {
            return Ok(None);
        }
        let upstream = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!upstream.is_empty()).then_some(upstream))
    }

    /// The stored URL of `remote` with any embedded credentials removed
    /// ([`strip_url_credentials`]); `None` when the remote is not configured.
    /// Use this, never [`Self::remote_url`], for anything a user may see.
    /// `Ok(None)` only when the remote's URL key is absent (`git config` exit 1);
    /// every other failure (dubious ownership, corrupt config, missing git) is
    /// an error, so a broken checkout is never mistaken for "no remote".
    pub fn remote_url_state(
        &self,
        repo: &Path,
        remote: &str,
    ) -> Result<Option<String>, EngineError> {
        let key = format!("remote.{remote}.url");
        let output = host_command::command(&self.env, repo)?
            .args(["config", "--get", &key])
            .current_dir(repo)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git config --get {key}`: {e}")))?;
        match output.status.code() {
            Some(0) => Ok(config_output_value(&output)),
            Some(1) => Ok(None),
            _ => Err(EngineError::Git(format!("git config --get {key} failed"))),
        }
    }

    pub fn remote_url_redacted(
        &self,
        repo: &Path,
        remote: &str,
    ) -> Result<Option<String>, EngineError> {
        let key = format!("remote.{remote}.url");
        let output = host_command::command(&self.env, repo)?
            .args(["config", "--get", &key])
            .current_dir(repo)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git config --get {key}`: {e}")))?;
        Ok(config_output_value(&output).map(|url| strip_url_credentials(&url)))
    }

    /// SSH routing identity is pinned in ephemeral engine state, never in a
    /// report or remembered decision. Password-bearing URLs are refused.
    pub fn workflow_ssh_destination(
        &self,
        repo: &Path,
        remote: &str,
    ) -> Result<crate::engine::auth::credential::SecretString, EngineError> {
        let url = if remote.contains(':') {
            remote.to_string()
        } else {
            self.remote_url(repo, remote)?
        };
        if let Some((_, rest)) = url.split_once("://") {
            if rest.split('/').next().is_some_and(|a| {
                a.split_once('@')
                    .is_some_and(|(user, _)| user.contains(':'))
            }) {
                return Err(EngineError::Git(
                    "password-bearing SSH URLs are unsupported".into(),
                ));
            }
        }
        if url.chars().any(char::is_control) {
            return Err(EngineError::Git("invalid SSH destination".into()));
        }
        Ok(crate::engine::auth::credential::SecretString::new(url))
    }

    /// One `git config <scope…> --get <key>` at `path`, `None` when unset or empty.
    fn scoped_config_value(
        &self,
        path: &Path,
        scope: &[&str],
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        let output = host_command::command(&self.env, path)?
            .arg("config")
            .args(scope)
            .args(["--get", key])
            .current_dir(path)
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git config {key}`: {e}")))?;
        Ok(config_output_value(&output))
    }
    /// The commit SHA HEAD points at in `git_root`.
    pub fn head_sha(&self, git_root: &Path) -> Result<String, EngineError> {
        let output = host_command::command(&self.env, git_root)?
            .args(["rev-parse", "HEAD"])
            .current_dir(git_root)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git rev-parse HEAD`: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git rev-parse HEAD failed: {}",
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    // ─── Logged variants ──────────────────────────────────────────────
    //
    // These methods mirror the unlogged methods above but push every git
    // command and its output to a `UserMessageSink`. Used from the
    // `WorktreeLifecycle` command layer so the user can see exactly what
    // awman is doing.

    pub fn uncommitted_files_logged(
        &self,
        path: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<Vec<String>, EngineError> {
        let output = run_git_logged_observation(
            &self.env,
            &["status", "--porcelain", IGNORE_NESTED_EDITS],
            path,
            sink,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git status failed: {}",
                stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect())
    }

    /// Commit every change of the work tree that isn't ignored. Git never looks
    /// into a nested repository; what is left out is reported as a warning.
    /// Nothing to commit is an error, unless there was such a warning: what
    /// the caller saw as a change can then be exactly what was left out.
    pub fn commit_all_logged(
        &self,
        path: &Path,
        message: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let commit = Commit {
            stage_all: true,
            overrides: &[],
            args: &["commit", "-m", message],
            empty_merge: true,
            parent: None,
        };
        self.commit_live(path, commit, sink)?.into_result()
    }

    /// `git stash push --include-untracked -m <message>` at `git_root`.
    ///
    /// A non-zero exit is `EngineError::Git` with git's stderr; the caller
    /// treats it as an abort of the merge. So is a submodule or another
    /// repository in the work tree: `git stash` always looks inside those and
    /// has no option against it.
    pub fn stash_push_logged(
        &self,
        git_root: &Path,
        message: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let nested = self.nested_repositories(git_root)?;
        if !nested.is_empty() {
            return Err(EngineError::Git(format!(
                "nothing was stashed: `git stash` also looks inside submodules and nested repositories, which awman does not do ({}). Stash or commit the changes in {} yourself, then merge again",
                nested.summary(),
                git_root.display()
            )));
        }
        let args = ["stash", "push", "--include-untracked", "-m", message];
        sink.command_started(&GitCommand::new(&args));
        let output = host_command::settled_output(&self.env, git_root, &args)?;
        log_git_output(&output, sink);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git stash failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn create_worktree_logged(
        &self,
        git_root: &Path,
        worktree_path: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        self.create_worktree_tracked_logged(git_root, worktree_path, branch, sink)
            .map(|_| ())
    }

    /// Add a worktree and return branch creation ownership and the base commit.
    /// If another writer creates the branch after our probe, `-b` fails;
    /// never retry by adopting that branch and claiming creation ownership.
    pub fn create_worktree_tracked_logged(
        &self,
        git_root: &Path,
        worktree_path: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(bool, String), EngineError> {
        std::fs::create_dir_all(worktree_path.parent().unwrap_or(worktree_path))
            .map_err(|e| EngineError::io(worktree_path, e))?;
        let wt_str = worktree_path
            .to_str()
            .ok_or_else(|| EngineError::Git("worktree path not UTF-8".into()))?;
        let branch_created = !self.try_branch_exists(git_root, branch)?;
        let reference = if branch_created {
            "HEAD".to_string()
        } else {
            format!("refs/heads/{branch}")
        };
        // Capture before allocation. A writer that commits immediately after
        // the add must not have its commit mistaken for our creation base.
        let base = run_git_logged(
            &self.env,
            &["rev-parse", "--verify", &reference],
            git_root,
            sink,
        )?;
        if !base.status.success() {
            return Err(EngineError::Git("reading worktree base failed".into()));
        }
        let base = String::from_utf8_lossy(&base.stdout).trim().to_string();
        let args: Vec<&str> = if !branch_created {
            vec!["worktree", "add", wt_str, branch]
        } else {
            vec!["worktree", "add", wt_str, "-b", branch, &base]
        };
        sink.command_started(&GitCommand::new(&args));
        let output = self.add_worktree(git_root, worktree_path, &args)?;
        log_git_output(&output, sink);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut message = format!("git worktree add failed: {}", stderr.trim());
            // "already exists": another writer made the branch after our
            // probe. It is theirs, so it is never rolled back.
            let ours = branch_created && !stderr.contains("already exists");
            if ours && !self.undo_failed_branch_add(git_root, worktree_path, branch, &base, sink) {
                message.push_str(&format!(
                    "; branch '{branch}' it created could not be removed and was kept"
                ));
            }
            return Err(EngineError::Git(message));
        }
        Ok((branch_created, base))
    }

    /// Undo a failed `git worktree add -b`. Git creates the branch before it
    /// checks files out, so a checkout failure (a full disk, say) leaves a
    /// branch no worktree uses. Remove any half-made worktree, then delete the
    /// branch only while it still points at `base` (`update-ref -d` is a
    /// compare-and-swap, so a branch another writer moved is kept). Returns
    /// whether no branch of ours is left behind.
    fn undo_failed_branch_add(
        &self,
        git_root: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
        sink: &mut dyn GitFrontend,
    ) -> bool {
        if worktree_path.join(".git").exists()
            && self
                .remove_worktree_logged(git_root, worktree_path, sink)
                .is_err()
        {
            return false;
        }
        match self.try_branch_exists(git_root, branch) {
            Ok(false) => return true,
            Ok(true) => {}
            Err(_) => return false,
        }
        let reference = format!("refs/heads/{branch}");
        matches!(
            run_git_logged(&self.env, &["update-ref", "-d", &reference, base], git_root, sink),
            Ok(ref out) if out.status.success()
        )
    }

    /// [`Self::remove_worktree`], reported to `sink`.
    pub fn remove_worktree_logged(
        &self,
        git_root: &Path,
        worktree_path: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        self.teardown_worktree(git_root, worktree_path, TeardownMode::Discard, Some(sink))?
            .complete()
    }

    /// Merge `branch` into what `git_root` has checked out: the current branch,
    /// or a detached `HEAD`. With `squash`, its changes become one commit
    /// `Implement <branch>`; otherwise the branch's own commits are kept, and
    /// a merge commit is made if a fast-forward isn't possible.
    ///
    /// Git doesn't run in the work tree for this ([`merge`]), so no nested
    /// repository's configuration and no `branch.<name>.mergeOptions` has a
    /// say. Returns `EngineError::MergeFailed`, with the equivalent Git command
    /// and what Git reported, when there is a conflict (left in the checkout as
    /// `git merge` leaves it) or the merge could not start (nothing changed).
    /// Any other error took back what was changed, or says that it could not.
    pub fn merge_branch_logged(
        &self,
        git_root: &Path,
        branch: &str,
        worktree_path: &Path,
        squash: bool,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        self.require_host_merge(git_root)?;
        let command = merge::branch_command(branch, squash);
        let args: Vec<&str> = command.iter().map(String::as_str).collect();
        let failed = |code, output, started| {
            merge_failed_with(
                branch,
                worktree_path,
                git_root,
                &args,
                code,
                output,
                started,
            )
        };
        let Some(merge) = Merge::open(self, git_root, branch, "branch")? else {
            let output = format!("merge: {branch} - not something we can merge");
            return Err(failed(1, output, false));
        };
        let merged = if squash {
            merge.squash(sink)?
        } else {
            let message = format!("Merge {branch}");
            merge.commit(FastForward::Allowed, Some(&message), &[], true, sink)?
        };
        merge::report(&merge, &merged, &format!("'{branch}'"), sink)?;
        match merged {
            Merged::AlreadyUpToDate | Merged::Done { .. } => Ok(()),
            Merged::NoChanges => {
                sink.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: "squash merge staged no changes (branch already up to date)".to_string(),
                });
                Ok(())
            }
            Merged::Staged(squashed) => {
                self.commit_squash(&merge, &squashed, git_root, branch, worktree_path, sink)
            }
            Merged::Conflict { output, .. } => Err(failed(1, output, true)),
            Merged::Refused { exit_code, output } => Err(failed(exit_code, output, false)),
        }
    }

    /// Commit what a squash merge staged.
    fn commit_squash(
        &self,
        merge: &Merge<'_>,
        squashed: &Squashed,
        git_root: &Path,
        branch: &str,
        worktree_path: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let message = squash_commit_message(branch);
        let args = ["commit", "-m", &message];
        let commit = Commit {
            stage_all: false,
            overrides: &[],
            args: &args,
            empty_merge: true,
            parent: Some(merge.head()),
        };
        let failed = |code, output| {
            merge_failed_with(branch, worktree_path, git_root, &args, code, output, true)
        };
        match self.commit_live(git_root, commit, sink) {
            Ok(CommitResult::Committed) => Ok(()),
            Ok(CommitResult::Nothing { .. }) => Err(failed(1, "nothing to commit".into())),
            Ok(CommitResult::Failed(output)) => Err(merge_failed(
                branch,
                worktree_path,
                git_root,
                &args,
                &output,
            )),
            // The files belong to the old commit: a commit of them on the new
            // one would undo what that has changed.
            Ok(CommitResult::HeadMoved) => {
                let error = EngineError::Git("HEAD changed meanwhile; retry".into());
                Err(merge.undo_squash(squashed, &error))
            }
            Err(error) => Err(failed(1, error.to_string())),
        }
    }

    /// Current commit identity, used to detect an agent replacing a pending squash.
    pub fn head_commit_logged(
        &self,
        git_root: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<String, EngineError> {
        let output = run_git_logged(
            &self.env,
            &["rev-parse", "--verify", "HEAD"],
            git_root,
            sink,
        )?;
        if !output.status.success() {
            return Err(EngineError::Git("reading HEAD failed".into()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    }

    /// Whether the index differs from HEAD (`git diff --cached --quiet`).
    pub fn has_staged_changes_logged(
        &self,
        git_root: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<bool, EngineError> {
        let check = run_git_logged_observation(
            &self.env,
            &["diff", "--cached", "--quiet"],
            git_root,
            sink,
        )?;
        Ok(!check.status.success())
    }

    /// Paths whose staged contents differ from HEAD, including unmerged paths.
    pub fn staged_paths_logged(
        &self,
        git_root: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<Vec<String>, EngineError> {
        let output = run_git_logged_observation(
            &self.env,
            &["diff", "--cached", "--name-only", "-z"],
            git_root,
            sink,
        )?;
        if !output.status.success() {
            return Err(EngineError::Git("reading staged paths failed".into()));
        }
        output
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| {
                String::from_utf8(p.to_vec()).map_err(|_| {
                    EngineError::Git(
                        "staged filename is not UTF-8; resolve the merge manually".into(),
                    )
                })
            })
            .collect()
    }

    /// Unmerged paths in the index: `git diff-files --name-only --diff-filter=U`.
    pub fn unmerged_paths_logged(
        &self,
        git_root: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<Vec<String>, EngineError> {
        // Plumbing `diff-files` lists the same unmerged paths without the
        // index refresh that porcelain `git diff` performs even when optional
        // locks are disabled.
        let output = run_git_logged_observation(
            &self.env,
            &[
                "diff-files",
                IGNORE_NESTED_EDITS,
                "--name-only",
                "--diff-filter=U",
                "-z",
            ],
            git_root,
            sink,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git diff --diff-filter=U failed: {}",
                stderr.trim()
            )));
        }
        let mut paths: Vec<String> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| {
                String::from_utf8(path.to_vec()).map_err(|_| {
                    EngineError::Git(
                        "unmerged filename is not UTF-8; resolve the merge manually".into(),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        // git lists a path once per conflicting stage on some versions.
        paths.dedup();
        Ok(paths)
    }

    /// Whether a plain merge is in progress (`MERGE_HEAD` exists). A
    /// conflicted squash merge leaves no `MERGE_HEAD`; check
    /// [`Self::unmerged_paths_logged`] too.
    pub fn merge_in_progress(&self, git_root: &Path) -> bool {
        self.try_merge_in_progress(git_root).unwrap_or(false)
    }

    /// Fallible query: callers making launch or mutation decisions must propagate errors.
    pub fn try_merge_in_progress(&self, git_root: &Path) -> Result<bool, EngineError> {
        host_command::command(&self.env, git_root)?
            .args(["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .current_dir(git_root)
            .output()
            .map(|o| o.status.success())
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))
    }

    /// [`Self::merge_in_progress`], with the probe reported to `sink`.
    pub fn merge_in_progress_logged(&self, git_root: &Path, sink: &mut dyn GitFrontend) -> bool {
        run_git_logged(
            &self.env,
            &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
            git_root,
            sink,
        )
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    /// Whether `commit` is an ancestor of (already merged into) `HEAD`.
    pub fn is_merged_into_head(&self, git_root: &Path, commit: &str) -> bool {
        self.try_is_merged_into_head(git_root, commit)
            .unwrap_or(false)
    }

    /// Fallible query: callers making launch or mutation decisions must propagate errors.
    pub fn try_is_merged_into_head(
        &self,
        git_root: &Path,
        commit: &str,
    ) -> Result<bool, EngineError> {
        host_command::command(&self.env, git_root)?
            .args(["merge-base", "--is-ancestor", commit, "HEAD"])
            .current_dir(git_root)
            .output()
            .map(|o| o.status.success())
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))
    }

    /// An ancestry check reported through the ordinary git command stream.
    pub fn is_merged_into_head_logged(
        &self,
        git_root: &Path,
        commit: &str,
        sink: &mut dyn GitFrontend,
    ) -> bool {
        run_git_logged(
            &self.env,
            &["merge-base", "--is-ancestor", commit, "HEAD"],
            git_root,
            sink,
        )
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    /// Stage these literal paths. A path one side of the merge deleted is
    /// staged as a deletion, as `git add` does for any removed tracked file. A
    /// submodule in conflict gets the commit that is checked out in it. What
    /// is outside a sparse checkout is not staged, with a warning.
    pub fn stage_paths_logged(
        &self,
        git_root: &Path,
        paths: &[String],
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        if paths.is_empty() {
            return Ok(());
        }
        self.stage_live(git_root, paths, sink)
    }

    /// Complete a resolved merge: `git commit --no-edit` when `message` is
    /// `None` (a plain merge, `MERGE_MSG` exists), else `git commit -m
    /// <message>` (the squash commit, [`squash_commit_message`]).
    pub fn commit_merge_logged(
        &self,
        git_root: &Path,
        message: Option<&str>,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let args: Vec<&str> = match message {
            None => vec!["commit", "--no-edit"],
            Some(m) => vec!["commit", "-m", m],
        };
        let commit = Commit {
            stage_all: false,
            overrides: &[],
            args: &args,
            empty_merge: true,
            parent: None,
        };
        self.commit_live(git_root, commit, sink)?.into_result()
    }

    pub fn delete_branch_logged(
        &self,
        git_root: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let output = run_git_logged(&self.env, &["branch", "-D", branch], git_root, sink)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git branch -D failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Logged variant of [`clone_repo`]. Streams the command line and combined
    /// stdout/stderr through `sink`. Used by the API server's session-setup
    /// path so a remote-clone failure is captured in the server log file.
    /// Firing `cancel` kills an in-flight clone and returns an error.
    pub fn clone_repo_logged(
        &self,
        url: &str,
        branch: Option<&str>,
        dest: &Path,
        sink: &mut dyn GitFrontend,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(), EngineError> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
        }
        let dest_str = dest
            .to_str()
            .ok_or_else(|| EngineError::Git("clone dest path not UTF-8".into()))?;
        let mut args: Vec<&str> = vec!["clone"];
        if let Some(b) = branch {
            args.push("-b");
            args.push(b);
        }
        args.push(url);
        args.push(dest_str);
        // `git clone` doesn't care about cwd (dest is absolute); pick a path
        // that's guaranteed to exist so `Command::current_dir` doesn't fail.
        let cwd = dest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.env.temp_dir().into());
        let output = run_git_logged_cancellable(&self.env, &args, &cwd, sink, cancel)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git clone failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Logged variant of [`pull_latest`]. Streams each command and its
    /// combined stdout/stderr through `sink`.
    pub fn pull_latest_logged(
        &self,
        repo_dir: &Path,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let fetch = run_git_logged_env(&self.env, &["fetch", "origin"], repo_dir, &[], sink)?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            return Err(EngineError::Git(format!(
                "git fetch origin failed: {}",
                stderr.trim()
            )));
        }

        let reset = run_git_logged(
            &self.env,
            &["reset", "--hard", "origin/HEAD"],
            repo_dir,
            sink,
        )?;
        if !reset.status.success() {
            let stderr = String::from_utf8_lossy(&reset.stderr);
            return Err(EngineError::Git(format!(
                "git reset --hard origin/HEAD failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Logged variant of [`checkout_or_create_branch`]. Forwards every git
    /// invocation and its output to `sink`. The first `git checkout <branch>`
    /// failure is expected (it's how we detect "branch doesn't exist yet") so
    /// its noise is downgraded by [`run_git_logged`] to a warning rather than
    /// surfacing as an error.
    pub fn checkout_or_create_branch_logged(
        &self,
        path: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<&'static str, EngineError> {
        let output = run_git_logged(&self.env, &["checkout", "-q", branch], path, sink)?;
        if output.status.success() {
            return Ok("checked-out");
        }
        let output = run_git_logged(&self.env, &["checkout", "-q", "-b", branch], path, sink)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git checkout -b {branch} failed: {}",
                stderr.trim()
            )));
        }
        Ok("created")
    }

    /// Resolve the identity to commit with in `repo`. Each key git cannot resolve
    /// is supplied through `-c`; a key it can resolve is left alone. Never errors on
    /// a missing key, only on a failed `git` spawn.
    pub fn commit_identity(&self, repo: &Path) -> Result<CommitIdentity, EngineError> {
        let configured = self.identity_configured(repo)?;
        let mut overrides = Vec::new();
        let mut fallback = false;
        let name = match configured.name {
            Some(n) => n,
            None => {
                fallback = true;
                overrides.push("-c".to_string());
                overrides.push(format!("user.name={FALLBACK_COMMIT_NAME}"));
                FALLBACK_COMMIT_NAME.to_string()
            }
        };
        let email = match configured.email {
            Some(e) => e,
            None => {
                fallback = true;
                overrides.push("-c".to_string());
                overrides.push(format!("user.email={FALLBACK_COMMIT_EMAIL}"));
                FALLBACK_COMMIT_EMAIL.to_string()
            }
        };
        Ok(CommitIdentity {
            name,
            email,
            fallback,
            overrides,
        })
    }

    /// Check out the named origin branch without allowing a tag to shadow it.
    pub fn checkout_remote_branch_logged(
        &self,
        repo: &Path,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<&'static str, EngineError> {
        let target = format!("refs/remotes/origin/{branch}");
        let output = run_git_logged(
            &self.env,
            &["checkout", "-q", "-B", branch, &target],
            repo,
            sink,
        )?;
        if !output.status.success() {
            return Err(EngineError::Git(
                String::from_utf8_lossy(&output.stderr).trim().into(),
            ));
        }
        Ok("checked-out")
    }

    /// `git rev-parse --verify --quiet refs/remotes/<remote>/<branch>` → sha, or `None`.
    pub fn remote_ref_sha(&self, repo: &Path, remote: &str, branch: &str) -> Option<String> {
        self.try_remote_ref_sha(repo, remote, branch).ok().flatten()
    }

    /// Fallible query: a configuration probe failure is never absence.
    pub fn try_remote_ref_sha(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<Option<String>, EngineError> {
        let output = host_command::command(&self.env, repo)?
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("refs/remotes/{remote}/{branch}^{{commit}}"))
            .current_dir(repo)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke Git query: {e}")))?;
        if !output.status.success() {
            return Ok(None);
        }
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!sha.is_empty()).then_some(sha))
    }

    /// Return the first tag-only merge target. A failed advertisement lookup
    /// cannot establish branch-only validation, so it fails before acceptance.
    pub fn tag_only_merge_ref(
        &self,
        url: &str,
        names: &[String],
        transport: &transport::HostGitTransport,
        guard: &transport::TransportGuard,
    ) -> Result<Option<String>, EngineError> {
        let advertised = self.ls_remote_with_transport(
            url,
            transport,
            &mut crate::data::message::RecordingMessageSink::new(),
            guard,
        )?;
        Ok(names
            .iter()
            .find(|name| {
                advertised.contains_key(format!("refs/tags/{name}").as_str())
                    && !advertised.contains_key(format!("refs/heads/{name}").as_str())
            })
            .cloned())
    }

    /// Resolve a caller-supplied base ref to a spelling git accepts as a start point.
    /// Tries `<base_ref>` first (sha, tag, local branch, `origin/x`), then
    /// `origin/<base_ref>`. Returns the spelling that resolved.
    pub fn resolve_base_ref_logged(
        &self,
        repo: &Path,
        base_ref: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<String, EngineError> {
        for candidate in [base_ref.to_string(), format!("origin/{base_ref}")] {
            let spec = format!("{candidate}^{{commit}}");
            let output = run_git_logged(
                &self.env,
                &["rev-parse", "--verify", "--quiet", &spec],
                repo,
                sink,
            )?;
            if output.status.success() {
                return Ok(candidate);
            }
        }
        Err(EngineError::Git(format!(
            "base_ref '{base_ref}' does not resolve to a commit in the clone \
             (tried '{base_ref}' and 'origin/{base_ref}')"
        )))
    }

    /// `git checkout --no-track -b <branch> <start_point>`. `--no-track` so a branch
    /// cut from `origin/main` does not get `origin/main` as its upstream.
    pub fn create_branch_from_logged(
        &self,
        repo: &Path,
        branch: &str,
        start_point: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<(), EngineError> {
        let output = run_git_logged(
            &self.env,
            &["checkout", "-q", "--no-track", "-b", branch, start_point],
            repo,
            sink,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git checkout -b {branch} {start_point} failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Merge `origin/<merge_ref>` into what `repo` has checked out, always with
    /// a merge commit, as `identity` and with Git's own message for it. A
    /// missing `origin/<merge_ref>` is an error, and so is a conflict, which
    /// names the conflicting paths. Either leaves the clone as it was.
    pub fn merge_ref_logged(
        &self,
        repo: &Path,
        merge_ref: &str,
        identity: &CommitIdentity,
        sink: &mut dyn GitFrontend,
    ) -> Result<MergeRefOutcome, EngineError> {
        if self
            .try_remote_ref_sha(repo, "origin", merge_ref)?
            .is_none()
        {
            return Err(EngineError::Git(format!(
                "merge ref '{merge_ref}' does not exist on origin"
            )));
        }
        let target = format!("refs/remotes/origin/{merge_ref}");
        self.require_host_merge(repo)?;
        let failed = |output: String| {
            EngineError::Git(format!("git merge {target} failed: {}", output.trim()))
        };
        let merge = Merge::open(self, repo, &target, "remote-tracking branch")?
            .ok_or_else(|| failed("not something we can merge".into()))?;
        let overrides = &identity.overrides;
        let merged = merge.commit(FastForward::Never, None, overrides, false, sink)?;
        merge::report(&merge, &merged, &format!("'origin/{merge_ref}'"), sink)?;
        match merged {
            Merged::Done { commit, .. } => Ok(MergeRefOutcome::Merged { sha: commit }),
            // Without a path, only Git's message says what the conflict is.
            Merged::Conflict { paths, output } if paths.is_empty() => Err(failed(output)),
            Merged::Conflict { paths, .. } => Err(EngineError::MergeRefConflict {
                merge_ref: merge_ref.to_string(),
                conflicting_paths: paths
                    .iter()
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect(),
            }),
            Merged::Refused { output, .. } => Err(failed(output)),
            Merged::AlreadyUpToDate | Merged::Staged { .. } | Merged::NoChanges => {
                Ok(MergeRefOutcome::AlreadyUpToDate)
            }
        }
    }

    /// Stage changes according to the repository's Git ignore rules, then commit
    /// with `message` as `identity` if anything is staged. No changes is
    /// `NothingToCommit`, not an error.
    pub fn commit_all_with_identity_logged(
        &self,
        repo: &Path,
        message: &str,
        identity: &CommitIdentity,
        sink: &mut dyn GitFrontend,
    ) -> Result<CommitAllOutcome, EngineError> {
        let commit = Commit {
            stage_all: true,
            overrides: &identity.overrides,
            args: &["commit", "-m", message],
            empty_merge: false,
            parent: None,
        };
        match self.commit_live(repo, commit, sink)? {
            CommitResult::Nothing { .. } => return Ok(CommitAllOutcome::NothingToCommit),
            result => result.into_result()?,
        }
        Ok(CommitAllOutcome::Committed {
            sha: self.head_sha(repo)?,
        })
    }

    /// `git push -u <remote> HEAD:<branch>` in `repo` with `GIT_TERMINAL_PROMPT=0`,
    /// so a missing credential fails fast with git's stderr. Never `--force`.
    /// Returns the sha that was pushed.
    pub fn push_upstream_logged(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<String, EngineError> {
        let refspec = format!("HEAD:refs/heads/{branch}");
        let args = ["push", "-u", remote, refspec.as_str()];
        let output = run_git_logged_env(
            &self.env,
            &args,
            repo,
            &[("GIT_TERMINAL_PROMPT", "0")],
            sink,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EngineError::Git(format!(
                "git push -u {remote} HEAD:refs/heads/{branch} failed: {}",
                stderr.trim()
            )));
        }
        self.head_sha(repo)
    }
}

/// Parse `git status --porcelain` output into `(path, change)` pairs.
pub fn parse_porcelain_status(stdout: &str) -> Vec<(String, GitFileChangeType)> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        // Porcelain v1 lines are `XY<space>PATH`: two status columns, a
        // separator space, then the path. Anything shorter is malformed.
        if line.len() < 4 {
            continue;
        }
        let code = &line[..2];
        let rest = &line[3..];
        let path = rename_target(rest);
        let change = if code == "??" {
            GitFileChangeType::Added
        } else if code.contains('D') {
            GitFileChangeType::Deleted
        } else {
            GitFileChangeType::Modified
        };
        out.push((path, change));
    }
    out
}

/// Resolve a porcelain rename entry (`old -> new`) to its destination path.
fn rename_target(rest: &str) -> String {
    match rest.rfind(" -> ") {
        Some(idx) => rest[idx + 4..].to_string(),
        None => rest.to_string(),
    }
}

/// Parse `git diff --numstat HEAD` output into per-file entries.
pub fn parse_numstat(stdout: &str) -> Vec<NumstatEntry> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(a), Some(d), Some(p)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let added = if a == "-" { None } else { a.parse().ok() };
        let removed = if d == "-" { None } else { d.parse().ok() };
        out.push(NumstatEntry {
            path: resolve_numstat_path(p),
            added,
            removed,
        });
    }
    out
}

/// Resolve a numstat rename path. Handles the two git forms:
/// `prefix{old => new}suffix` and the bare `old => new`.
fn resolve_numstat_path(raw: &str) -> String {
    if let (Some(open), Some(close)) = (raw.find('{'), raw.find('}')) {
        if open < close {
            let prefix = &raw[..open];
            let inner = &raw[open + 1..close];
            let suffix = &raw[close + 1..];
            let new_part = inner
                .split("=>")
                .nth(1)
                .map(str::trim)
                .unwrap_or_else(|| inner.trim());
            return format!("{prefix}{new_part}{suffix}");
        }
    }
    if raw.contains("=>") {
        if let Some(new_part) = raw.split("=>").nth(1) {
            return new_part.trim().to_string();
        }
    }
    raw.to_string()
}

/// Combine porcelain change-types, numstat line counts, and pre-counted
/// untracked-file line totals into a [`GitDiffSummary`].
pub fn build_summary(
    porcelain: &[(String, GitFileChangeType)],
    numstat: &[NumstatEntry],
    untracked_lines: &HashMap<String, u32>,
) -> GitDiffSummary {
    let mut files = Vec::new();
    let mut added = 0u32;
    let mut removed = 0u32;

    for (path, change) in porcelain {
        let (file_added, file_removed, binary) =
            if let Some(entry) = numstat.iter().find(|n| &n.path == path) {
                match (entry.added, entry.removed) {
                    (Some(a), Some(r)) => (a, r, false),
                    // A `-` in either column means git treated it as binary.
                    _ => (0, 0, true),
                }
            } else if let Some(&count) = untracked_lines.get(path) {
                (count, 0, false)
            } else {
                (0, 0, false)
            };

        added = added.saturating_add(file_added);
        removed = removed.saturating_add(file_removed);
        files.push(GitFileEntry {
            path: path.clone(),
            change: *change,
            added: file_added,
            removed: file_removed,
            binary,
        });
    }

    GitDiffSummary {
        branch: None,
        files,
        added,
        removed,
    }
}

/// The output of one read-only query, which has to succeed.
fn query(private: &PrivateIndex, args: &[&str]) -> Result<String, EngineError> {
    let output = private.output(args)?;
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn repo_relative_file_path(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    if rel.is_absolute() {
        return None;
    }
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }
    Some(root.join(rel))
}

/// Count the lines in an untracked file. Missing/unreadable files count as 0.
/// `path` canonicalized, or `path` as given when it cannot be (missing,
/// unreadable). Used to key worktrees on the canonical git root.
fn canonical_or_given(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn count_file_lines(path: &Path) -> u32 {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        _ => return 0,
    }
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).lines().count() as u32,
        Err(_) => 0,
    }
}

impl GitRootResolver for GitEngine {
    fn resolve(&self, working_dir: &Path) -> Result<PathBuf, DataError> {
        match self.resolve_root(working_dir) {
            Ok(p) => Ok(p),
            Err(EngineError::Data(d)) => Err(d),
            Err(e) => Err(DataError::GitRootResolution {
                working_dir: working_dir.to_path_buf(),
                message: e.to_string(),
            }),
        }
    }
}

/// The value printed by a successful `git config --get`, `None` when the key
/// is unset (exit 1) or empty.
fn config_output_value(output: &std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn validate_identity_value(key: &str, value: &str) -> Result<(), EngineError> {
    if value.trim().is_empty() {
        return Err(EngineError::Git(format!("{key} must not be empty")));
    }
    if value.chars().any(char::is_control) {
        return Err(EngineError::Git(format!(
            "{key} must not contain newlines or control characters"
        )));
    }
    if value.starts_with('-') {
        return Err(EngineError::Git(format!("{key} must not start with '-'")));
    }
    Ok(())
}

/// Remove credentials embedded in a remote URL before it is displayed or
/// stored: `https://user:token@host/x` → `https://host/x`; for other schemes
/// only a password is removed (`ssh://git:pw@host` → `ssh://git@host`); query
/// strings and fragments are dropped. scp-style `user@host:path` carries no
/// password and is returned unchanged.
pub fn strip_url_credentials(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let tail = tail.split(['?', '#']).next().unwrap_or_default();
    let authority = match authority.rsplit_once('@') {
        None => authority.to_string(),
        Some((userinfo, host)) => {
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                host.to_string()
            } else {
                let user = userinfo.split(':').next().unwrap_or_default();
                if user.is_empty() {
                    host.to_string()
                } else {
                    format!("{user}@{host}")
                }
            }
        }
    };
    format!("{scheme}://{authority}{tail}")
}

/// The git queries the workflow-prerequisite preflight makes. `GitEngine` is
/// the production implementation; tests inject a fake. The preflight's
/// `sources.rs` re-exports this trait rather than declaring its own.
pub trait GitProbeSource: Send + Sync {
    fn local_identity(&self, repo: &Path) -> Result<GitIdentity, EngineError>;
    fn host_identity(&self) -> Result<GitIdentity, EngineError>;
    /// Credential-free URL ([`strip_url_credentials`]); `None` when unset.
    fn remote_url(&self, repo: &Path, remote: &str) -> Result<Option<String>, EngineError>;
    /// A failed Git query is an error, never "detached" or "absent".
    fn try_is_detached_head(&self, repo: &Path) -> Result<bool, EngineError>;
    fn try_current_branch(&self, repo: &Path) -> Result<Option<String>, EngineError>;
    fn try_branch_upstream(&self, repo: &Path, branch: &str)
        -> Result<Option<String>, EngineError>;
}

impl GitProbeSource for GitEngine {
    fn local_identity(&self, repo: &Path) -> Result<GitIdentity, EngineError> {
        GitEngine::local_identity(self, repo)
    }
    fn host_identity(&self) -> Result<GitIdentity, EngineError> {
        GitEngine::host_identity(self)
    }
    fn remote_url(&self, repo: &Path, remote: &str) -> Result<Option<String>, EngineError> {
        self.remote_url_redacted(repo, remote)
    }
    fn try_is_detached_head(&self, repo: &Path) -> Result<bool, EngineError> {
        GitEngine::try_is_detached_head(self, repo)
    }
    fn try_current_branch(&self, repo: &Path) -> Result<Option<String>, EngineError> {
        GitEngine::try_current_branch(self, repo)
    }
    fn try_branch_upstream(
        &self,
        repo: &Path,
        branch: &str,
    ) -> Result<Option<String>, EngineError> {
        GitEngine::try_branch_upstream(self, repo, branch)
    }
}

// Unit tier: parsers, argv shapes and decisions over fabricated git output.
// Everything that runs real `git` is in `tests/component/engine/git.rs`.
