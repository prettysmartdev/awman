//! What a restart needs to finish the push of a command that had ended.
//!
//! Before a command that awman pushes runs, the state of its branch is saved
//! with it. After a restart nothing else tells an unchanged branch from one
//! that is pushed already. A command whose push is still due stays `running`
//! on its attempt, and its session is held, until the push is resolved.
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer, Serialize};

use super::command_cleanups::{CleanupReason, CommandCleanupStore};
use super::error::DataError;
use super::fs::api_db::{failure_codes, failure_stages, SessionRecord, SqliteSessionStore};
use super::ids::CommandId;

/// The branch of a push session before a command of it ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushBaseline {
    /// `HEAD` of the clone.
    pub head: String,
    /// Where the branch pointed at `origin`. `null`: it was not there.
    #[serde(deserialize_with = "present")]
    pub origin_sha: Option<String>,
    /// `HEAD` had commits that `origin` did not have.
    pub unpublished: bool,
}

/// A missing key is an error, unlike `null`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

/// What was found out about the branch before the command ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedPushBaseline {
    Ready(PushBaseline),
    /// It could not be read, so the command's work can't be pushed.
    Failed {
        stage: String,
        code: String,
    },
}

impl SavedPushBaseline {
    /// Only stages and codes of a push are kept, never a message: that can
    /// have been written by the remote.
    pub fn failed(stage: &str, code: &str) -> Self {
        let (stage, code) = FAILURES
            .into_iter()
            .find(|known| *known == (stage, code))
            .unwrap_or((failure_stages::PUSH, failure_codes::PUSH_FAILED));
        Self::Failed {
            stage: stage.into(),
            code: code.into(),
        }
    }

    fn is_valid(&self) -> bool {
        let is_id = |id: &String| {
            [40, 64].contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        match self {
            Self::Ready(baseline) => {
                is_id(&baseline.head) && baseline.origin_sha.as_ref().is_none_or(is_id)
            }
            Self::Failed { stage, code } => FAILURES.contains(&(stage.as_str(), code.as_str())),
        }
    }
}

const FAILURES: [(&str, &str); 4] = [
    (failure_stages::PUSH, failure_codes::PUSH_FAILED),
    (failure_stages::PUSH, failure_codes::PUSH_UNREACHABLE),
    (failure_stages::GIT_AUTH, failure_codes::GIT_AUTH_FAILED),
    (failure_stages::GIT_AUTH, failure_codes::CREDENTIALS_LOST),
];

const VERSION: u32 = 1;

/// `commands.push_baseline_json`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    attempt: u32,
    baseline: SavedPushBaseline,
}

/// Selects a command whose push a restart still has to finish.
const DEFERRED: &str = "status = 'running' AND push_recovery_attempt = attempt";

/// An SQL expression for the result `json` of the command that is updated,
/// with an explicit `pushed: null` if its session pushes and it says nothing
/// about that.
pub(super) fn with_pushed(json: &str) -> String {
    format!(
        "CASE WHEN EXISTS (SELECT 1 FROM sessions s WHERE s.id = commands.session_id \
         AND s.session_type = 'remote' AND s.push = 1) \
         THEN json_insert({json}, '$.pushed', NULL) ELSE {json} END"
    )
}

pub(super) fn migrate(conn: &Connection) -> Result<(), DataError> {
    let add = SqliteSessionStore::add_column_if_missing;
    add(conn, "commands", "push_baseline_json", "TEXT")?;
    add(conn, "commands", "push_recovery_attempt", "INTEGER")
}

impl SessionRecord {
    /// Whether awman pushes the work of the session's commands.
    pub fn pushes(&self) -> bool {
        self.session_type == "remote" && self.push
    }
}

impl SqliteSessionStore {
    /// `false`, and nothing written, if the attempt does not run any more.
    pub fn save_push_baseline(
        &self,
        command: &CommandId,
        attempt: u32,
        baseline: &SavedPushBaseline,
    ) -> Result<bool, DataError> {
        let stored = Stored {
            version: VERSION,
            attempt,
            baseline: baseline.clone(),
        };
        let json = serde_json::to_string(&stored)
            .map_err(|error| DataError::Other(format!("encode a push baseline: {error}")))?;
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE commands SET push_baseline_json = ?1
                 WHERE id = ?2 AND status = 'running' AND attempt = ?3",
                params![json, command, attempt],
            )?;
            Ok(changed == 1)
        })
    }

    /// `None` if nothing usable was saved for this attempt.
    pub fn push_baseline(
        &self,
        command: &CommandId,
        attempt: u32,
    ) -> Result<Option<SavedPushBaseline>, DataError> {
        let json: Option<String> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT push_baseline_json FROM commands WHERE id = ?1",
                    params![command],
                    |row| row.get(0),
                )
                .optional()?
                .flatten())
        })?;
        Ok(json
            .and_then(|json| serde_json::from_str::<Stored>(&json).ok())
            .filter(|stored| stored.version == VERSION && stored.attempt == attempt)
            .map(|stored| stored.baseline)
            .filter(SavedPushBaseline::is_valid))
    }

    /// Record that the push of a command that has ended is still due, and hold
    /// its session. `false`, and nothing written, if it is not this attempt
    /// that waits for its end.
    pub fn defer_push(&self, command: &CommandId, attempt: u32) -> Result<bool, DataError> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "UPDATE commands SET push_recovery_attempt = attempt
                 WHERE id = ?1 AND status = 'running' AND attempt = ?2
                   AND EXISTS (SELECT 1 FROM agent_executions e
                       WHERE e.execution_id = commands.active_execution_id
                         AND e.attempt = commands.attempt AND e.end_failure_json IS NULL)
                   AND NOT EXISTS (SELECT 1 FROM agent_executions e
                       WHERE e.command_id = commands.id
                         AND (e.launch_phase != 'ended' OR e.pending_events_json IS NOT NULL))",
                params![command, attempt],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            CommandCleanupStore::insert_in(&tx, command, CleanupReason::Restart)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Serialize the last cancel check and the durable completion file with
    /// cancel admission, including requests on another SQLite connection.
    pub fn record_push_completion<T>(
        &self,
        command: &CommandId,
        write: impl FnOnce(Option<super::command_status::CancelRequest>) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let completion = write(super::command_status::CancelRequest::read(&tx, command)?)?;
            tx.commit()?;
            Ok(completion)
        })
    }

    /// Whether the push of this command is still due.
    pub fn is_push_deferred(&self, command: &CommandId) -> Result<bool, DataError> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM commands WHERE id = ?1 AND {DEFERRED})"),
                params![command],
                |row| row.get(0),
            )?)
        })
    }
}

/// Remove the cleanup row of a command, unless its push is still due.
pub(super) fn release_hold(conn: &Connection, command: &CommandId) -> Result<bool, DataError> {
    conn.execute(
        &format!(
            "DELETE FROM command_cleanups WHERE command_id = ?1
             AND NOT EXISTS (SELECT 1 FROM commands WHERE id = ?1 AND {DEFERRED})"
        ),
        params![command],
    )?;
    Ok(!conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM command_cleanups WHERE command_id = ?1)",
        params![command],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::command_status::CommandStatus;
    use std::sync::Arc;

    fn head() -> String {
        "a1".repeat(20)
    }

    fn ready() -> SavedPushBaseline {
        SavedPushBaseline::Ready(PushBaseline {
            head: head(),
            origin_sha: None,
            unpublished: true,
        })
    }

    /// A claimed command, and a way to open its database again.
    fn claimed(dir: &std::path::Path) -> (Arc<SqliteSessionStore>, CommandId) {
        let store = Arc::new(SqliteSessionStore::open(dir).unwrap());
        store
            .insert_session("s", "/w", "2026-01-01T00:00:00Z")
            .unwrap();
        let id = CommandId::new();
        store
            .enqueue_command(id.as_str(), "s", "exec prompt", "[]", "/log")
            .unwrap();
        store.claim_next_command("worker").unwrap().unwrap();
        (store, id)
    }

    fn sql(store: &SqliteSessionStore, text: &str) {
        store
            .with_conn(|conn| Ok(conn.execute_batch(text)?))
            .unwrap();
    }

    #[test]
    fn a_baseline_belongs_to_the_attempt_that_saved_it() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = claimed(dir.path());
        assert_eq!(store.push_baseline(&id, 1).unwrap(), None);
        assert!(!store.save_push_baseline(&id, 2, &ready()).unwrap());
        assert!(store.save_push_baseline(&id, 1, &ready()).unwrap());
        drop(store);
        let store = SqliteSessionStore::open(dir.path()).unwrap();
        assert_eq!(store.push_baseline(&id, 1).unwrap(), Some(ready()));
        assert_eq!(store.push_baseline(&id, 2).unwrap(), None);
        let row = store.get_command(id.as_str()).unwrap().unwrap();
        assert!(store.requeue_interrupted(&row).unwrap());
        assert_eq!(store.push_baseline(&id, 1).unwrap(), None);
        assert!(!store.save_push_baseline(&id, 1, &ready()).unwrap());
    }

    #[test]
    fn a_damaged_baseline_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = claimed(dir.path());
        let head = head();
        for baseline in [
            // `origin_sha` has to be there, also when it is null.
            format!(r#"{{"ready":{{"head":"{head}","unpublished":false}}}}"#),
            r#"{"ready":{"head":"main","origin_sha":null,"unpublished":false}}"#.into(),
            r#"{"failed":{"stage":"push","code":"other"}}"#.into(),
            "7".into(),
        ] {
            let json = format!(r#"{{"version":1,"attempt":1,"baseline":{baseline}}}"#);
            sql(
                &store,
                &format!("UPDATE commands SET push_baseline_json = '{json}'"),
            );
            assert_eq!(store.push_baseline(&id, 1).unwrap(), None, "{json}");
        }
        assert_eq!(
            SavedPushBaseline::failed("git_auth", "git_auth_failed"),
            SavedPushBaseline::Failed {
                stage: "git_auth".into(),
                code: "git_auth_failed".into()
            }
        );
        assert_eq!(
            SavedPushBaseline::failed("push", "cancelled"),
            SavedPushBaseline::failed("push", "push_failed")
        );
    }

    #[test]
    fn a_push_is_only_due_after_an_execution_that_ended_well_and_holds_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = claimed(dir.path());
        assert!(!store.defer_push(&id, 1).unwrap(), "nothing has ended");
        let rows = CommandCleanupStore::new(store.clone());
        assert_eq!(rows.count().unwrap(), 0);

        // As `defer_push` marks it.
        rows.insert(&id, CleanupReason::Restart).unwrap();
        sql(&store, "UPDATE commands SET push_recovery_attempt = 1");
        assert!(store.is_push_deferred(&id).unwrap());
        assert!(!rows.confirmed_gone(&id).unwrap());
        assert_eq!(rows.count().unwrap(), 1);

        store
            .complete_command(id.as_str(), CommandStatus::Error, Some(1), None)
            .unwrap();
        assert!(!store.is_push_deferred(&id).unwrap());
        assert!(rows.confirmed_gone(&id).unwrap());
        assert_eq!(rows.count().unwrap(), 0);
    }
}
