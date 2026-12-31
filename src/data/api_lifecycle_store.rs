//! Command-lifecycle tables of the API database: cancel requests and
//! `/v1/worker/runs` linkage (WI 0135).
//!
//! They sit beside `SqliteSessionStore`'s own tables and reach the database
//! only through its public `with_conn`. `CommandLifecycleStore::open` creates
//! them idempotently; every other method is one statement (or one short loop
//! of them) under the store's connection lock. The cancel requests are also
//! written where a lease ends, so `SqliteSessionStore::migrate` creates them.

use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};

use crate::data::command_status::{
    cancelled_result_json, CancelReason, CancelRequest, CANCELLED_EXIT_CODE,
};
use crate::data::error::DataError;
use crate::data::fs::api_db::SqliteSessionStore;
use crate::data::ids::{CommandId, WorkerSessionId};
use crate::data::push_recovery::with_pushed;

/// A `/v1/worker/runs` command and the session created for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub session_id: WorkerSessionId,
    pub command_id: CommandId,
    /// Close the session once the command reaches a terminal status.
    pub close_on_finish: bool,
    pub created_at: String,
}

/// WI 0135 lifecycle tables beside `SqliteSessionStore`'s own. `open` creates
/// them idempotently; every other method is one statement through `with_conn`.
#[derive(Clone)]
pub struct CommandLifecycleStore {
    store: Arc<SqliteSessionStore>,
}

pub(in crate::data) fn migrate_cancellations(conn: &Connection) -> Result<(), DataError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS command_cancellations (
            command_id   TEXT PRIMARY KEY,
            requested_at TEXT NOT NULL
        );",
    )?;
    SqliteSessionStore::add_column_if_missing(
        conn,
        "command_cancellations",
        "reason",
        "TEXT NOT NULL DEFAULT 'cancelled'",
    )
}

impl CancelRequest {
    pub(crate) fn read(conn: &Connection, command: &CommandId) -> Result<Option<Self>, DataError> {
        Ok(conn
            .query_row(
                "SELECT requested_at, reason FROM command_cancellations WHERE command_id = ?1",
                params![command],
                |row| {
                    Ok(Self {
                        requested_at: row.get(0)?,
                        reason: CancelReason::parse(&row.get::<_, String>(1)?),
                    })
                },
            )
            .optional()?)
    }
}

impl CommandLifecycleStore {
    pub fn open(store: Arc<SqliteSessionStore>) -> Result<Self, DataError> {
        store.with_conn(|conn| {
            migrate_cancellations(conn)?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS command_secret_names (
                    command_id TEXT PRIMARY KEY,
                    names_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS runs (
                    session_id      TEXT PRIMARY KEY,
                    command_id      TEXT NOT NULL UNIQUE,
                    close_on_finish INTEGER NOT NULL DEFAULT 0,
                    created_at      TEXT NOT NULL
                );",
            )?;
            Ok(())
        })?;
        Ok(Self { store })
    }

    /// Values have no storage path. Write this marker before queue visibility,
    /// so a crash can never silently run a command without its caller secrets.
    pub fn record_secret_names(
        &self,
        command: &CommandId,
        names: &[&str],
    ) -> Result<(), DataError> {
        let json = serde_json::to_string(names).expect("secret names JSON");
        self.store.with_conn(|conn| {
            conn.execute("INSERT OR REPLACE INTO command_secret_names (command_id, names_json) VALUES (?1, ?2)", params![command, json])?;
            Ok(())
        })
    }

    pub fn secret_names(&self, command: &CommandId) -> Result<Option<Vec<String>>, DataError> {
        self.store.with_conn(|conn| {
            let json: Option<String> = conn
                .query_row(
                    "SELECT names_json FROM command_secret_names WHERE command_id=?1",
                    params![command],
                    |row| row.get(0),
                )
                .optional()?;
            json.map(|json| {
                serde_json::from_str(&json).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            })
            .transpose()
            .map_err(Into::into)
        })
    }

    pub fn remove_secret_names(&self, command: &CommandId) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "DELETE FROM command_secret_names WHERE command_id=?1",
                params![command],
            )?;
            Ok(())
        })
    }

    /// Mark a still-queued command `cancelled` (exit 130). `Ok(true)` when a
    /// row changed; `Ok(false)` when it was no longer queued (a worker claimed
    /// it, or it already finished).
    pub fn cancel_if_queued(
        &self,
        command_id: &CommandId,
        finished_at: &str,
    ) -> Result<bool, DataError> {
        let result = cancelled_result_json(None, CancelReason::Requested);
        self.store.with_conn(|conn| {
            let changed = conn.execute(
                &format!(
                    "UPDATE commands SET status = 'cancelled', exit_code = ?1, finished_at = ?2, result = {}
                     WHERE id = ?4 AND status IN ('queued', 'pending')",
                    with_pushed("?3")
                ),
                params![CANCELLED_EXIT_CODE, finished_at, result, command_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// Mark a `running` command that no worker owns `cancelled` (exit 130,
    /// `cancelled_at` from the request). Only for a row orphaned by a crash; an
    /// owned row is finalised by its worker. `Ok(true)` when a row changed.
    pub fn cancel_if_running(
        &self,
        command_id: &CommandId,
        finished_at: &str,
        request: &CancelRequest,
    ) -> Result<bool, DataError> {
        let result = cancelled_result_json(Some(&request.requested_at), request.reason);
        self.store.with_conn(|conn| {
            let changed = conn.execute(
                &format!(
                    "UPDATE commands SET status = 'cancelled', exit_code = ?1, finished_at = ?2, result = {}
                     WHERE id = ?4 AND status = 'running'
                       AND NOT EXISTS (SELECT 1 FROM agent_executions WHERE command_id = commands.id AND (launch_phase != 'ended' OR pending_events_json IS NOT NULL))",
                    with_pushed("?3")
                ),
                params![CANCELLED_EXIT_CODE, finished_at, result, command_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// Record a cancel request. Idempotent: a repeat keeps the first time.
    pub fn request_cancel(
        &self,
        command_id: &CommandId,
        requested_at: &str,
    ) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO command_cancellations (command_id, requested_at)
                 VALUES (?1, ?2)",
                params![command_id, requested_at],
            )?;
            Ok(())
        })
    }

    pub fn cancel_requested_at(&self, command_id: &CommandId) -> Result<Option<String>, DataError> {
        Ok(self
            .cancel_request(command_id)?
            .map(|request| request.requested_at))
    }

    /// The accepted cancel of a command: a request for it, or the end of the
    /// lease that it ran under.
    pub fn cancel_request(
        &self,
        command_id: &CommandId,
    ) -> Result<Option<CancelRequest>, DataError> {
        self.store
            .with_conn(|conn| CancelRequest::read(conn, command_id))
    }

    /// Bootstrap: every queued command with a cancel marker becomes
    /// `cancelled` (exit 130, result error "cancelled"). Returns their ids.
    pub fn cancel_marked_queued(&self, finished_at: &str) -> Result<Vec<CommandId>, DataError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "UPDATE commands SET status = 'cancelled', exit_code = ?1, finished_at = ?2,
                        result = json_set({}, '$.cancelled_at', (SELECT requested_at FROM
                            command_cancellations k WHERE k.command_id = commands.id))
                 WHERE status IN ('queued', 'pending')
                   AND id IN (SELECT command_id FROM command_cancellations)
                 RETURNING id",
                with_pushed("?3")
            ))?;
            let ids = stmt
                .query_map(
                    params![
                        CANCELLED_EXIT_CODE,
                        finished_at,
                        cancelled_result_json(None, CancelReason::Requested)
                    ],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })
    }

    /// Mark a still-queued command `error` (exit 1) with `result_json`. Used
    /// when a `/v1/worker/runs` setup fails; a command that was already cancelled
    /// keeps `cancelled`.
    pub fn fail_if_queued(
        &self,
        command_id: &str,
        finished_at: &str,
        result_json: &str,
    ) -> Result<bool, DataError> {
        self.store.with_conn(|conn| {
            let changed = conn.execute(
                &format!(
                    "UPDATE commands SET status = 'error', exit_code = 1, finished_at = ?1, result = {}
                     WHERE id = ?3 AND status IN ('queued', 'pending')",
                    with_pushed("?2")
                ),
                params![finished_at, result_json, command_id],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn record_run(&self, run: &RunRecord) -> Result<(), DataError> {
        self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO runs (session_id, command_id, close_on_finish, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    run.session_id,
                    run.command_id,
                    run.close_on_finish,
                    run.created_at
                ],
            )?;
            Ok(())
        })
    }

    /// Every recorded run, oldest first (bootstrap reconciliation).
    pub fn list_runs(&self) -> Result<Vec<RunRecord>, DataError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, command_id, close_on_finish, created_at FROM runs
                 ORDER BY created_at, rowid",
            )?;
            let runs = stmt
                .query_map([], |row| {
                    Ok(RunRecord {
                        session_id: row.get(0)?,
                        command_id: row.get(1)?,
                        close_on_finish: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(runs)
        })
    }

    pub fn run_for_session(
        &self,
        session_id: &WorkerSessionId,
    ) -> Result<Option<RunRecord>, DataError> {
        self.run_where("session_id", session_id.as_str())
    }

    pub fn run_for_command(&self, command_id: &CommandId) -> Result<Option<RunRecord>, DataError> {
        self.run_where("command_id", command_id.as_str())
    }

    /// `column` is one of the two literal names above, never user input.
    fn run_where(&self, column: &'static str, value: &str) -> Result<Option<RunRecord>, DataError> {
        let sql = format!(
            "SELECT session_id, command_id, close_on_finish, created_at FROM runs WHERE {column} = ?1"
        );
        self.store.with_conn(|conn| {
            Ok(conn
                .query_row(&sql, params![value], |row| {
                    Ok(RunRecord {
                        session_id: row.get(0)?,
                        command_id: row.get(1)?,
                        close_on_finish: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                })
                .optional()?)
        })
    }

    /// Remove rows whose session or command no longer exists (called after
    /// the closed-session purge in bootstrap). Returns how many were removed.
    pub fn prune_orphans(&self) -> Result<usize, DataError> {
        self.store.with_conn(|conn| {
            let cancellations = conn.execute(
                "DELETE FROM command_cancellations
                 WHERE command_id NOT IN (SELECT id FROM commands)",
                [],
            )?;
            let runs = conn.execute(
                "DELETE FROM runs WHERE session_id NOT IN (SELECT id FROM sessions)",
                [],
            )?;
            Ok(cancellations + runs)
        })
    }
}
