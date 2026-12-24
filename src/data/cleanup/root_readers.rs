//! Reading the reference-root inventory from its sources.
//!
//! A [`RootReader`] reads one [`RootSource`] read-only and either returns
//! every reference it holds or an error. [`collect_roots`] turns an error
//! into *unknown* for that source; a source with no reader stays unknown
//! too. Nothing here can therefore make an object look unused by failing.
//!
//! This file holds the readers whose sources are plain Layer 0 stores:
//! named projects, squad tasks, worker leases and context pins. Readers
//! that need Git or a runtime live in `engine::cleanup::roots`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data::cleanup::roots::{ReferenceRoots, RootEntry, RootKind, RootSource};
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::api_db::SqliteSessionStore;
use crate::data::fs::{ApiPaths, DataPaths};

/// Called between units of work so a read can be cancelled or bounded. An
/// error aborts the read, which makes the source unknown.
pub type RootCheck<'a> = &'a mut dyn FnMut() -> Result<(), DataError>;

/// What one reader found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootReading {
    /// Every live reference the source holds.
    pub entries: Vec<RootEntry>,
    /// Kinds this source could not report on although the rest was read.
    pub unknown_kinds: Vec<(RootKind, String)>,
}

/// A read-only view of one reference source.
pub trait RootReader: Send + Sync {
    fn source(&self) -> RootSource;

    /// Read every reference. Must not create, migrate, repair or lock
    /// anything a producer would observe. `Err` means "could not establish
    /// the complete set", never "there are none".
    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError>;
}

/// Build the inventory from `readers`. Several readers may report on one
/// source; it is complete only if all of them succeed.
pub fn collect_roots(readers: &[&dyn RootReader], check: RootCheck<'_>) -> ReferenceRoots {
    let mut roots = ReferenceRoots::unknown();
    for reader in readers {
        let source = reader.source();
        match check().and_then(|()| reader.read(check)) {
            Ok(reading) => {
                for (kind, reason) in reading.unknown_kinds {
                    roots.record_unknown_kind(source, kind, reason);
                }
                roots.record_complete(source, reading.entries);
            }
            Err(error) => roots.record_unknown(source, error.to_string(), Vec::new()),
        }
    }
    roots
}

/// `awman-web:latest` -> `awman-web`: the family every image of one owner
/// belongs to.
fn image_family(tag: &str) -> &str {
    tag.strip_suffix(":latest").unwrap_or(tag)
}

/// Named projects and the invoking repository.
///
/// Each local repository binding and each project keeps its image family
/// alive (project/base image and every agent image). Repositories that
/// were only ever used without a named project are not listed anywhere, so
/// an image whose owner is not found here is *not* thereby unused: a
/// category must still prove its owner is gone.
pub struct ProjectRoots {
    env: EnvSnapshot,
    invoking_repo: Option<PathBuf>,
}

impl ProjectRoots {
    pub fn new(env: EnvSnapshot, invoking_repo: Option<PathBuf>) -> Self {
        Self { env, invoking_repo }
    }
}

impl RootReader for ProjectRoots {
    fn source(&self) -> RootSource {
        RootSource::Projects
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        use crate::data::project::{BindingSource, ProjectStore, SetupRoot};

        let mut entries = Vec::new();
        let repo_entry = |root: &Path, owner: String| {
            let tag = crate::data::image_tags::project_image_tag(root);
            [
                RootEntry::new(RootSource::Projects, RootKind::Image, [tag.clone()], owner)
                    .family(image_family(&tag)),
            ]
        };
        if let Some(root) = &self.invoking_repo {
            entries.extend(repo_entry(root, format!("repository {}", root.display())));
        }
        let discovery = ProjectStore::from_env(&self.env)?.discover();
        if let Some(bad) = discovery.malformed.first() {
            // An unreadable project may bind any repository.
            return Err(DataError::Other(format!(
                "project {} cannot be read: {}",
                bad.dir.display(),
                bad.error
            )));
        }
        for project in &discovery.projects {
            check()?;
            let owner = format!("project {}", project.metadata.name);
            let setup = crate::data::image_tags::setup_project_image_tag(&SetupRoot::Project {
                root: project.dir.clone(),
                project_id: project.metadata.id,
                dir_name: project.dir_name.clone(),
            });
            entries.push(
                RootEntry::new(
                    RootSource::Projects,
                    RootKind::Image,
                    [setup.clone()],
                    owner.clone(),
                )
                .family(image_family(&setup)),
            );
            for binding in &project.metadata.repos {
                if let BindingSource::Local { root } = &binding.source {
                    entries.extend(repo_entry(root, owner.clone()));
                }
            }
        }
        Ok(RootReading {
            entries,
            unknown_kinds: Vec::new(),
        })
    }
}

/// Context directories pinned by a command invocation.
pub struct ContextPinRoots {
    env: EnvSnapshot,
}

impl ContextPinRoots {
    pub fn new(env: EnvSnapshot) -> Self {
        Self { env }
    }
}

impl RootReader for ContextPinRoots {
    fn source(&self) -> RootSource {
        RootSource::ContextPins
    }

    fn read(&self, _check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let pins = crate::data::context::CommandInvocationPins::new(ApiPaths::from_env(&self.env)?)
            .pinned_invocations()?;
        Ok(RootReading {
            entries: pins
                .into_iter()
                .map(|id| {
                    RootEntry::new(
                        RootSource::ContextPins,
                        RootKind::WorkflowRun,
                        [id.to_string()],
                        format!("pinned command invocation {id}"),
                    )
                })
                .collect(),
            unknown_kinds: Vec::new(),
        })
    }
}

/// The shared database, opened once for the readers that need it.
///
/// `Absent` is a positive finding: no database file exists in either the
/// current or the legacy location, so no store in it holds a reference. A
/// database that exists but cannot be opened is an error for every reader.
#[derive(Clone)]
pub enum SharedDatabase {
    Absent,
    Open(Arc<SqliteSessionStore>),
    Unreadable(String),
}

impl SharedDatabase {
    /// Open the database if one exists. Never creates one.
    pub fn open(env: &EnvSnapshot) -> Self {
        Self::existing(env, false)
    }

    pub(crate) fn for_removal(env: &EnvSnapshot) -> Self {
        Self::existing(env, true)
    }

    fn existing(env: &EnvSnapshot, writable: bool) -> Self {
        let open = || -> Result<Self, DataError> {
            let paths = DataPaths::from_env(env)?;
            let legacy = ApiPaths::from_env(env)?;
            let exists = |path: &Path| match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_file() => Ok(true),
                Ok(_) => Err(DataError::Other(format!(
                    "unexpected database entry {}",
                    path.display()
                ))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(DataError::io(path, e)),
            };
            if exists(
                &paths
                    .root()
                    .join(crate::data::fs::data_paths::MIGRATION_JOURNAL_FILENAME),
            )? || exists(&legacy.root().join(crate::data::fs::data_paths::DB_FILENAME))?
            {
                return Ok(Self::Unreadable(
                    "a database from an earlier version has not been migrated yet".into(),
                ));
            }
            for root in [legacy.root(), paths.root()] {
                if !exists(&root.join(crate::data::fs::data_paths::DB_FILENAME))? {
                    for suffix in ["-wal", "-shm", "-journal"] {
                        if exists(&root.join(format!(
                            "{}{suffix}",
                            crate::data::fs::data_paths::DB_FILENAME
                        )))? {
                            return Ok(Self::Unreadable(
                                "a database journal exists without its database".into(),
                            ));
                        }
                    }
                }
            }
            if !exists(&paths.db_path())? {
                return Ok(Self::Absent);
            }
            Ok(Self::Open(Arc::new(SqliteSessionStore::for_cleanup(
                &paths.db_path(),
                writable,
            )?)))
        };
        open().unwrap_or_else(|error| Self::Unreadable(error.to_string()))
    }

    fn store(&self) -> Result<Option<&Arc<SqliteSessionStore>>, DataError> {
        match self {
            Self::Absent => Ok(None),
            Self::Open(store) => Ok(Some(store)),
            Self::Unreadable(reason) => Err(DataError::Other(reason.clone())),
        }
    }
}

fn table_exists(store: &SqliteSessionStore, table: &str) -> Result<bool, DataError> {
    store.with_conn(|conn| {
        let found: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![table],
            |row| row.get(0),
        )?;
        Ok(found > 0)
    })
}

/// Squad tasks. Every task that exists, whatever its status, keeps its
/// image family and its containers' name family alive.
pub struct SquadTaskRoots {
    env: EnvSnapshot,
    db: SharedDatabase,
}

impl SquadTaskRoots {
    pub fn new(env: EnvSnapshot, db: SharedDatabase) -> Self {
        Self { env, db }
    }
}

impl RootReader for SquadTaskRoots {
    fn source(&self) -> RootSource {
        RootSource::SquadTasks
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let Some(store) = self.db.store()? else {
            return Ok(RootReading::default());
        };
        // No table: squad has never run against this database.
        if !table_exists(store, "squad_tasks")? {
            return Ok(RootReading::default());
        }
        let squad = crate::data::fs::SquadPaths::from_env(&self.env)?;
        let tasks =
            crate::data::fs::task_store::TaskStore::from_connection(store.shared_connection())
                .list()?;
        let mut entries = Vec::new();
        for task in tasks {
            check()?;
            let owner = format!("squad task {}", task.name);
            let workspace = squad.task_dir(&task.name)?;
            let own = crate::data::image_tags::project_image_tag(&workspace);
            let scope = crate::data::image_tags::project_image_tag(&task.repo_scope);
            entries.push(
                RootEntry::new(
                    RootSource::SquadTasks,
                    RootKind::Image,
                    [own.clone(), scope.clone()],
                    owner.clone(),
                )
                .family(image_family(&own))
                .family(image_family(&scope)),
            );
            entries.push(
                RootEntry::new(
                    RootSource::SquadTasks,
                    RootKind::RuntimeObject,
                    Vec::<String>::new(),
                    owner,
                )
                .family(image_family(&own)),
            );
        }
        Ok(RootReading {
            entries,
            unknown_kinds: Vec::new(),
        })
    }
}

/// Images used by worker leases that are still held, in every image store.
pub struct WorkerLeaseRoots {
    db: SharedDatabase,
}

impl WorkerLeaseRoots {
    pub fn new(db: SharedDatabase) -> Self {
        Self { db }
    }
}

impl RootReader for WorkerLeaseRoots {
    fn source(&self) -> RootSource {
        RootSource::WorkerLeases
    }

    fn read(&self, _check: RootCheck<'_>) -> Result<RootReading, DataError> {
        use crate::data::worker::LeaseState;

        let Some(store) = self.db.store()? else {
            return Ok(RootReading::default());
        };
        let has_records = table_exists(store, "worker_lease_images")?;
        if !table_exists(store, "worker_lease_image_uses")? {
            if has_records || table_exists(store, "worker_lease_image_intents")? {
                return Err(DataError::Other(
                    "worker image reservations are unavailable".into(),
                ));
            }
            return Ok(RootReading::default());
        }
        let rows: Vec<(String, String, String, Option<String>)> = store.with_conn(|conn| {
            let image_id = if has_records {
                "(SELECT json_extract(i.record, '$.image_id') FROM worker_lease_images i \
                  WHERE i.store = u.store AND i.tag = u.tag)"
            } else {
                "NULL"
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT u.tag, u.lease, coalesce(l.state,''), {image_id} \
                 FROM worker_lease_image_uses u LEFT JOIN worker_leases l ON l.id = u.lease \
                 WHERE u.lease != 'server:' || u.server"
            ))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let mut entries = Vec::new();
        for (tag, lease, state, image_id) in rows {
            // Only a state known to be finished releases an image; a state
            // this build cannot parse is treated as still held.
            if LeaseState::parse(&state).is_some_and(|s| !s.is_active()) {
                continue;
            }
            let keys: BTreeSet<String> = [Some(tag), image_id].into_iter().flatten().collect();
            entries.push(RootEntry::new(
                RootSource::WorkerLeases,
                RootKind::Image,
                keys,
                format!("worker lease {lease}"),
            ));
        }
        Ok(RootReading {
            entries,
            unknown_kinds: Vec::new(),
        })
    }
}
