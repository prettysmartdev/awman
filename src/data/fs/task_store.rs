//! SQLite persistence for squad tasks and their evaluation runs.
//!
//! This store is opened only by the squad daemon process. CLI and TUI code use
//! the command gateway instead of importing or constructing it directly.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use awman_time::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::data::config::file::ConfigFile as GlobalConfig;
use crate::data::error::DataError;
use crate::data::fs::config_file::write_config_file_atomically;
use crate::data::fs::SquadPaths;
pub use crate::data::ids::RunId;
use crate::data::ids::{TaskId, WorkerSessionId};
use crate::data::squad_task_editor::TaskSaveId;

/// A persisted scheduled squad task.
///
/// # Workspace semantics (WI 0106)
///
/// `repo_scope` is the task's **effective root** — the single host directory a
/// run is bound to — captured once when the task is created and never widened
/// or re-derived afterwards. It is one of:
///
/// * the durable per-task workspace `~/.awman/squad/tasks/<name>/workspace/`
///   ("Default Task Workspace"), which is a plain directory and *not* a git
///   repository; or
/// * a custom folder or repository the user chose ("Custom Folder / Repo").
///
/// `mount_scope` records which of those it is, and therefore whether a run may
/// use a git worktree:
///
/// * [`MountScope::GitRoot`] / [`MountScope::Cwd`] — the effective root was
///   inside a git repository at creation time, so every run is worktree-
///   isolated ([`Task::uses_worktree`] is `true`). The two variants differ only
///   in how much of that repository is mounted.
/// * [`MountScope::Directory`] — the effective root is a plain directory (the
///   default task workspace, or a custom folder that was not a git repository
///   at creation). It is mounted whole and directly; no worktree is created,
///   because there is no repository to branch one from.
///
/// Worktree usage is therefore derived from "was the effective task root a git
/// repository", **as evaluated at creation** — exactly like `mount_scope`'s
/// existing capture-once convention. If a custom repository is later deleted,
/// moved, or de-initialised, the run fails loudly at git-root resolution rather
/// than silently degrading to a direct mount.
///
/// Independently of which mode was chosen, the durable workspace directory is
/// always created and always mounted into the task's leader container at the
/// `context(workflow)` path, so a task has one task-scoped persistent location
/// for its whole lifetime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    #[serde(default)]
    pub prerequisites: Option<crate::data::config::workflows::PrerequisitePolicy>,
    pub id: TaskId,
    pub name: String,
    pub description: String,
    /// The task's effective root. See the type-level docs.
    pub repo_scope: PathBuf,
    /// What kind of root `repo_scope` is, and thus whether runs use a
    /// worktree. See the type-level docs.
    pub mount_scope: MountScope,
    /// Raw overlay specs (`dir()`, `ssh()`, `env()`, `skill()`) captured at
    /// creation, validated for syntax then, and merged additively with the
    /// global/repo/`AWMAN_OVERLAYS` sources at run time.
    pub overlays: Vec<String>,
    pub interval_secs: u64,
    pub status: TaskStatus,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub backoff_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_run_at: Option<DateTime<Utc>>,
    /// When `squad trigger` last asked for this task to be evaluated ahead of
    /// its schedule, if that request has not been honoured yet.
    ///
    /// The scheduler treats a pending request as "the interval has elapsed":
    /// it overrides the interval and any backoff, but not the three rules that
    /// are about whether an evaluation is possible at all — a paused task, or
    /// one whose previous run is still going, is not triggered. Cleared when
    /// the run it asked for opens, so a trigger fires exactly once.
    #[serde(default)]
    pub trigger_requested_at: Option<DateTime<Utc>>,
    /// Outcome of the most recent run, read alongside the task in the same
    /// query. Derived, never stored on the task row: `squad_runs` remains the
    /// only record of a run.
    ///
    /// It travels with the task because the two are always read together — the
    /// task grid shows every card's last-run outcome, and asking for run
    /// history once per card would be an N+1 over the daemon's HTTP surface.
    /// `None` means the task has never run.
    #[serde(default)]
    pub last_run_status: Option<RunStatus>,
    /// The [`RunPhase`] of the most recent run (WI 0105). Derived from the run
    /// row exactly like [`last_run_status`](Self::last_run_status), and only
    /// ever set while that status is [`RunStatus::Running`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_phase: Option<RunPhase>,
    /// Image tag reported by the latest run during image preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub building_image: Option<String>,
    /// Declared `env(NAME)` values the squad daemon has no value for (WI 0116).
    ///
    /// Derived, never stored — exactly like [`last_run_status`](Self::last_run_status),
    /// and for the same reason: the task grid marks every affected card, and
    /// asking the daemon per card would be an N+1 across its HTTP surface. The
    /// store always reads this as empty; the daemon's gateway fills it from
    /// `DaemonEnvState` on the way out.
    #[serde(default)]
    pub unmet_env: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Active,
    Paused,
}

impl TaskStatus {
    fn as_db(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
        }
    }

    fn from_db(value: &str) -> Result<Self, DataError> {
        match value {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            _ => Err(DataError::Other(format!(
                "invalid squad task status {value:?}"
            ))),
        }
    }
}

/// What kind of root a task's `repo_scope` is, captured once at creation.
///
/// This is the single source of truth for whether a run is worktree-isolated:
/// see [`Task`]'s type-level documentation and [`Task::uses_worktree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountScope {
    /// Inside a git repository; mount only the captured directory.
    Cwd,
    /// Inside a git repository; mount the whole git root.
    GitRoot,
    /// A plain directory that was not a git repository at creation — the
    /// durable default task workspace, or a custom folder the user kept after
    /// being warned it is not a repository root. Mounted whole and directly,
    /// with no worktree, because there is no repository to branch one from.
    Directory,
}

impl MountScope {
    fn as_db(self) -> &'static str {
        match self {
            Self::Cwd => "cwd",
            Self::GitRoot => "gitroot",
            Self::Directory => "directory",
        }
    }

    fn from_db(value: &str) -> Result<Self, DataError> {
        match value {
            "cwd" => Ok(Self::Cwd),
            "gitroot" => Ok(Self::GitRoot),
            "directory" => Ok(Self::Directory),
            _ => Err(DataError::Other(format!(
                "invalid squad mount scope {value:?}"
            ))),
        }
    }

    /// Whether a task with this scope resolves to a git repository, and
    /// therefore whether its runs are worktree-isolated.
    pub fn is_git_repo(self) -> bool {
        !matches!(self, Self::Directory)
    }
}

/// Which workspace a task is bound to, as chosen at creation.
///
/// This is the *request* shape: the gateway resolves it, once, into the
/// task's stored `repo_scope` + [`MountScope`] pair. It never appears on a
/// persisted [`Task`], because after creation there is only one answer — the
/// effective root — and re-deriving it per run is exactly what the
/// capture-once convention forbids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "path", rename_all = "lowercase")]
pub enum TaskWorkspace {
    /// The durable `~/.awman/squad/tasks/<name>/workspace/` directory. Created
    /// at task creation and never deleted, emptied, or replaced until the task
    /// itself is removed.
    #[default]
    Default,
    /// A folder or repository the user chose explicitly.
    Custom(PathBuf),
}

impl Task {
    pub fn with_prerequisites(
        mut self,
        prerequisites: Option<crate::data::config::workflows::PrerequisitePolicy>,
    ) -> Self {
        self.prerequisites = prerequisites;
        self
    }
    /// Whether this task's runs are worktree-isolated.
    ///
    /// Derived from the effective task root's kind as captured at creation —
    /// never re-derived from the filesystem per run. A custom repository that
    /// disappears between runs fails loudly at git-root resolution instead of
    /// quietly becoming a direct mount.
    pub fn uses_worktree(&self) -> bool {
        self.mount_scope.is_git_repo()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    NotTriggered,
    WorkflowExecuted,
    Failed,
    Interrupted,
    /// Stopped by `squad cancel` while it was in progress.
    Canceled,
}

impl RunStatus {
    fn as_db(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotTriggered => "not_triggered",
            Self::WorkflowExecuted => "workflow_executed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Canceled => "canceled",
        }
    }

    fn from_db(value: &str) -> Result<Self, DataError> {
        match value {
            "running" => Ok(Self::Running),
            "not_triggered" => Ok(Self::NotTriggered),
            "workflow_executed" => Ok(Self::WorkflowExecuted),
            "failed" => Ok(Self::Failed),
            "interrupted" => Ok(Self::Interrupted),
            "canceled" => Ok(Self::Canceled),
            _ => Err(DataError::Other(format!(
                "invalid squad run status {value:?}"
            ))),
        }
    }
}

/// What an in-flight run is doing right now, alongside [`RunStatus::Running`]
/// (WI 0105).
///
/// A phase is never a status: a run with a phase is still `running`, so
/// current-run lookup, cancellation, attach admission and orphan recovery do
/// not need to know about it. Only a running run has one; finishing or
/// reconciling a run clears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    /// A container image the run needs is actually being built. Reusing an
    /// installed image is never this phase.
    Building,
}

impl RunPhase {
    fn as_db(self) -> &'static str {
        match self {
            Self::Building => "building",
        }
    }

    /// `NULL` (not in a phase, or a row written before the column existed) and
    /// a name written by a newer binary both read as no phase: the phase only
    /// refines `running`, so not knowing it is never an error.
    fn from_db(value: Option<&str>) -> Option<Self> {
        match value {
            Some("building") => Some(Self::Building),
            _ => None,
        }
    }
}

/// Terminal detail supplied when a run finishes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDetail {
    pub workflow_path: Option<PathBuf>,
    pub workflow_state_path: Option<PathBuf>,
    pub error: Option<String>,
    /// The `reason` the leader gave in its verdict file, when it gave one.
    pub reason: Option<String>,
}

/// The mutable columns of a task, as a partial write (WI 0110).
///
/// Every field means "leave this column alone" when `None`. `agent` and
/// `model` are nullable columns, so they take an extra level: `Some(None)`
/// clears the column, `Some(Some(v))` sets it.
///
/// The immutable columns are absent on purpose — `name`, `repo_scope` and
/// `mount_scope` are captured once at creation and define the task's identity
/// and isolation (see [`Task`]'s type-level docs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskUpdate {
    pub prerequisites: Option<crate::data::config::workflows::PrerequisitePolicy>,
    pub description: Option<String>,
    pub interval_secs: Option<u64>,
    pub agent: Option<Option<String>>,
    pub model: Option<Option<String>>,
    pub overlays: Option<Vec<String>>,
}

/// A persisted squad evaluation attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub task_id: TaskId,
    pub status: RunStatus,
    pub workflow_path: Option<PathBuf>,
    pub workflow_state_path: Option<PathBuf>,
    pub session_id: Option<WorkerSessionId>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    /// The `reason` the leader wrote alongside its verdict for this run.
    /// `None` when the run never reached a verdict or the leader gave none.
    #[serde(default)]
    pub reason: Option<String>,
    /// The declared `env(NAME)` values that had no value when this run opened
    /// (WI 0116 §4b, escalation point 3).
    ///
    /// Unlike [`Task::unmet_env`] this one *is* stored: it is the only place the
    /// information is retained historically, so a run that behaved oddly last
    /// Tuesday can still be explained. A run with unmet names proceeds — every
    /// existing task was created under the old silent-drop behaviour and some
    /// legitimately treat a variable as optional — so this is a record, never a
    /// gate.
    #[serde(default)]
    pub unmet_env: Vec<String>,
    /// What the run is doing while its status is [`RunStatus::Running`]
    /// (WI 0105). `None` for every finished run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<RunPhase>,
    /// The last image build started during this preparation, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub building_image: Option<String>,
    /// Why this run used an out-of-date image: a refresh failed and the
    /// previously installed one was kept (WI 0105). Several kept images are
    /// one per line. Kept after the run finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_warning: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSaveKind {
    Create,
    Update,
}

#[derive(Debug, Clone)]
pub struct TaskSaveJournal {
    pub save_id: TaskSaveId,
    pub task_name: String,
    pub kind: TaskSaveKind,
    pub prior_config: Option<String>,
}

/// How a run ended, while that could not be written to the database.
#[derive(Debug, Clone)]
struct UnsavedOutcome {
    run_id: RunId,
    task_id: TaskId,
    status: RunStatus,
    detail: RunDetail,
    finished_at: DateTime<Utc>,
}

/// SQLite-backed task store. The squad daemon is its only constructor.
pub struct TaskStore {
    /// Outcomes from [`settle_run`](Self::settle_run) that are not in the
    /// database yet, oldest first. Reads show them in place of the `running`
    /// rows, which stay until a later write works and keep the task from being
    /// evaluated again. Lost with the process: a restart then finds the row
    /// `running` and reconciles it.
    unsaved: Mutex<Vec<UnsavedOutcome>>,
    definition_lock: std::sync::Arc<Mutex<()>>,
    conn: std::sync::Arc<Mutex<Connection>>,
}

impl TaskStore {
    /// A cheap invalidation hint for live readers. A shared database can
    /// also invalidate us on unrelated writes. Never stall a relay on SQL.
    pub fn change_counter(&self) -> Option<u64> {
        self.conn.try_lock().ok().map(|conn| conn.total_changes())
    }

    /// Open the shared database file and enable WAL. Opening performs no schema
    /// work: the daemon startup order is `open` → [`migrate`](Self::migrate) →
    /// `reconcile_orphaned_runs`, so the migration step is separately callable
    /// and separately testable. Call this only from the squad daemon.
    pub fn open(db_file: &Path) -> Result<Self, DataError> {
        let parent = db_file.parent().ok_or_else(|| {
            DataError::Other(format!(
                "database path has no parent: {}",
                db_file.display()
            ))
        })?;
        std::fs::create_dir_all(parent).map_err(|e| DataError::io(parent, e))?;
        let conn = Connection::open(db_file)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        Ok(Self {
            unsaved: Default::default(),
            definition_lock: Default::default(),
            conn: std::sync::Arc::new(Mutex::new(conn)),
        })
    }
    pub(crate) fn from_connection(conn: std::sync::Arc<Mutex<Connection>>) -> Self {
        Self {
            unsaved: Default::default(),
            conn,
            definition_lock: Default::default(),
        }
    }

    /// Create (idempotently) a task's durable workspace directory.
    ///
    /// Every task has one, whichever workspace mode it is bound to: a
    /// custom-directory task's runs still mount this as a context overlay so
    /// task-scoped persistent data survives across runs. Created once and
    /// never deleted, emptied or replaced until the task is removed.
    ///
    /// Layer 0 owns the create (F-47); the caller supplies a path that came
    /// from `SquadPaths::task_dir`, which has already validated the
    /// user-influenced name against the tasks root.
    pub fn ensure_workspace(dir: &Path) -> Result<(), DataError> {
        std::fs::create_dir_all(dir).map_err(|error| DataError::io(dir, error))
    }

    /// Write a task's own `config.json`.
    ///
    /// The document is a whole task-scope [`crate::data::config::ConfigFile`], so the file the daemon writes and the file a user may hand-edit
    /// are the same shape, parsed by the same loader.
    pub fn write_config(path: &Path, config: &GlobalConfig) -> Result<(), DataError> {
        let body = serde_json::to_string_pretty(config)
            .map_err(|source| DataError::ConfigSerialize { source })?;
        // Published by rename: the scheduler re-reads this file every tick.
        write_config_file_atomically(path, &body)
    }

    /// Remove a task's own `config.json`. A file that is already absent is a
    /// success: "no task config" has exactly one on-disk representation, and
    /// a task that gives up its pool goes back to inheriting the global one.
    pub fn remove_config(path: &Path) -> Result<(), DataError> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(DataError::io(path, error)),
        }
    }

    /// Apply squad's schema. Idempotent: every statement is
    /// `CREATE ... IF NOT EXISTS` or an add-column-if-missing, so re-running it
    /// against an already-migrated database is a no-op.
    pub fn migrate(&self) -> Result<(), DataError> {
        Self::migrate_conn(&self.lock())
    }

    fn migrate_conn(conn: &Connection) -> Result<(), DataError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS squad_tasks (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL,
                repo_scope TEXT NOT NULL,
                mount_scope TEXT NOT NULL,
                overlays TEXT,
                interval_secs INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                agent TEXT,
                model TEXT,
                backoff_until TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_run_at TEXT
            );

            CREATE TABLE IF NOT EXISTS squad_runs (
                id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL REFERENCES squad_tasks(id),
                status TEXT NOT NULL,
                workflow_path TEXT,
                workflow_state_path TEXT,
                session_id TEXT,
                started_at TEXT NOT NULL,
                finished_at TEXT,
                error TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_squad_runs_task
            ON squad_runs(task_id, started_at DESC);",
        )?;
        Self::add_column_if_missing(conn, "squad_runs", "workflow_state_path", "TEXT")?;
        // Overlay specs are stored as a JSON array of the raw spec strings —
        // the same text `--overlay` accepts — so the column round-trips a
        // `Vec<String>` without inventing a delimiter that a spec could
        // contain. `NULL` (a row written before this column existed) decodes
        // to an empty list.
        Self::add_column_if_missing(conn, "squad_tasks", "overlays", "TEXT")?;
        Self::add_column_if_missing(conn, "squad_tasks", "prerequisites", "TEXT")?;
        // Set by `squad trigger` and cleared the moment the run it asked for
        // opens (`start_run`). It is a *request*, not a schedule: it survives
        // a daemon restart, so a task triggered while the daemon was down is
        // still evaluated when it comes back.
        Self::add_column_if_missing(conn, "squad_tasks", "trigger_requested_at", "TEXT")?;
        // The env() names that had no value when the run opened, as a JSON
        // array of names — never values. `NULL` (a row written before this
        // column existed) decodes to an empty list, so an upgraded database
        // reports "nothing known to be missing" rather than an error.
        Self::add_column_if_missing(conn, "squad_runs", "unmet_env", "TEXT")?;
        // The leader verdict's free-text `reason`. `NULL` for rows written
        // before this column existed and for runs that never reached a verdict.
        Self::add_column_if_missing(conn, "squad_runs", "reason", "TEXT")?;
        // WI 0105: the in-flight phase of a running run, and the stale-image
        // warning a run keeps. `NULL` for every row written before them.
        Self::add_column_if_missing(conn, "squad_runs", "phase", "TEXT")?;
        Self::add_column_if_missing(conn, "squad_runs", "building_image", "TEXT")?;
        Self::add_column_if_missing(conn, "squad_runs", "image_warning", "TEXT")?;
        Self::add_column_if_missing(conn, "squad_tasks", "definition_save_id", "TEXT")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS squad_task_saves (
            save_id TEXT PRIMARY KEY,
            task_name TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL,
            prior_config TEXT,
            created_at TEXT NOT NULL
        );",
        )?;
        crate::data::fs::schema_version::migrate_ids(conn)?;
        Ok(())
    }

    fn add_column_if_missing(
        conn: &Connection,
        table: &str,
        column: &str,
        decl: &str,
    ) -> Result<(), DataError> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? == column {
                return Ok(());
            }
        }
        drop(rows);
        drop(stmt);
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("task store mutex poisoned")
    }

    pub fn definition_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.definition_lock
            .lock()
            .expect("task definition mutex poisoned")
    }

    pub fn create(&self, task: &Task) -> Result<(), DataError> {
        let _guard = self.definition_guard();
        self.commit_task_create(task, &TaskSaveId::new())
    }

    /// Caller holds the definition guard.
    pub fn commit_task_create(&self, task: &Task, save_id: &TaskSaveId) -> Result<(), DataError> {
        let interval_secs = i64::try_from(task.interval_secs).map_err(|_| {
            DataError::Other(format!(
                "task interval_secs {} exceeds SQLite's signed integer range",
                task.interval_secs
            ))
        })?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let result = tx.execute(
            "INSERT INTO squad_tasks
             (id, name, description, repo_scope, mount_scope, overlays, interval_secs, status, agent, model,
              backoff_until, created_at, updated_at, last_run_at, prerequisites, definition_save_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                task.id,
                task.name,
                task.description,
                task.repo_scope.to_string_lossy(),
                task.mount_scope.as_db(),
                encode_overlays(&task.overlays)?,
                interval_secs,
                task.status.as_db(),
                task.agent,
                task.model,
                timestamp_opt(task.backoff_until),
                timestamp(task.created_at),
                timestamp(task.updated_at),
                timestamp_opt(task.last_run_at),
                encode_prerequisites(task.prerequisites.as_ref())?,
                save_id.to_string(),
            ],
        );
        match result {
            Ok(_) => {
                tx.execute(
                    "DELETE FROM squad_task_saves WHERE save_id = ?1",
                    [save_id.to_string()],
                )?;
                tx.commit()?;
                Ok(())
            }
            Err(error) if is_unique_name_violation(&error) => Err(DataError::Other(format!(
                "a task named {:?} already exists",
                task.name
            ))),
            Err(error) => Err(DataError::Sqlite(error)),
        }
    }

    pub fn get(&self, name: &str) -> Result<Option<Task>, DataError> {
        let conn = self.lock();
        let task = Self::read_task(&conn, "name", name)?;
        Ok(task.map(|task| self.with_unsaved_status(task)))
    }

    pub fn get_by_id(&self, id: &TaskId) -> Result<Option<Task>, DataError> {
        let conn = self.lock();
        let task = Self::read_task(&conn, "id", id.as_str())?;
        Ok(task.map(|task| self.with_unsaved_status(task)))
    }

    pub fn task_by_save_id(&self, save_id: &TaskSaveId) -> Result<Option<Task>, DataError> {
        Self::read_task(&self.lock(), "definition_save_id", &save_id.to_string())
    }

    // Column names are fixed by the three callers above.
    fn read_task(conn: &Connection, column: &str, value: &str) -> Result<Option<Task>, DataError> {
        let raw = conn
            .query_row(
                &format!("SELECT id, name, description, repo_scope, mount_scope, overlays, interval_secs, status, agent, model,
                        backoff_until, created_at, updated_at, last_run_at, trigger_requested_at,
                        (SELECT r.status FROM squad_runs r
                          WHERE r.task_id = squad_tasks.id
                          ORDER BY r.started_at DESC LIMIT 1), prerequisites,
                        (SELECT r.phase FROM squad_runs r
                          WHERE r.task_id = squad_tasks.id
                          ORDER BY r.started_at DESC LIMIT 1),
                        (SELECT r.building_image FROM squad_runs r
                          WHERE r.task_id = squad_tasks.id
                          ORDER BY r.started_at DESC LIMIT 1)
                 FROM squad_tasks WHERE {column} = ?1"),
                [value],
                task_from_row,
            )
            .optional()?;
        raw.map(task_from_raw).transpose()
    }

    fn unsaved(&self) -> std::sync::MutexGuard<'_, Vec<UnsavedOutcome>> {
        self.unsaved
            .lock()
            .expect("unsaved outcomes mutex poisoned")
    }

    /// A task cannot start a run while its last one is unsaved, so an unsaved
    /// outcome of the task is always the one of its latest run.
    fn with_unsaved_status(&self, mut task: Task) -> Task {
        if task.last_run_status == Some(RunStatus::Running) {
            if let Some(outcome) = self.unsaved().iter().find(|o| o.task_id == task.id) {
                task.last_run_status = Some(outcome.status);
                task.last_run_phase = None;
                task.building_image = None;
            }
        }
        task
    }

    fn with_unsaved_outcome(&self, mut run: Run) -> Run {
        if run.status == RunStatus::Running {
            if let Some(outcome) = self.unsaved().iter().find(|o| o.run_id == run.id) {
                run.status = outcome.status;
                run.finished_at = Some(outcome.finished_at);
                run.error.clone_from(&outcome.detail.error);
                run.reason.clone_from(&outcome.detail.reason);
                run.workflow_path = outcome.detail.workflow_path.clone().or(run.workflow_path);
                run.workflow_state_path = outcome
                    .detail
                    .workflow_state_path
                    .clone()
                    .or(run.workflow_state_path);
                run.phase = None;
                run.building_image = None;
            }
        }
        run
    }

    pub fn list(&self) -> Result<Vec<Task>, DataError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            // The latest run's status rides along in the same statement: the
            // task grid needs it for every card, and one query per card would
            // be an N+1 across the daemon's HTTP surface.
            "SELECT id, name, description, repo_scope, mount_scope, overlays, interval_secs, status, agent, model,
                    backoff_until, created_at, updated_at, last_run_at, trigger_requested_at,
                    (SELECT r.status FROM squad_runs r
                      WHERE r.task_id = squad_tasks.id
                      ORDER BY r.started_at DESC LIMIT 1), prerequisites,
                    (SELECT r.phase FROM squad_runs r
                      WHERE r.task_id = squad_tasks.id
                      ORDER BY r.started_at DESC LIMIT 1),
                    (SELECT r.building_image FROM squad_runs r
                      WHERE r.task_id = squad_tasks.id
                      ORDER BY r.started_at DESC LIMIT 1)
             FROM squad_tasks ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], task_from_row)?;
        Ok(collect_tasks(rows)?
            .into_iter()
            .map(|task| self.with_unsaved_status(task))
            .collect())
    }

    /// Apply an edit to one task, returning it as it now stands (`None` when
    /// no task by that name exists).
    ///
    /// Only the columns the request actually carries are changed; `updated_at`
    /// always is. Writing every mutable column from an already-read row — rather
    /// than assembling a partial `UPDATE` per call — keeps one statement to
    /// reason about and makes "leave alone" and "set to this" the same code
    /// path.
    pub fn update(&self, name: &str, req: &TaskUpdate) -> Result<Option<Task>, DataError> {
        let _guard = self.definition_guard();
        let Some(existing) = self.get(name)? else {
            return Ok(None);
        };
        self.commit_task_update(&existing.id, req, &TaskSaveId::new())
    }

    /// Caller holds the definition guard.
    pub fn commit_task_update(
        &self,
        id: &TaskId,
        req: &TaskUpdate,
        save_id: &TaskSaveId,
    ) -> Result<Option<Task>, DataError> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let Some(existing) = Self::read_task(&tx, "id", id.as_str())? else {
            return Ok(None);
        };
        let description = req
            .description
            .clone()
            .unwrap_or_else(|| existing.description.clone());
        let interval_secs = req.interval_secs.unwrap_or(existing.interval_secs);
        let interval_secs = i64::try_from(interval_secs).map_err(|_| {
            DataError::Other(format!(
                "task interval_secs {interval_secs} exceeds SQLite's signed integer range"
            ))
        })?;
        // `Some(None)` clears the column; `None` leaves whatever is stored.
        let agent = match &req.agent {
            Some(value) => value.clone(),
            None => existing.agent.clone(),
        };
        let model = match &req.model {
            Some(value) => value.clone(),
            None => existing.model.clone(),
        };
        let overlays = req
            .overlays
            .clone()
            .unwrap_or_else(|| existing.overlays.clone());
        tx.execute(
            "UPDATE squad_tasks
                 SET description = ?1, interval_secs = ?2, agent = ?3, model = ?4,
                     overlays = ?5, updated_at = ?6, prerequisites = ?8, definition_save_id = ?9
                 WHERE id = ?7",
            params![
                description,
                interval_secs,
                agent,
                model,
                encode_overlays(&overlays)?,
                timestamp(
                    Utc::now().max(existing.updated_at + awman_time::Duration::milliseconds(1))
                ),
                id,
                encode_prerequisites(
                    req.prerequisites
                        .as_ref()
                        .or(existing.prerequisites.as_ref())
                )?,
                save_id.to_string(),
            ],
        )?;
        let updated = Self::read_task(&tx, "id", id.as_str())?;
        tx.execute(
            "DELETE FROM squad_task_saves WHERE save_id = ?1",
            [save_id.to_string()],
        )?;
        tx.commit()?;
        Ok(updated.map(|task| self.with_unsaved_status(task)))
    }

    pub fn begin_definition_save(&self, journal: &TaskSaveJournal) -> Result<(), DataError> {
        self.lock().execute(
            "INSERT INTO squad_task_saves (save_id, task_name, kind, prior_config, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![journal.save_id.to_string(), journal.task_name, match journal.kind { TaskSaveKind::Create => "create", TaskSaveKind::Update => "update" }, journal.prior_config, timestamp(Utc::now())],
        )?;
        Ok(())
    }

    pub fn abort_definition_save(&self, save_id: &TaskSaveId) -> Result<(), DataError> {
        self.lock().execute(
            "DELETE FROM squad_task_saves WHERE save_id = ?1",
            [save_id.to_string()],
        )?;
        Ok(())
    }

    pub fn pending_definition_saves(&self) -> Result<Vec<TaskSaveJournal>, DataError> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT save_id, task_name, kind, prior_config FROM squad_task_saves")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?,
                row.get(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, task_name, kind, prior_config) = row?;
            let save_id = serde_json::from_value(serde_json::Value::String(id))
                .map_err(|error| DataError::Other(error.to_string()))?;
            let kind = match kind.as_str() {
                "create" => TaskSaveKind::Create,
                "update" => TaskSaveKind::Update,
                _ => return Err(DataError::Other("invalid task save journal kind".into())),
            };
            Ok(TaskSaveJournal {
                save_id,
                task_name,
                kind,
                prior_config,
            })
        })
        .collect()
    }

    /// Caller holds the definition guard.
    pub fn recover_definition_saves(&self, paths: &SquadPaths) -> Result<usize, DataError> {
        self.recover_saves_for(paths, None)
    }

    /// Recover only the requested task when admitting a run.
    pub fn recover_saves_for(
        &self,
        paths: &SquadPaths,
        name: Option<&str>,
    ) -> Result<usize, DataError> {
        let mut count = 0;
        let mut failure = None;
        for journal in self.pending_definition_saves()? {
            if name.is_some_and(|name| name != journal.task_name) {
                continue;
            }
            let result = (|| {
                let path = paths.task_config_file(&journal.task_name)?;
                if Self::read_config_bytes(&path)?.as_deref()
                    != journal.prior_config.as_deref().map(str::as_bytes)
                {
                    Self::restore_config(&path, journal.prior_config.as_deref())?;
                }
                self.abort_definition_save(&journal.save_id)
            })();
            match result {
                Ok(()) => count += 1,
                Err(error) => {
                    // Recover other tasks even when one cannot be restored.
                    failure = Some(error);
                }
            }
        }
        failure.map_or(Ok(count), Err)
    }

    pub fn restore_config(path: &Path, content: Option<&str>) -> Result<(), DataError> {
        match content {
            Some(text) => write_config_file_atomically(path, text),
            None => Self::remove_config(path),
        }
    }

    pub fn read_config_bytes(path: &Path) -> Result<Option<Vec<u8>>, DataError> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DataError::io(path, error)),
        }
    }

    pub fn set_status(&self, name: &str, status: TaskStatus) -> Result<bool, DataError> {
        let Some(existing) = self.get(name)? else {
            return Ok(false);
        };
        if existing.status == status {
            return Ok(true);
        }
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE squad_tasks SET status = ?1, updated_at = ?2 WHERE name = ?3",
            params![
                status.as_db(),
                timestamp(
                    Utc::now().max(existing.updated_at + awman_time::Duration::milliseconds(1))
                ),
                name
            ],
        )? > 0)
    }

    /// Remove a task and the run history that references it, atomically.
    ///
    /// `squad_runs.task_id` carries a foreign key onto `squad_tasks(id)`, so a
    /// bare `DELETE FROM squad_tasks` fails with `FOREIGN KEY constraint
    /// failed` for every task that has ever been evaluated — which is every
    /// task a user is likely to want to remove. The runs are deleted here with
    /// the task, in one transaction, so the row set stays consistent whichever
    /// statement fails.
    ///
    /// Removing the task is the only operation that discards its runs: nothing
    /// on the evaluation path deletes history, exactly as nothing there deletes
    /// the durable workspace (WI 0106 §6a).
    pub fn delete(&self, name: &str) -> Result<bool, DataError> {
        let _guard = self.definition_guard();
        self.delete_definition(name)
    }

    /// Caller holds the definition guard.
    pub fn delete_definition(&self, name: &str) -> Result<bool, DataError> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM squad_tasks WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(false);
        };
        tx.execute("DELETE FROM squad_runs WHERE task_id = ?1", [&id])?;
        let removed = tx.execute("DELETE FROM squad_tasks WHERE id = ?1", [&id])? > 0;
        tx.commit()?;
        Ok(removed)
    }

    /// Record a `squad trigger` request: evaluate this task on the next tick
    /// whatever its interval and backoff say. `Ok(false)` when no task by that
    /// name exists.
    ///
    /// Triggering deliberately does **not** touch `status` or `last_run_at`.
    /// A paused task stays paused (and so stays out of
    /// [`due_for_evaluation`](Self::due_for_evaluation)), and the card's "last
    /// run" timestamp keeps saying when the task last actually ran rather than
    /// being rewritten to fake an elapsed interval. Backoff is cleared here
    /// because the request is an explicit instruction to retry now, which is
    /// the one thing backoff exists to defer.
    pub fn request_trigger(&self, name: &str, now: DateTime<Utc>) -> Result<bool, DataError> {
        let conn = self.lock();
        let now = timestamp(now);
        Ok(conn.execute(
            "UPDATE squad_tasks
                SET trigger_requested_at = ?1, backoff_until = NULL, updated_at = ?1
              WHERE name = ?2",
            params![now, name],
        )? > 0)
    }

    /// Select due tasks wholly in SQL. Do not duplicate this predicate in
    /// Rust: it is the concurrency and backoff admission rule.
    pub fn due_for_evaluation(&self, now: DateTime<Utc>) -> Result<Vec<Task>, DataError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT c.id, c.name, c.description, c.repo_scope, c.mount_scope, c.overlays, c.interval_secs,
                    c.status, c.agent, c.model, c.backoff_until, c.created_at, c.updated_at,
                    c.last_run_at, c.trigger_requested_at,
                    (SELECT r2.status FROM squad_runs r2
                      WHERE r2.task_id = c.id
                      ORDER BY r2.started_at DESC LIMIT 1), c.prerequisites,
                    (SELECT r2.phase FROM squad_runs r2
                      WHERE r2.task_id = c.id
                      ORDER BY r2.started_at DESC LIMIT 1),
                    (SELECT r2.building_image FROM squad_runs r2
                      WHERE r2.task_id = c.id
                      ORDER BY r2.started_at DESC LIMIT 1)
             FROM squad_tasks c
             WHERE c.status = 'active'
               AND (c.trigger_requested_at IS NOT NULL
                    OR ((c.backoff_until IS NULL OR c.backoff_until <= :now)
                        AND (c.last_run_at IS NULL
                             OR (julianday(:now) - julianday(c.last_run_at)) * 86400.0
                                >= c.interval_secs)))
               AND NOT EXISTS (SELECT 1 FROM squad_runs r
                               WHERE r.task_id = c.id AND r.status = 'running')
             ORDER BY c.trigger_requested_at IS NULL,
                      c.last_run_at IS NOT NULL, c.last_run_at ASC",
        )?;
        let now = timestamp(now);
        let rows = stmt.query_map(&[(":now", &now)], task_from_row)?;
        collect_tasks(rows)
    }

    pub fn start_run(
        &self,
        task_id: &TaskId,
        session_id: Option<&WorkerSessionId>,
        started_at: DateTime<Utc>,
    ) -> Result<RunId, DataError> {
        self.start_run_with_env(task_id, session_id, started_at, &[])
    }

    /// Open a run row, recording the declared `env()` names the daemon had no
    /// value for at the moment it opened (WI 0116 §4b).
    ///
    /// The list is a snapshot: a push landing later in the run does not rewrite
    /// it, because the point is to explain the environment the run's containers
    /// actually started with.
    pub fn start_run_with_env(
        &self,
        task_id: &TaskId,
        session_id: Option<&WorkerSessionId>,
        started_at: DateTime<Utc>,
        unmet_env: &[String],
    ) -> Result<RunId, DataError> {
        // Only this task's previous row must be closed. Another task's
        // large result may still need more space than this run does.
        let prior = self
            .unsaved()
            .iter()
            .find(|o| &o.task_id == task_id)
            .cloned();
        if let Some(prior) = prior {
            self.save_outcome(&prior)?;
        }
        let id = RunId::new();
        let mut conn = self.lock();
        // Both or neither: a `running` row that the caller was told does not
        // exist would keep the task from ever being evaluated again.
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO squad_runs (id, task_id, status, session_id, started_at, unmet_env)
             VALUES (?1, ?2, 'running', ?3, ?4, ?5)",
            params![
                id.as_str(),
                task_id,
                session_id,
                timestamp(started_at),
                encode_names(unmet_env)?,
            ],
        )?;
        // Opening the run is what honours a pending `squad trigger`, so the
        // request is cleared here and not in the scheduler: a trigger fires
        // exactly one evaluation, and clearing it in the same place the run
        // row is created means no path can start a run and leave the request
        // standing for the next tick to serve a second time.
        tx.execute(
            "UPDATE squad_tasks
                SET last_run_at = ?1, updated_at = ?1, trigger_requested_at = NULL
              WHERE id = ?2",
            params![timestamp(started_at), task_id],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Close a run that has ended, whether or not the database can be written.
    /// On an error the outcome is kept, shown by every read, and written by
    /// [`save_unsaved_outcomes`](Self::save_unsaved_outcomes).
    pub fn settle_run(
        &self,
        task_id: &TaskId,
        run_id: &RunId,
        status: RunStatus,
        detail: RunDetail,
        finished_at: DateTime<Utc>,
    ) -> Result<(), DataError> {
        let Err(error) = self.finish_run(run_id, status, &detail, finished_at) else {
            return Ok(());
        };
        self.unsaved().push(UnsavedOutcome {
            run_id: run_id.clone(),
            task_id: task_id.clone(),
            status,
            detail,
            finished_at,
        });
        Err(error)
    }

    fn save_outcome(&self, outcome: &UnsavedOutcome) -> Result<(), DataError> {
        self.finish_run(
            &outcome.run_id,
            outcome.status,
            &outcome.detail,
            outcome.finished_at,
        )?;
        self.unsaved().retain(|o| o.run_id != outcome.run_id);
        Ok(())
    }

    /// Try each pending outcome once per tick. A smaller update can still
    /// fit when SQLite refuses to allocate pages for a larger one.
    pub fn save_unsaved_outcomes(&self) -> Result<(), DataError> {
        let pending = self.unsaved().clone();
        let mut result = Ok(());
        for outcome in pending {
            result = result.and(self.save_outcome(&outcome));
        }
        result
    }

    /// Close a running run. A workflow path already recorded by
    /// [`set_workflow_state_path`](Self::set_workflow_state_path) is kept when
    /// `detail` carries none, so a canceled or failed run keeps the record of
    /// the workflow it was executing. Any [`RunPhase`] is cleared.
    pub fn finish_run(
        &self,
        run_id: &RunId,
        status: RunStatus,
        detail: &RunDetail,
        finished_at: DateTime<Utc>,
    ) -> Result<bool, DataError> {
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE squad_runs
             SET status = ?1, workflow_path = COALESCE(?2, workflow_path),
                 workflow_state_path = COALESCE(?3, workflow_state_path), error = ?4,
                 finished_at = ?5, reason = ?6, phase = NULL, building_image = NULL
             WHERE id = ?7 AND status = 'running'",
            params![
                status.as_db(),
                path_opt(detail.workflow_path.as_deref()),
                path_opt(detail.workflow_state_path.as_deref()),
                detail.error,
                timestamp(finished_at),
                detail.reason,
                run_id.as_str(),
            ],
        )? > 0)
    }

    pub fn set_backoff(&self, name: &str, until: Option<DateTime<Utc>>) -> Result<(), DataError> {
        let conn = self.lock();
        conn.execute(
            "UPDATE squad_tasks SET backoff_until = ?1, updated_at = ?2 WHERE name = ?3",
            params![timestamp_opt(until), timestamp(Utc::now()), name],
        )?;
        Ok(())
    }

    /// Record the engine's persisted `WorkflowState` file on a run row as soon
    /// as the generated workflow starts, so the daemon's workflow route can
    /// read it back while the run is still in flight.
    pub fn set_workflow_state_path(
        &self,
        run_id: &RunId,
        workflow_path: Option<&Path>,
        workflow_state_path: Option<&Path>,
    ) -> Result<(), DataError> {
        let conn = self.lock();
        conn.execute(
            "UPDATE squad_runs SET workflow_path = ?1, workflow_state_path = ?2 WHERE id = ?3",
            params![
                path_opt(workflow_path),
                path_opt(workflow_state_path),
                run_id.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Publish the image and phase together. Clear both when preparation ends.
    ///
    /// Only a row that is still `running` is touched, so a late report can
    /// never put a phase back on a finished run. Returns whether a row
    /// changed.
    pub fn set_building_image(
        &self,
        run_id: &RunId,
        image: Option<&str>,
    ) -> Result<bool, DataError> {
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE squad_runs SET phase = ?1, building_image = ?2 WHERE id = ?3 AND status = 'running'",
            params![image.map(|_| RunPhase::Building.as_db()), image, run_id.as_str()],
        )? > 0)
    }

    /// Record that a running run kept an out-of-date image. Each distinct
    /// warning is added on its own line; repeating one changes nothing.
    pub fn set_run_image_warning(&self, run_id: &RunId, warning: &str) -> Result<(), DataError> {
        let conn = self.lock();
        conn.execute(
            "UPDATE squad_runs
             SET image_warning = CASE
                     WHEN image_warning IS NULL THEN ?1
                     WHEN instr(char(10) || image_warning || char(10),
                                char(10) || ?1 || char(10)) > 0 THEN image_warning
                     ELSE image_warning || char(10) || ?1
                 END
             WHERE id = ?2 AND status = 'running'",
            params![warning, run_id.as_str()],
        )?;
        Ok(())
    }

    /// The most recent runs for a task, newest first.
    pub fn runs_for(&self, name: &str, limit: usize) -> Result<Vec<Run>, DataError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT r.id, r.task_id, r.status, r.workflow_path, r.workflow_state_path,
                    r.session_id, r.started_at, r.finished_at, r.error, r.unmet_env, r.reason,
                    r.phase, r.image_warning, r.building_image
             FROM squad_runs r
             JOIN squad_tasks c ON c.id = r.task_id
             WHERE c.name = ?1
             ORDER BY r.started_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![name, limit as i64], run_from_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(self.with_unsaved_outcome(run_from_raw(row?)?));
        }
        Ok(runs)
    }

    pub fn run_status(&self, id: &RunId) -> Result<Option<RunStatus>, DataError> {
        if let Some(outcome) = self.unsaved().iter().find(|o| &o.run_id == id) {
            return Ok(Some(outcome.status));
        }
        let value: Option<String> = self
            .lock()
            .query_row("SELECT status FROM squad_runs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        value.as_deref().map(RunStatus::from_db).transpose()
    }

    pub fn task_name_for_run(&self, id: &RunId) -> Result<Option<String>, DataError> {
        Ok(self.lock().query_row(
            "SELECT t.name FROM squad_tasks t JOIN squad_runs r ON r.task_id = t.id WHERE r.id = ?1",
            [id], |row| row.get(0),
        ).optional()?)
    }

    pub fn running_run_for(&self, task_id: &TaskId) -> Result<Option<Run>, DataError> {
        let conn = self.lock();
        let raw = conn
            .query_row(
                "SELECT id, task_id, status, workflow_path, workflow_state_path, session_id, started_at,
                        finished_at, error, unmet_env, reason, phase, image_warning, building_image
                 FROM squad_runs WHERE task_id = ?1 AND status = 'running'
                 ORDER BY started_at DESC LIMIT 1",
                [task_id],
                run_from_row,
            )
            .optional()?;
        Ok(raw
            .map(run_from_raw)
            .transpose()?
            .map(|run| self.with_unsaved_outcome(run))
            .filter(|run| run.status == RunStatus::Running))
    }

    pub fn reconcile_orphaned_runs(&self, now: DateTime<Utc>) -> Result<usize, DataError> {
        // A restarted squad feature still knows how these runs ended.
        self.save_unsaved_outcomes()?;
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE squad_runs
             SET status = 'interrupted', finished_at = ?1, phase = NULL, building_image = NULL,
                 error = 'daemon restarted while this run was in flight'
             WHERE status = 'running'",
            [timestamp(now)],
        )?)
    }
}

#[derive(Debug)]
struct RawTask {
    prerequisites: Option<String>,
    id: TaskId,
    name: String,
    description: String,
    repo_scope: String,
    mount_scope: String,
    overlays: Option<String>,
    interval_secs: i64,
    status: String,
    agent: Option<String>,
    model: Option<String>,
    backoff_until: Option<String>,
    created_at: String,
    updated_at: String,
    last_run_at: Option<String>,
    trigger_requested_at: Option<String>,
    last_run_status: Option<String>,
    last_run_phase: Option<String>,
    building_image: Option<String>,
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<RawTask> {
    Ok(RawTask {
        prerequisites: row.get(16)?,
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        repo_scope: row.get(3)?,
        mount_scope: row.get(4)?,
        overlays: row.get(5)?,
        interval_secs: row.get(6)?,
        status: row.get(7)?,
        agent: row.get(8)?,
        model: row.get(9)?,
        backoff_until: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        last_run_at: row.get(13)?,
        trigger_requested_at: row.get(14)?,
        last_run_status: row.get(15)?,
        last_run_phase: row.get(17)?,
        building_image: row.get(18)?,
    })
}

fn task_from_raw(raw: RawTask) -> Result<Task, DataError> {
    Ok(Task {
        prerequisites: raw
            .prerequisites
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|source| DataError::ConfigSerialize { source })?,
        id: raw.id,
        name: raw.name,
        description: raw.description,
        repo_scope: raw.repo_scope.into(),
        mount_scope: MountScope::from_db(&raw.mount_scope)?,
        overlays: decode_overlays(raw.overlays.as_deref())?,
        interval_secs: u64::try_from(raw.interval_secs).map_err(|_| {
            DataError::Other(format!(
                "invalid negative squad interval_secs {}",
                raw.interval_secs
            ))
        })?,
        status: TaskStatus::from_db(&raw.status)?,
        agent: raw.agent,
        model: raw.model,
        backoff_until: timestamp_parse_opt(raw.backoff_until)?,
        created_at: timestamp_parse(&raw.created_at)?,
        updated_at: timestamp_parse(&raw.updated_at)?,
        last_run_at: timestamp_parse_opt(raw.last_run_at)?,
        trigger_requested_at: timestamp_parse_opt(raw.trigger_requested_at)?,
        last_run_status: raw
            .last_run_status
            .as_deref()
            .map(RunStatus::from_db)
            .transpose()?,
        last_run_phase: RunPhase::from_db(raw.last_run_phase.as_deref()),
        building_image: raw.building_image,
        // Derived by the daemon's gateway, never by the store: there is no
        // column behind it and there deliberately is not one.
        unmet_env: Vec::new(),
    })
}

fn collect_tasks<F>(rows: rusqlite::MappedRows<'_, F>) -> Result<Vec<Task>, DataError>
where
    F: FnMut(&Row<'_>) -> rusqlite::Result<RawTask>,
{
    rows.map(|row| row.map_err(DataError::from).and_then(task_from_raw))
        .collect()
}

#[derive(Debug)]
struct RawRun {
    id: RunId,
    task_id: TaskId,
    status: String,
    workflow_path: Option<String>,
    workflow_state_path: Option<String>,
    session_id: Option<WorkerSessionId>,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
    unmet_env: Option<String>,
    reason: Option<String>,
    phase: Option<String>,
    image_warning: Option<String>,
    building_image: Option<String>,
}

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<RawRun> {
    Ok(RawRun {
        id: row.get(0)?,
        task_id: row.get(1)?,
        status: row.get(2)?,
        workflow_path: row.get(3)?,
        workflow_state_path: row.get(4)?,
        session_id: row.get(5)?,
        started_at: row.get(6)?,
        finished_at: row.get(7)?,
        error: row.get(8)?,
        unmet_env: row.get(9)?,
        reason: row.get(10)?,
        phase: row.get(11)?,
        image_warning: row.get(12)?,
        building_image: row.get(13)?,
    })
}

fn run_from_raw(raw: RawRun) -> Result<Run, DataError> {
    Ok(Run {
        id: raw.id,
        task_id: raw.task_id,
        status: RunStatus::from_db(&raw.status)?,
        workflow_path: raw.workflow_path.map(PathBuf::from),
        workflow_state_path: raw.workflow_state_path.map(PathBuf::from),
        session_id: raw.session_id,
        started_at: timestamp_parse(&raw.started_at)?,
        finished_at: timestamp_parse_opt(raw.finished_at)?,
        error: raw.error,
        reason: raw.reason,
        unmet_env: decode_names(raw.unmet_env.as_deref())?,
        phase: RunPhase::from_db(raw.phase.as_deref()),
        image_warning: raw.image_warning,
        building_image: raw.building_image,
    })
}

/// Encode a task's raw overlay specs for the `squad_tasks.overlays` column.
/// A JSON array of the same strings `--overlay` accepts, so no delimiter can
/// collide with a spec's own punctuation.
fn encode_overlays(value: &[String]) -> Result<String, DataError> {
    serde_json::to_string(value)
        .map_err(|error| DataError::Other(format!("encoding squad task overlays: {error}")))
}

/// Decode the `squad_tasks.overlays` column. `NULL` — a row written before the
/// column existed — decodes to an empty list rather than an error.
fn decode_overlays(value: Option<&str>) -> Result<Vec<String>, DataError> {
    match value {
        None => Ok(Vec::new()),
        Some(raw) if raw.trim().is_empty() => Ok(Vec::new()),
        Some(raw) => serde_json::from_str(raw).map_err(|error| {
            DataError::Other(format!("invalid squad task overlays {raw:?}: {error}"))
        }),
    }
}

/// Encode a list of *names* (never values) for a JSON-array column.
fn encode_names(value: &[String]) -> Result<String, DataError> {
    serde_json::to_string(value)
        .map_err(|error| DataError::Other(format!("encoding squad run env names: {error}")))
}

/// Decode a JSON-array-of-names column. `NULL` — a row written before the
/// column existed — decodes to an empty list rather than an error.
fn decode_names(value: Option<&str>) -> Result<Vec<String>, DataError> {
    match value {
        None => Ok(Vec::new()),
        Some(raw) if raw.trim().is_empty() => Ok(Vec::new()),
        Some(raw) => serde_json::from_str(raw)
            .map_err(|error| DataError::Other(format!("invalid squad run env names: {error}"))),
    }
}

fn timestamp(value: DateTime<Utc>) -> String {
    crate::data::wire::format_timestamp(value)
}
fn timestamp_opt(value: Option<DateTime<Utc>>) -> Option<String> {
    value.map(timestamp)
}
fn path_opt(value: Option<&Path>) -> Option<String> {
    value.map(|path| path.to_string_lossy().into_owned())
}
fn timestamp_parse(value: &str) -> Result<DateTime<Utc>, DataError> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| DataError::Other(format!("invalid squad timestamp {value:?}: {error}")))
}
fn timestamp_parse_opt(value: Option<String>) -> Result<Option<DateTime<Utc>>, DataError> {
    value.as_deref().map(timestamp_parse).transpose()
}
fn is_unique_name_violation(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

fn encode_prerequisites(
    policy: Option<&crate::data::config::workflows::PrerequisitePolicy>,
) -> Result<Option<String>, DataError> {
    policy
        .map(serde_json::to_string)
        .transpose()
        .map_err(|source| DataError::ConfigSerialize { source })
}

#[cfg(test)]
mod run_phase_tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResponse(pub Task);
impl Serialize for TaskResponse {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.0).map_err(serde::ser::Error::custom)?;
        let o = value.as_object_mut().expect("task object");
        let secs = o.remove("interval_secs").expect("interval");
        o.insert(
            "interval_ms".into(),
            serde_json::json!(secs.as_u64().unwrap() * 1000),
        );
        for key in [
            "created_at",
            "updated_at",
            "backoff_until",
            "last_run_at",
            "trigger_requested_at",
        ] {
            if let Some(raw) = o.get(key).and_then(|v| v.as_str()) {
                let at = awman_time::DateTime::parse_from_rfc3339(raw)
                    .map_err(serde::ser::Error::custom)?
                    .with_timezone(&awman_time::Utc);
                o.insert(
                    key.into(),
                    serde_json::json!(crate::data::wire::format_timestamp(at)),
                );
            }
        }
        value.serialize(s)
    }
}
impl<'de> Deserialize<'de> for TaskResponse {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(d)?;
        let ms = value
            .as_object_mut()
            .and_then(|o| o.remove("interval_ms"))
            .and_then(|v| v.as_u64())
            .ok_or_else(|| serde::de::Error::custom("missing interval_ms"))?;
        if ms % 1000 != 0 {
            return Err(serde::de::Error::custom(
                "interval_ms must be a multiple of 1000 milliseconds (the scheduler interval has one-second granularity)",
            ));
        }
        value["interval_secs"] = serde_json::json!(ms / 1000);
        serde_json::from_value(value)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

pub mod task_wire {
    use super::*;
    pub fn serialize<S: serde::Serializer>(task: &Task, s: S) -> Result<S::Ok, S::Error> {
        TaskResponse(task.clone()).serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Task, D::Error> {
        TaskResponse::deserialize(d).map(|v| v.0)
    }
}
