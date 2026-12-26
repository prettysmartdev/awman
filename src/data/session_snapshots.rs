//! What a worker session records about its workspace snapshots.
use rusqlite::{params, Connection};

use super::error::DataError;
use super::fs::api_db::SqliteSessionStore;
use super::workspace_snapshot::SessionSnapshots;

pub(super) fn migrate(conn: &Connection) -> Result<(), DataError> {
    let add = SqliteSessionStore::add_column_if_missing;
    // JSON of `SessionSnapshots`; NULL without `snapshots`.
    add(conn, "sessions", "snapshots", "TEXT")?;
    // The highest `lease_epoch` that the session has seen.
    add(conn, "sessions", "snapshot_epoch", "INTEGER")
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
    /// nothing noted, if it has seen a higher one.
    pub fn raise_snapshot_epoch(&self, session: &str, epoch: u64) -> Result<bool, DataError> {
        self.with_conn(|conn| {
            let raised = conn.execute(
                "UPDATE sessions SET snapshot_epoch = ?2 \
                 WHERE id = ?1 AND COALESCE(snapshot_epoch, 0) <= ?2",
                params![session, epoch as i64],
            )?;
            Ok(raised > 0)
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
