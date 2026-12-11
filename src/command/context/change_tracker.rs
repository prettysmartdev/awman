//! Repo-context change tracking for push commands
//! (`GET /v1/worker/commands/{id}/context_changes`).
//!
//! `begin` snapshots the session's repo context directory (the one
//! `RepoContextScope::resolve(None, origin)` yields: the session key's
//! directory or the inferred one) and persists it as the attempt's `Start`
//! record beside the command's logs. `finish` snapshots again on every
//! terminal path and persists the diff as `Final`. While the command runs, the
//! route diffs `Start` against the directory as it is now.
//!
//! Agents write the directory from a container outside any awman lock, so
//! two commands sharing one key race: the last writer wins on disk and each
//! command's listing shows what changed between its own start and end. A
//! client running parallel jobs on one key should mount it `:ro`.
//!
//! A session of a named project also tracks that project's context directory,
//! in its own records, read with `project_changes_for`. The repo listing never
//! contains project files.
//!
//! Tracking never fails a command: an unreadable directory records
//! `Unavailable`, which the route reports as `503 unavailable`.
use super::{scope::RepoContextScope, ContextApiError};
use crate::{
    data::{
        context::{CommandContextRecord, ContextChange, ContextSnapshot},
        fs::{
            api_db::CommandRecord,
            api_paths::ApiPaths,
            context_dirs::{validate_context_path, ContextDirResolver},
            safe_tree::{SafeTree, SafeTreeError, TreeBudget},
        },
        project::ProjectId,
        session::{RepoContextBinding, Session},
    },
    engine::git::GitEngine,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Mutex, OnceLock},
};

/// Which context directory a record describes. Each has its own records and
/// live-directory table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Repo,
    Project,
}

type LiveDirs = Mutex<HashMap<String, (u32, PathBuf)>>;

/// Directories of commands whose tracker is between `begin` and `finish`,
/// by command id: the route's live diff reads them. In-process only; after a
/// restart the command is re-queued under a new attempt.
fn live_dirs(target: Target) -> &'static LiveDirs {
    static REPO: OnceLock<LiveDirs> = OnceLock::new();
    static PROJECT: OnceLock<LiveDirs> = OnceLock::new();
    match target {
        Target::Repo => &REPO,
        Target::Project => &PROJECT,
    }
    .get_or_init(Default::default)
}

fn watched(target: Target, command_id: &str) -> Option<PathBuf> {
    live_dirs(target)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(command_id)
        .map(|(_, dir)| dir.clone())
}

/// The repo directory a running command's tracker watches, if any.
pub fn live_dir(command_id: &str) -> Option<PathBuf> {
    watched(Target::Repo, command_id)
}

/// The project directory a running command's tracker watches, if any.
pub fn live_project_dir(command_id: &str) -> Option<PathBuf> {
    watched(Target::Project, command_id)
}

pub struct ContextChangeTracker {
    paths: ApiPaths,
    session_id: String,
    command_id: String,
    attempt: u32,
    /// `None` when nothing is tracked (staged lease session, or `begin`
    /// could not snapshot).
    tracked: Option<Tracked>,
    /// `None` for a Default session, or when `begin` could not snapshot.
    project: Option<Tracked>,
}

struct Tracked {
    dir: PathBuf,
    start: ContextSnapshot,
}

impl ContextChangeTracker {
    /// Resolve the session's repo dir with `RepoContextScope::resolve(None,
    /// origin)`, snapshot it and write `CommandContextRecord::Start`. A
    /// `Staged` session is skipped (the work server receives those changes).
    /// A named-project session's project context is snapshotted as well.
    pub fn begin(
        paths: &ApiPaths,
        session: &Session,
        git: &GitEngine,
        session_id: &str,
        command_id: &str,
        attempt: u32,
    ) -> Self {
        let mut tracker = Self {
            paths: paths.clone(),
            session_id: session_id.to_owned(),
            command_id: command_id.to_owned(),
            attempt,
            tracked: None,
            project: None,
        };
        // The durable membership names the same project as any pin, and is
        // present however early the command is tracked.
        if let Some(membership) = session.project_membership() {
            let dir = resolve_project_dir(session, membership.project_id);
            tracker.project = tracker.start(Target::Project, dir);
        }
        if !matches!(session.repo_context(), RepoContextBinding::Staged(_)) {
            let dir = resolve_dir(session, git);
            tracker.tracked = tracker.start(Target::Repo, dir);
        }
        tracker
    }

    fn start(&self, target: Target, dir: Result<PathBuf, &'static str>) -> Option<Tracked> {
        let taken = dir.and_then(|dir| {
            snapshot(&dir, &AtomicBool::new(false)).map(|start| Tracked { dir, start })
        });
        let tracked = match taken {
            Ok(tracked) => tracked,
            Err(reason) => {
                self.write_unavailable(target, reason);
                return None;
            }
        };
        let record = CommandContextRecord::Start {
            attempt: self.attempt,
            snapshot: tracked.start.clone(),
        };
        if let Err(error) = self.write_start(target, &record) {
            tracing::warn!(%error, command_id = %self.command_id, "Failed to persist context start snapshot");
            return None;
        }
        live_dirs(target)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(self.command_id.clone())
            .and_modify(|live| {
                if live.0 <= self.attempt {
                    *live = (self.attempt, tracked.dir.clone());
                }
            })
            .or_insert_with(|| (self.attempt, tracked.dir.clone()));
        Some(tracked)
    }

    /// Snapshot again, diff, write `CommandContextRecord::Final`. Called on
    /// every terminal path (done, error, cancelled, panic).
    pub fn finish(self) {
        if let Some(tracked) = &self.tracked {
            self.complete(Target::Repo, tracked);
        }
        if let Some(tracked) = &self.project {
            self.complete(Target::Project, tracked);
        }
    }

    fn complete(&self, target: Target, tracked: &Tracked) {
        let record = match snapshot(&tracked.dir, &AtomicBool::new(false)) {
            Ok(end) => CommandContextRecord::Final {
                attempt: self.attempt,
                changes: tracked.start.diff(&end),
            },
            Err(reason) => CommandContextRecord::Unavailable {
                attempt: self.attempt,
                reason: reason.into(),
            },
        };
        let write = match target {
            Target::Repo => CommandContextRecord::write_final,
            Target::Project => CommandContextRecord::write_project_final,
        };
        if let Err(error) = write(&self.paths, &self.session_id, &self.command_id, &record) {
            tracing::warn!(%error, command_id = %self.command_id, "Failed to persist context changes");
        }
        let mut live = live_dirs(target).lock().unwrap_or_else(|e| e.into_inner());
        if live
            .get(&self.command_id)
            .is_some_and(|(attempt, _)| *attempt == self.attempt)
        {
            live.remove(&self.command_id);
        }
    }

    /// For the route: `Final` if present for the row's attempt; else a live
    /// diff of `Start` against `live_dir` now; else an empty list (a command
    /// that has not started, an older attempt, or a staged lease session).
    pub fn changes_for(
        paths: &ApiPaths,
        resolver: &ContextDirResolver,
        command: &CommandRecord,
        live_dir: Option<&Path>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<ContextChange>, ContextApiError> {
        changes(Target::Repo, paths, resolver, command, live_dir, cancelled)
    }

    /// `changes_for` over the project context directory: empty for a command
    /// of a Default session. The caller authorizes access to that project
    /// first, and passes `live_project_dir` as `live_dir`.
    pub fn project_changes_for(
        paths: &ApiPaths,
        resolver: &ContextDirResolver,
        command: &CommandRecord,
        live_dir: Option<&Path>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<ContextChange>, ContextApiError> {
        changes(
            Target::Project,
            paths,
            resolver,
            command,
            live_dir,
            cancelled,
        )
    }

    fn write_start(
        &self,
        target: Target,
        record: &CommandContextRecord,
    ) -> Result<(), crate::data::error::DataError> {
        let write = match target {
            Target::Repo => CommandContextRecord::write_start,
            Target::Project => CommandContextRecord::write_project_start,
        };
        write(&self.paths, &self.session_id, &self.command_id, record)
    }

    fn write_unavailable(&self, target: Target, reason: &str) {
        let record = CommandContextRecord::Unavailable {
            attempt: self.attempt,
            reason: reason.into(),
        };
        if let Err(error) = self.write_start(target, &record) {
            tracing::warn!(%error, command_id = %self.command_id, "Failed to persist context start record");
        }
    }
}

fn changes(
    target: Target,
    paths: &ApiPaths,
    resolver: &ContextDirResolver,
    command: &CommandRecord,
    live_dir: Option<&Path>,
    cancelled: &AtomicBool,
) -> Result<Vec<ContextChange>, ContextApiError> {
    let (session_id, command_id) = (&command.session_id, &command.id);
    let (read_start, read_final) = match target {
        Target::Repo => (
            CommandContextRecord::read_start as ReadRecord,
            CommandContextRecord::read_final as ReadRecord,
        ),
        Target::Project => (
            CommandContextRecord::read_project_start as ReadRecord,
            CommandContextRecord::read_project_final as ReadRecord,
        ),
    };
    match read_final(paths, session_id, command_id).map_err(storage)? {
        Some(CommandContextRecord::Final { attempt, changes }) if attempt == command.attempt => {
            return Ok(changes)
        }
        Some(CommandContextRecord::Unavailable { attempt, .. }) if attempt == command.attempt => {
            return Err(unavailable());
        }
        _ => {}
    }
    let start = match read_start(paths, session_id, command_id).map_err(storage)? {
        Some(CommandContextRecord::Start { attempt, snapshot }) if attempt == command.attempt => {
            snapshot
        }
        Some(CommandContextRecord::Unavailable { attempt, .. }) if attempt == command.attempt => {
            return Err(unavailable());
        }
        _ => return Ok(vec![]),
    };
    let Some(dir) = live_dir else {
        // Started but neither finished nor running here (the daemon
        // stopped mid-command): nothing trustworthy to compare against.
        return Ok(vec![]);
    };
    validate_context_path(resolver.awman_home(), dir).map_err(|error| {
        tracing::warn!(%error, "Tracked context directory refused");
        unavailable()
    })?;
    let now = snapshot(dir, cancelled).map_err(|_| unavailable())?;
    Ok(start.diff(&now))
}

type ReadRecord = fn(
    &ApiPaths,
    &str,
    &str,
) -> Result<Option<CommandContextRecord>, crate::data::error::DataError>;

/// The session's repo context directory, validated under `~/.awman/context`.
/// The error is a fixed, path-free reason.
fn resolve_dir(session: &Session, git: &GitEngine) -> Result<PathBuf, &'static str> {
    let resolver = resolver(session)?;
    let scope = RepoContextScope::new(&resolver, session);
    // `origin` only matters for the inferred directory, and reading it
    // shells out to git.
    let remote = match session.repo_context() {
        // A failed Git configuration probe is not "no origin": tracking the
        // path-derived directory instead would record the wrong store.
        RepoContextBinding::Inferred => git
            .try_remote_effective_url(scope.inference_root(), "origin")
            .map_err(|_| "the repository's Git configuration could not be read")?,
        _ => None,
    };
    let dir = scope.resolve(None, remote.as_deref()).host_dir;
    validated(&resolver, dir)
}

/// The project's context directory, under the same rules.
fn resolve_project_dir(session: &Session, project: ProjectId) -> Result<PathBuf, &'static str> {
    let resolver = resolver(session)?;
    let dir = resolver.project_dir(project);
    validated(&resolver, dir)
}

fn resolver(session: &Session) -> Result<ContextDirResolver, &'static str> {
    ContextDirResolver::from_env(session.env()).map_err(|error| {
        tracing::warn!(%error, "Context dir resolver unavailable");
        "the context directory could not be resolved"
    })
}

fn validated(resolver: &ContextDirResolver, dir: PathBuf) -> Result<PathBuf, &'static str> {
    validate_context_path(resolver.awman_home(), &dir).map_err(|error| {
        tracing::warn!(%error, "Context directory refused");
        "the context directory is not usable"
    })?;
    Ok(dir)
}

/// Regular files only, no symlink followed; a missing directory is empty.
/// Unlike the keyed API's listing, no size cap applies: an agent may leave
/// an oversized tree and the diff must still describe it.
fn snapshot(dir: &Path, cancelled: &AtomicBool) -> Result<ContextSnapshot, &'static str> {
    match SafeTree::new(dir).list(TreeBudget::default(), cancelled) {
        Ok(files) => Ok(ContextSnapshot::from_files(files)),
        Err(SafeTreeError::Incomplete) => Err("the context directory could not be listed in time"),
        Err(error) => {
            tracing::warn!(%error, "Context snapshot failed");
            Err("the context directory could not be read")
        }
    }
}

fn unavailable() -> ContextApiError {
    ContextApiError::Unavailable("context changes are unavailable for this command".into())
}

fn storage(error: crate::data::error::DataError) -> ContextApiError {
    tracing::error!(%error, "Failed to read command context record");
    ContextApiError::Data(error)
}
