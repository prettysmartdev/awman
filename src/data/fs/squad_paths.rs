//! `SquadPaths` — storage root for the squad daemon.
//!
//! Same shape and env precedence as `ApiPaths::from_env`, rooted at
//! `$HOME/.awman/squad` with an `AWMAN_SQUAD_ROOT` override. Exposes a
//! `daemon()` accessor (key stem `squad_key`) and a validated, persistent
//! per-task context directory.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::data::config::env::{Env, EnvSnapshot};
use crate::data::error::DataError;
use crate::data::fs::daemon_paths::DaemonPaths;
use crate::data::fs::path_guard::validate_under_root;

mod image_context;
pub use image_context::{
    LegacyCopy, LegacyKind, LegacyRecipePlan, LegacyRefusal, TaskImageContext, TaskImageState,
    MAX_LEGACY_INPUT_BYTES, MAX_LEGACY_INPUT_FILES, PROJECT_RECIPE, TASK_IMAGE_STATE_FILE,
};

/// Subdirectory under the data home that hosts squad state.
pub const SQUAD_SUBDIR: &str = "squad";

/// Subdirectory holding per-task context directories.
const TASKS_SUBDIR: &str = "tasks";

/// Subdirectory holding per-task container image build logs.
const BUILDS_SUBDIR: &str = "builds";

/// Resolves every path under the squad storage root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadPaths {
    root: PathBuf,
    data_root: PathBuf,
}

impl SquadPaths {
    /// Build `SquadPaths` rooted at an explicit directory.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            data_root: root.clone(),
            root,
        }
    }

    /// Resolve from the current process environment.
    pub fn from_process_env() -> Result<Self, DataError> {
        Self::from_env(&Env::from_process())
    }

    /// Resolve from a supplied env snapshot.
    ///
    /// `<data home>/squad` (see [`crate::data::fs::data_paths`]).
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: crate::data::fs::data_paths::data_home(env)?.join(SQUAD_SUBDIR),
            data_root: crate::data::fs::data_paths::DataPaths::from_env(env)?
                .root()
                .to_path_buf(),
        })
    }

    /// The squad root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The unified daemon owns the process identity for these paths.
    pub fn daemon(&self) -> DaemonPaths {
        crate::data::fs::data_paths::DataPaths::at_root(&self.data_root).daemon()
    }

    /// Directory holding per-task context directories.
    pub fn tasks_dir(&self) -> PathBuf {
        self.root.join(TASKS_SUBDIR)
    }

    /// The persistent workspace directory for one task:
    /// `<root>/tasks/<name>/workspace/`. The user-influenced `<name>` component
    /// is validated to stay under the tasks root (a crafted `name` cannot
    /// escape via `..`); the fixed `workspace` leaf is appended afterwards.
    ///
    /// These directories are `context(global)`-style — created once per
    /// task and never recreated per run.
    pub fn task_dir(&self, name: &str) -> Result<PathBuf, DataError> {
        let base = self.tasks_dir().join(name);
        validate_under_root(
            &self.tasks_dir(),
            &base,
            "task directory must reside under the squad tasks root",
        )?;
        Ok(crate::data::checkout_paths::squad_workspace_path(&base))
    }

    /// The task-scoped config file for one task:
    /// `<root>/tasks/<name>/config.json`. A sibling of the task's `workspace/`
    /// directory, guarded exactly as [`task_dir`] is, and carrying the same
    /// document shape as `~/.awman/config.json` and `GITROOT/.awman/config.json`
    /// — of which only the `squad` block means anything for a task (WI 0110).
    ///
    /// The file is optional: a task without one inherits the global `squad`
    /// block unchanged.
    ///
    /// [`task_dir`]: SquadPaths::task_dir
    pub fn task_config_file(&self, name: &str) -> Result<PathBuf, DataError> {
        let base = self.tasks_dir().join(name);
        validate_under_root(
            &self.tasks_dir(),
            &base,
            "task directory must reside under the squad tasks root",
        )?;
        Ok(base.join(crate::data::config::file::CONFIG_FILENAME))
    }

    /// Directory holding per-task container image build logs.
    pub fn builds_dir(&self) -> PathBuf {
        self.root.join(BUILDS_SUBDIR)
    }

    /// The image build-log directory for one task:
    /// `<root>/builds/<name>/`. Validated the same way as [`task_dir`]
    /// (a crafted `name` cannot escape via `..`).
    ///
    /// [`task_dir`]: SquadPaths::task_dir
    pub fn task_builds_dir(&self, name: &str) -> Result<PathBuf, DataError> {
        let base = self.builds_dir().join(name);
        validate_under_root(
            &self.builds_dir(),
            &base,
            "build-log directory must reside under the squad builds root",
        )?;
        Ok(base)
    }

    /// Create (idempotently) the file a task's image build streams into, and
    /// return it with its path.
    ///
    /// `seq` distinguishes the images built within one run. Layer 0 owns the
    /// name and the create, so the evaluator no longer composes a filename
    /// and calls `File::create` itself (F-47).
    pub fn build_log(
        &self,
        task: &str,
        run_id: &str,
        seq: u32,
    ) -> Result<(PathBuf, std::fs::File), DataError> {
        let dir = self.task_builds_dir(task)?;
        std::fs::create_dir_all(&dir).map_err(|error| DataError::io(&dir, error))?;
        let path = dir.join(format!("{run_id}-{seq}.log"));
        let file = std::fs::File::create(&path).map_err(|error| DataError::io(&path, error))?;
        Ok((path, file))
    }

    /// Open the daemon's log file for reading. `Ok(None)` when it does not
    /// exist yet — a daemon that has not started, or has not logged.
    pub fn open_daemon_log(&self) -> Result<Option<std::fs::File>, DataError> {
        let path = self.daemon().log_file();
        match std::fs::File::open(&path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DataError::io(&path, error)),
        }
    }

    /// Create the root directory (and parents) on disk.
    pub fn ensure_root(&self) -> Result<(), DataError> {
        std::fs::create_dir_all(&self.root).map_err(|e| DataError::io(&self.root, e))
    }
}

// ─── Run logs ────────────────────────────────────────────────────────────────

/// Something that stopped a run-log file from being opened.
///
/// The two arms are distinguished because they mean different things to an
/// operator: a refused name is a runtime handing us something we will not
/// treat as a filename; an I/O failure is the disk.
#[derive(Debug, thiserror::Error)]
pub enum SquadRunLogError {
    #[error("refused unsafe run-log filename {name:?}")]
    UnsafeName { name: String },

    #[error(transparent)]
    Io(#[from] DataError),
}

/// The on-disk layout of one squad run's logs.
///
/// Mirrors [`CommandLogWriter`]: every filename, header line and traversal
/// guard for a run directory lives here, so no higher layer opens a run log
/// itself. The directory is created by the scheduler before evaluation is
/// dispatched; this type only writes inside it.
///
/// [`CommandLogWriter`]: crate::data::fs::api_command_log::CommandLogWriter
#[derive(Debug, Clone)]
pub struct SquadRunLogs {
    dir: PathBuf,
}

impl SquadRunLogs {
    /// Bind to a run directory. Nothing is created here.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The run directory these logs are written into.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the run directory the scheduler was supposed to create exists.
    pub fn is_prepared(&self) -> bool {
        self.dir.is_dir()
    }

    /// The `<step>` part of a phase-step log filename: the step description
    /// lower-cased, runs of anything outside `[a-z0-9]` collapsed to one `-`,
    /// trimmed, capped at 40 characters. Empty when nothing survives.
    pub fn step_log_slug(description: &str) -> String {
        let mut slug = String::new();
        let mut pending_dash = false;
        for ch in description.chars().flat_map(char::to_lowercase) {
            if ch.is_ascii_alphanumeric() {
                if pending_dash && !slug.is_empty() {
                    slug.push('-');
                }
                pending_dash = false;
                slug.push(ch);
            } else {
                pending_dash = true;
            }
            if slug.len() >= 40 {
                break;
            }
        }
        slug.truncate(40);
        while slug.ends_with('-') {
            slug.pop();
        }
        slug
    }

    /// `setup-3-clone-repo.log`, or `setup-3.log` when the slug is empty.
    pub fn step_log_file_name(phase: &str, index: usize, description: &str) -> String {
        let slug = Self::step_log_slug(description);
        if slug.is_empty() {
            format!("{phase}-{index}.log")
        } else {
            format!("{phase}-{index}-{slug}.log")
        }
    }

    /// Open (creating, appending) the log for a setup/teardown step and write
    /// its two header lines.
    pub fn open_step_log(
        &self,
        phase: &str,
        index: usize,
        description: &str,
    ) -> Result<SquadRunLog, SquadRunLogError> {
        let path = self
            .dir
            .join(Self::step_log_file_name(phase, index, description));
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| DataError::io(&path, error))?;
        let _ = writeln!(
            file,
            "# {phase} step {index}: {description}\n# started {}",
            awman_time::Utc::now().to_rfc3339()
        );
        let _ = file.flush();
        Ok(SquadRunLog { path, file })
    }

    /// Open (creating, appending) the per-container log `<name>.log`.
    ///
    /// squad's own container names come from a validated slug helper. A name
    /// that is not a single path component is refused rather than allowed to
    /// traverse out of the run directory, because the name reaches us from a
    /// container backend.
    pub fn open_container_log(
        &self,
        container_name: &str,
    ) -> Result<SharedSquadRunLog, SquadRunLogError> {
        if Path::new(container_name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(container_name)
        {
            return Err(SquadRunLogError::UnsafeName {
                name: container_name.to_string(),
            });
        }
        let path = self.dir.join(format!("{container_name}.log"));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| DataError::io(&path, error))?;
        Ok(SharedSquadRunLog {
            path,
            file: Arc::new(Mutex::new(file)),
        })
    }
}

/// One exclusively-owned open run-log file.
///
/// Every write flushes: a daemon crash can still lose bytes in the OS page
/// cache, but nothing is lost to an application-level buffer.
#[derive(Debug)]
pub struct SquadRunLog {
    path: PathBuf,
    file: File,
}

impl SquadRunLog {
    pub fn into_shared(self) -> SharedSquadRunLog {
        SharedSquadRunLog {
            path: self.path,
            file: Arc::new(Mutex::new(self.file)),
        }
    }

    /// Where this log is on disk, for the caller's own log lines.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one line. Best-effort, matching the run logger's contract that
    /// a step runs unlogged rather than not at all.
    pub fn write_line(&mut self, line: &str) {
        let _ = writeln!(self.file, "{line}");
        let _ = self.file.flush();
    }

    /// Flush and close, returning the path that was written.
    pub fn finish(mut self) -> PathBuf {
        let _ = self.file.flush();
        self.path
    }
}

/// A run-log file shared with the tasks draining a container's output.
#[derive(Debug, Clone)]
pub struct SharedSquadRunLog {
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl SharedSquadRunLog {
    /// Where this log is on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append raw bytes as they arrive from a container stream. Best-effort
    /// and flushed per chunk, so a reader tailing the file sees output live.
    pub fn write_bytes(&self, bytes: &[u8]) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(bytes);
            let _ = file.flush();
        }
    }
}
