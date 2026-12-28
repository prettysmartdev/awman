//! What a worker session records about its workspace snapshots.
use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

use super::error::DataError;
use super::fs::api_db::SqliteSessionStore;
use super::worker::paths::same_remote;
use super::workspace_snapshot::{SessionSnapshots, SnapshotId, SnapshotKey, WorkspaceSnapshot};

/// Where a snapshot is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotStage {
    /// Only on this machine.
    Pending,
    Stored,
    Failed,
}

impl SnapshotStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Stored => "stored",
            Self::Failed => "failed",
        }
    }
}

/// Why a session has a snapshot in its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    Taken,
    /// The one that the session started from, if it is of the same key.
    From,
    /// Only its number matters: the caller doesn't know it, and the one after
    /// it is never the same as one before it.
    Seen,
}

impl SnapshotKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Taken => "taken",
            Self::From => "from",
            Self::Seen => "seen",
        }
    }
}

/// Why a snapshot was not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotFailure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    pub id: SnapshotId,
    pub tree: String,
    pub head: String,
    pub stage: SnapshotStage,
    pub failure: Option<SnapshotFailure>,
    /// awman removed it from the store, or is doing that.
    pub removed: bool,
    seen: bool,
}

impl SnapshotRow {
    /// It can still be the answer for a workspace that didn't change since.
    pub fn can_be_named_again(&self) -> bool {
        !self.seen && !self.removed && self.stage != SnapshotStage::Failed
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<(), DataError> {
    let add = SqliteSessionStore::add_column_if_missing;
    // JSON of `SessionSnapshots`; NULL without `snapshots`.
    add(conn, "sessions", "snapshots", "TEXT")?;
    // The highest `lease_epoch` that the session has seen.
    add(conn, "sessions", "snapshot_epoch", "INTEGER")?;
    // JSON: the files that awman placed in the clone, with their hashes.
    add(conn, "sessions", "snapshot_placed", "TEXT")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_snapshots (
            position   INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL,
            id         TEXT NOT NULL,
            kind       TEXT NOT NULL,
            tree       TEXT NOT NULL,
            head       TEXT NOT NULL,
            state      TEXT NOT NULL,
            failure_code    TEXT,
            failure_message TEXT,
            removed    INTEGER NOT NULL DEFAULT 0,
            UNIQUE (session_id, id)
        );",
    )?;
    Ok(())
}

const ROW: &str = "SELECT id, tree, head, state, failure_code, failure_message, removed, kind \
                   FROM session_snapshots";

fn row(row: &Row<'_>) -> rusqlite::Result<SnapshotRow> {
    let id: String = row.get(0)?;
    let invalid = |error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    };
    let failure: Option<String> = row.get(4)?;
    Ok(SnapshotRow {
        id: id.parse().map_err(invalid)?,
        tree: row.get(1)?,
        head: row.get(2)?,
        stage: match row.get::<_, String>(3)?.as_str() {
            "pending" => SnapshotStage::Pending,
            "stored" => SnapshotStage::Stored,
            _ => SnapshotStage::Failed,
        },
        failure: match failure {
            Some(code) => Some(SnapshotFailure {
                code,
                message: row.get(5)?,
            }),
            None => None,
        },
        removed: row.get(6)?,
        seen: row.get::<_, String>(7)? == SnapshotKind::Seen.as_str(),
    })
}

impl SqliteSessionStore {
    /// `epoch`: the one the session starts with, if its first snapshot names one.
    pub fn enable_snapshots(
        &self,
        session: &str,
        snapshots: &SessionSnapshots,
        epoch: Option<u64>,
    ) -> Result<(), DataError> {
        let json = serde_json::to_string(snapshots)
            .map_err(|error| DataError::Other(format!("encode snapshots: {error}")))?;
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET snapshots = ?2, snapshot_epoch = ?3 WHERE id = ?1",
                params![session, json, epoch.map(|epoch| epoch as i64)],
            )?;
            Ok(())
        })
    }

    /// Note `epoch` as the highest one that the session has seen. `false`, and
    /// nothing noted, if it has seen a higher one, or if it has an owner lease,
    /// which alone says what its epoch is.
    pub fn raise_snapshot_epoch(&self, session: &str, epoch: u64) -> Result<bool, DataError> {
        self.with_conn(|conn| {
            let raised = conn.execute(
                "UPDATE sessions SET snapshot_epoch = ?2 \
                 WHERE id = ?1 AND COALESCE(snapshot_epoch, 0) <= ?2 \
                 AND NOT EXISTS (SELECT 1 FROM worker_leases l WHERE l.id = sessions.id \
                                 AND l.kind = 'owner' AND l.state != 'released')",
                params![session, epoch as i64],
            )?;
            Ok(raised > 0)
        })
    }

    /// `None` until the session has seen one.
    pub fn snapshot_epoch(&self, session: &str) -> Result<Option<u64>, DataError> {
        self.with_conn(|conn| {
            let sql = "SELECT snapshot_epoch FROM sessions WHERE id = ?1";
            let epoch: Option<i64> = conn.query_row(sql, [session], |row| row.get(0))?;
            Ok(epoch.map(|epoch| epoch as u64))
        })
    }

    /// Record a snapshot as the session's last one. One that was just taken is
    /// `pending`, any other is stored already.
    pub fn insert_snapshot(
        &self,
        session: &str,
        kind: SnapshotKind,
        snapshot: &WorkspaceSnapshot,
    ) -> Result<(), DataError> {
        let stage = match kind {
            SnapshotKind::Taken => SnapshotStage::Pending,
            SnapshotKind::From | SnapshotKind::Seen => SnapshotStage::Stored,
        };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO session_snapshots \
                 (session_id, id, kind, tree, head, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    session,
                    snapshot.id.to_string(),
                    kind.as_str(),
                    snapshot.tree,
                    snapshot.head,
                    stage.as_str()
                ],
            )?;
            Ok(())
        })
    }

    /// Give a `pending` snapshot its final state. One that is final stays so.
    pub fn finish_snapshot(
        &self,
        session: &str,
        id: &SnapshotId,
        result: Result<(), SnapshotFailure>,
    ) -> Result<(), DataError> {
        let stage = match result {
            Ok(()) => SnapshotStage::Stored,
            Err(_) => SnapshotStage::Failed,
        };
        let (code, message) = result.err().map(|f| (f.code, f.message)).unzip();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE session_snapshots SET state = ?3, failure_code = ?4, failure_message = ?5 \
                 WHERE session_id = ?1 AND id = ?2 AND state = 'pending'",
                params![session, id.to_string(), stage.as_str(), code, message],
            )?;
            Ok(())
        })
    }

    /// The files of a `pending` snapshot were only known to the daemon that ran
    /// before this one.
    pub fn fail_lost_snapshots(&self) -> Result<(), DataError> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE session_snapshots SET state = 'failed', failure_code = 'daemon_restarted', \
                 failure_message = 'the daemon stopped before the snapshot was stored' \
                 WHERE state = 'pending'",
                [],
            )?;
            Ok(())
        })
    }

    /// A snapshot that the session's caller can know.
    pub fn snapshot(
        &self,
        session: &str,
        id: &SnapshotId,
    ) -> Result<Option<SnapshotRow>, DataError> {
        self.with_conn(|conn| {
            let sql = format!("{ROW} WHERE session_id = ?1 AND id = ?2 AND kind != 'seen'");
            Ok(conn
                .query_row(&sql, params![session, id.to_string()], row)
                .optional()?)
        })
    }

    pub fn last_snapshot(&self, session: &str) -> Result<Option<SnapshotRow>, DataError> {
        self.with_conn(|conn| {
            let sql = format!("{ROW} WHERE session_id = ?1 ORDER BY position DESC LIMIT 1");
            Ok(conn.query_row(&sql, params![session], row).optional()?)
        })
    }

    /// One more than the highest number of `epoch` that the session has seen, or
    /// that its caller has `kept`, maybe from another session.
    pub fn next_snapshot_number(
        &self,
        session: &str,
        key: &SnapshotKey,
        epoch: u64,
        kept: Option<&SnapshotId>,
    ) -> Result<u64, DataError> {
        let rows = self.snapshots_where("session_id = ?1", session)?;
        let seen = rows.iter().map(|(_, row)| &row.id).chain(kept);
        let numbers = seen
            .filter(|id| id.key() == key && id.epoch() == epoch)
            .map(SnapshotId::number);
        Ok(numbers.max().unwrap_or(0) + 1)
    }

    /// Whether a session here has the snapshot as `pending` or `failed`.
    pub fn snapshot_is_unsafe(&self, id: &SnapshotId) -> Result<bool, DataError> {
        let rows = self.snapshots_where("id = ?1", &id.to_string())?;
        Ok(rows
            .iter()
            .any(|(_, row)| row.stage != SnapshotStage::Stored))
    }

    /// The snapshots that are still on their way from a session here.
    pub fn pending_snapshots(&self) -> Result<Vec<SnapshotId>, DataError> {
        let rows = self.snapshots_where("state = ?1", "pending")?;
        Ok(rows.into_iter().map(|(_, row)| row.id).collect())
    }

    /// Note in every session of the repository that these snapshots are
    /// removed, or with `removed: false` that they are there after all.
    pub fn mark_snapshots_removed(
        &self,
        removed: bool,
        repo_url: &str,
        ids: &[SnapshotId],
    ) -> Result<(), DataError> {
        if ids.is_empty() {
            return Ok(());
        }
        let sessions = self.list_sessions()?;
        let here = sessions.iter().filter(|session| {
            let url = session.repo_url.as_deref().unwrap_or_default();
            session.snapshots.is_some() && (url == repo_url || same_remote(url, repo_url))
        });
        self.with_conn(|conn| {
            let mut mark = conn.prepare(
                "UPDATE session_snapshots SET removed = ?3 \
                 WHERE session_id = ?1 AND id = ?2 AND state = 'stored'",
            )?;
            for session in here {
                for id in ids {
                    mark.execute(params![session.id, id.to_string(), removed])?;
                }
            }
            Ok(())
        })
    }

    fn snapshots_where(
        &self,
        condition: &str,
        value: &str,
    ) -> Result<Vec<(i64, SnapshotRow)>, DataError> {
        self.with_conn(|conn| {
            let sql = ROW.replacen(" FROM", ", position FROM", 1);
            let mut query = conn.prepare(&format!("{sql} WHERE {condition}"))?;
            let rows = query.query_map([value], |found| Ok((found.get(8)?, row(found)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The files that awman placed in the session's clone, with their hashes.
    pub fn placed_files(&self, session: &str) -> Result<BTreeMap<String, String>, DataError> {
        self.with_conn(|conn| {
            let sql = "SELECT snapshot_placed FROM sessions WHERE id = ?1";
            let json: Option<String> = conn.query_row(sql, [session], |row| row.get(0))?;
            let parsed = json.map(|json| serde_json::from_str(&json)).transpose();
            Ok(parsed
                .map_err(|error| DataError::Other(format!("decode placed files: {error}")))?
                .unwrap_or_default())
        })
    }

    pub fn set_placed_files(
        &self,
        session: &str,
        files: &BTreeMap<String, String>,
    ) -> Result<(), DataError> {
        let json = serde_json::to_string(files)
            .map_err(|error| DataError::Other(format!("encode placed files: {error}")))?;
        self.with_conn(|conn| {
            let sql = "UPDATE sessions SET snapshot_placed = ?2 WHERE id = ?1";
            conn.execute(sql, params![session, json])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_refuses_an_epoch_below_the_highest_it_has_seen() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteSessionStore::open(dir.path()).unwrap();
        store
            .insert_session("s", "/w", "2026-01-01T00:00:00Z")
            .unwrap();
        let raise = |epoch| store.raise_snapshot_epoch("s", epoch).unwrap();
        assert!(raise(0) && raise(7) && raise(7));
        assert!(!raise(6));
        assert!(raise(7), "a refused epoch was noted");
        let snapshots = SessionSnapshots {
            key: "k".into(),
            from: None,
        };
        store.enable_snapshots("s", &snapshots, Some(9)).unwrap();
        assert!(!raise(8) && raise((1 << 53) - 1));
        assert_eq!(
            store.get_session("s").unwrap().unwrap().snapshots,
            Some(snapshots)
        );
    }
}
