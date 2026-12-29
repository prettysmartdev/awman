//! Which ended or requeued commands may still have a container.
//!
//! A row is written before awman ends or requeues a command whose containers
//! it has not seen go, and removed once the runtime confirmed that they are
//! gone. Until then nothing starts in the command's session, so two agents
//! never share a workspace. The rows outlive awman.
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension, Row};

use super::error::DataError;
use super::fs::api_db::SqliteSessionStore;
use super::ids::{CommandId, ExecutionId};

/// Why a command's containers have to be looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupReason {
    /// awman stopped, or its worker failed, while the command ran. Its
    /// `docker run` can have outlived awman, so its container can still appear.
    Restart,
    /// awman stopped the command and could not confirm it.
    StopNotConfirmed,
    /// The owner lease that the command ran under ended. Nothing of it may go
    /// on, not even its teardown.
    LeaseEnded,
}

impl CleanupReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::StopNotConfirmed => "stop_not_confirmed",
            Self::LeaseEnded => "lease_ended",
        }
    }

    /// An unknown reason is handled with the most care.
    fn parse(value: &str) -> Self {
        match value {
            "stop_not_confirmed" => Self::StopNotConfirmed,
            "lease_ended" => Self::LeaseEnded,
            _ => Self::Restart,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCleanup {
    pub command_id: CommandId,
    pub session_id: String,
    pub reason: CleanupReason,
    /// RFC 3339.
    pub created_at: String,
    /// How many tries ended without the confirmation.
    pub attempts: u32,
    pub last_error: Option<String>,
    /// awman stopped since the command ran, so a request of its lost runtime
    /// client can still be under way. Kept beside the reason: a lease that
    /// has ended stays the reason.
    pub restarted: bool,
    /// A try failed. The session refuses new commands.
    pub stuck: bool,
}

/// The runtime that a command launches its containers in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRuntime {
    pub name: String,
    /// `None` when its identity could not be read.
    pub endpoint: Option<String>,
}

pub(super) fn migrate(conn: &Connection) -> Result<(), DataError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS command_cleanups (
            command_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            reason     TEXT NOT NULL,
            created_at TEXT NOT NULL,
            attempts   INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            stuck      INTEGER NOT NULL DEFAULT 0,
            restarted  INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS command_cleanups_session ON command_cleanups (session_id);",
    )?;
    Ok(())
}

/// Whether a command of the session is not confirmed gone. A database that a
/// cleanup reads without migrating it can lack the table.
pub(super) fn session_is_held(conn: &Connection, session: &str) -> Result<bool, DataError> {
    let table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='command_cleanups')",
        [],
        |row| row.get(0),
    )?;
    Ok(table
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM command_cleanups WHERE session_id = ?1)",
            params![session],
            |row| row.get(0),
        )?)
}

pub(super) fn session_is_stuck(conn: &Connection, session: &str) -> Result<bool, DataError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM command_cleanups WHERE session_id = ?1 AND stuck = 1)",
        params![session],
        |row| row.get(0),
    )?)
}

/// The cleanup rows of the shared session database.
#[derive(Clone)]
pub struct CommandCleanupStore {
    store: Arc<SqliteSessionStore>,
}

const ROW: &str =
    "SELECT command_id, session_id, reason, created_at, attempts, last_error, stuck, restarted \
                   FROM command_cleanups";

fn row(row: &Row<'_>) -> rusqlite::Result<CommandCleanup> {
    Ok(CommandCleanup {
        command_id: row.get(0)?,
        session_id: row.get(1)?,
        reason: CleanupReason::parse(&row.get::<_, String>(2)?),
        created_at: row.get(3)?,
        attempts: row.get(4)?,
        last_error: row.get(5)?,
        stuck: row.get(6)?,
        restarted: row.get(7)?,
    })
}

impl CommandCleanupStore {
    pub fn new(store: Arc<SqliteSessionStore>) -> Self {
        Self { store }
    }

    /// Hold the session of `command` until its containers are confirmed gone.
    /// Idempotent. A command that has no row in the database has no session
    /// to hold.
    pub fn insert(&self, command: &CommandId, reason: CleanupReason) -> Result<(), DataError> {
        self.insert_all(std::slice::from_ref(command), reason)
    }

    /// [`Self::insert`] for several commands, in one transaction.
    pub fn insert_all(
        &self,
        commands: &[CommandId],
        reason: CleanupReason,
    ) -> Result<(), DataError> {
        self.store.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            for command in commands {
                Self::insert_in(&tx, command, reason)?;
            }
            Ok(tx.commit()?)
        })
    }

    /// [`Self::insert`] inside the caller's own transaction. The end of a
    /// lease is never replaced as the reason: it is what forbids the command's
    /// teardown.
    pub fn insert_in(
        conn: &Connection,
        command: &CommandId,
        reason: CleanupReason,
    ) -> Result<(), DataError> {
        conn.execute(
            "INSERT INTO command_cleanups (command_id, session_id, reason, created_at, restarted)
             SELECT id, session_id, ?2, ?3, ?4 FROM commands WHERE id = ?1
             ON CONFLICT (command_id) DO UPDATE SET
                 reason = CASE
                     WHEN reason = 'lease_ended' OR excluded.reason = 'stop_not_confirmed'
                     THEN reason ELSE excluded.reason END,
                 restarted = MAX(restarted, excluded.restarted)",
            params![
                command,
                reason.as_str(),
                awman_time::Utc::now().to_rfc3339(),
                reason == CleanupReason::Restart
            ],
        )?;
        Ok(())
    }

    /// Oldest first.
    pub fn list(&self) -> Result<Vec<CommandCleanup>, DataError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("{ROW} ORDER BY created_at, rowid"))?;
            let rows = stmt
                .query_map([], row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn get(&self, command: &CommandId) -> Result<Option<CommandCleanup>, DataError> {
        self.store.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("{ROW} WHERE command_id = ?1"),
                    params![command],
                    row,
                )
                .optional()?)
        })
    }

    pub fn count(&self) -> Result<u64, DataError> {
        self.store.with_conn(|conn| {
            Ok(
                conn.query_row("SELECT COUNT(*) FROM command_cleanups", [], |row| {
                    row.get::<_, i64>(0)
                })? as u64,
            )
        })
    }

    /// The oldest one of the session.
    pub fn of_session(&self, session: &str) -> Result<Option<CommandId>, DataError> {
        self.store.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT command_id FROM command_cleanups WHERE session_id = ?1
                     ORDER BY created_at, rowid LIMIT 1",
                    params![session],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// A try ended without the confirmation: from now on the session refuses
    /// new commands.
    pub fn try_failed(&self, command: &CommandId, error: &str) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE command_cleanups SET attempts = attempts + 1, last_error = ?2, stuck = 1
                 WHERE command_id = ?1",
                params![command, error],
            )?;
            Ok(())
        })
    }

    /// A listing showed no container of the command. More may be needed before
    /// it is confirmed.
    pub fn stopped(&self, command: &CommandId) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE command_cleanups SET stuck = 0 WHERE command_id = ?1 AND stuck = 1",
                params![command],
            )?;
            Ok(())
        })
    }

    /// The runtime confirmed that the command has no container.
    pub fn confirmed_gone(&self, command: &CommandId) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "DELETE FROM command_cleanups WHERE command_id = ?1",
                params![command],
            )?;
            Ok(())
        })
    }

    /// Record where the command's containers are created, before the first one
    /// is. Only the same runtime can tell later that they are gone.
    pub fn record_runtime(
        &self,
        command: &CommandId,
        runtime: &CommandRuntime,
    ) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE commands SET runtime_name = ?2, runtime_endpoint = ?3 WHERE id = ?1",
                params![command, runtime.name, runtime.endpoint],
            )?;
            Ok(())
        })
    }

    /// `None` for a command that launched nothing, or ran before awman
    /// recorded it.
    pub fn runtime_of(&self, command: &CommandId) -> Result<Option<CommandRuntime>, DataError> {
        self.store.with_conn(|conn| {
            let runtime = conn
                .query_row(
                    "SELECT runtime_name, runtime_endpoint FROM commands WHERE id = ?1",
                    params![command],
                    |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?)),
                )
                .optional()?;
            Ok(runtime.and_then(|(name, endpoint)| {
                Some(CommandRuntime {
                    name: name?,
                    endpoint,
                })
            }))
        })
    }

    /// The agent executions of a command. Their containers are named after
    /// them, not after the command.
    pub fn executions(&self, command: &CommandId) -> Result<Vec<ExecutionId>, DataError> {
        self.store.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT execution_id FROM agent_executions WHERE command_id = ?1")?;
            let ids = stmt
                .query_map(params![command], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(store: &SqliteSessionStore) -> CommandId {
        store
            .insert_session("s", "/w", "2026-01-01T00:00:00Z")
            .unwrap();
        let id = CommandId::new();
        store
            .enqueue_command(id.as_str(), "s", "exec prompt", "[]", "/log")
            .unwrap();
        id
    }

    #[test]
    fn the_end_of_a_lease_stays_the_reason_and_a_restart_is_noted_beside_it() {
        use CleanupReason::{LeaseEnded, Restart, StopNotConfirmed};
        for (reasons, kept, restarted) in [
            (&[LeaseEnded, Restart][..], LeaseEnded, true),
            (&[Restart, LeaseEnded], LeaseEnded, true),
            (&[LeaseEnded, StopNotConfirmed], LeaseEnded, false),
            (&[StopNotConfirmed, Restart], Restart, true),
            (&[Restart, StopNotConfirmed], Restart, true),
            (&[StopNotConfirmed, LeaseEnded], LeaseEnded, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(SqliteSessionStore::open(dir.path()).unwrap());
            let id = command(&store);
            let rows = CommandCleanupStore::new(store);
            for reason in reasons {
                rows.insert(&id, *reason).unwrap();
            }
            let row = rows.get(&id).unwrap().unwrap();
            assert_eq!(
                (row.reason, row.restarted),
                (kept, restarted),
                "{reasons:?}"
            );
        }
    }
}
