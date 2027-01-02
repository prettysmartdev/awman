//! The leases that external owners hold on worker sessions.
//!
//! They sit in the same table as the leases that awman pulls from work
//! servers, told apart by `kind`, with the session's ID as theirs: a session
//! has one owner lease at most, and it is replaced when the next owner takes
//! over. Whether a claim wins is not decided here, see `engine::lease`.
use std::collections::HashMap;

use awman_time::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};

use super::lease_store::LeaseStore;
use crate::data::{
    command_cleanups::{CleanupReason, CommandCleanupStore},
    command_status::{cancelled_result_json, CancelReason, CANCELLED_EXIT_CODE},
    error::DataError,
    fs::api_db::SqliteSessionStore,
    ids::{CommandId, LeaseId},
    push_recovery::with_pushed,
    wire::format_timestamp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerLeaseState {
    Held,
    /// Nobody renewed it in time. The session still belongs to nobody else.
    Expired,
    /// Its owner gave it back, or the session closed. The session is free.
    Released,
}

impl OwnerLeaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Expired => "expired",
            Self::Released => "released",
        }
    }

    /// An unknown state keeps the session closed to everyone but a new owner.
    fn parse(value: &str) -> Self {
        match value {
            "held" => Self::Held,
            "released" => Self::Released,
            _ => Self::Expired,
        }
    }
}

/// The last owner lease of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerLease {
    pub session_id: String,
    pub owner: String,
    pub epoch: u64,
    pub ttl_ms: u64,
    /// On the wall clock. Only a restart decides by it.
    pub expires_at: DateTime<Utc>,
    pub state: OwnerLeaseState,
}

/// Why a request may not touch a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseRefusal {
    /// The session has an owner, and the request names no epoch.
    Required,
    /// The request's epoch is not the one that owns the session now.
    Lost,
}

impl OwnerLease {
    /// Whether a request that names `epoch`, or none, may touch a session
    /// whose last owner lease is `lease`. Here and not in Layer 2, because it
    /// is asked inside the transactions that enqueue a command and close a
    /// session.
    pub fn admits(lease: Option<&Self>, epoch: Option<u64>) -> Result<(), LeaseRefusal> {
        let lease = lease.filter(|lease| lease.state != OwnerLeaseState::Released);
        match (lease, epoch) {
            (None, None) => Ok(()),
            (Some(_), None) => Err(LeaseRefusal::Required),
            (Some(lease), Some(epoch))
                if lease.state == OwnerLeaseState::Held && lease.epoch == epoch =>
            {
                Ok(())
            }
            // Without a lease, the caller believes that it owns what it doesn't.
            _ => Err(LeaseRefusal::Lost),
        }
    }

    pub(in crate::data) fn read(
        conn: &Connection,
        session: &str,
    ) -> Result<Option<Self>, DataError> {
        Ok(conn
            .query_row(&format!("{ROW} AND id = ?1"), [session], row)
            .optional()?)
    }
}

/// The commands that a lease ended with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndedWork {
    /// Were queued. Their rows are `cancelled` now.
    pub queued: Vec<CommandId>,
    /// Are running, and marked to stop.
    pub running: Vec<CommandId>,
    /// Have recorded their own end, which stands.
    pub finishing: Vec<CommandId>,
}

impl EndedWork {
    /// Every command that ends as `cancelled` because of the lease.
    pub fn stopping(&self) -> Vec<CommandId> {
        self.queued.iter().chain(&self.running).cloned().collect()
    }
}

const ROW: &str = "SELECT id, owner, epoch, ttl_ms, expires_at, state FROM worker_leases \
                   WHERE kind = 'owner'";

fn row(row: &Row<'_>) -> rusqlite::Result<OwnerLease> {
    let expires_at: String = row.get(4)?;
    Ok(OwnerLease {
        session_id: row.get(0)?,
        owner: row.get(1)?,
        epoch: row.get::<_, i64>(2)? as u64,
        ttl_ms: row.get::<_, i64>(3)? as u64,
        expires_at: DateTime::parse_from_rfc3339(&expires_at)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?
            .with_timezone(&Utc),
        state: OwnerLeaseState::parse(&row.get::<_, String>(5)?),
    })
}

impl LeaseStore {
    pub fn owner_lease(&self, session: &str) -> Result<Option<OwnerLease>, DataError> {
        self.store.with_conn(|conn| OwnerLease::read(conn, session))
    }

    /// Every session's, by session ID.
    pub fn owner_leases(&self) -> Result<HashMap<String, OwnerLease>, DataError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(ROW)?;
            let leases = stmt
                .query_map([], row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(leases
                .into_iter()
                .map(|lease| (lease.session_id.clone(), lease))
                .collect())
        })
    }

    /// Make `lease` the session's, in place of the one it had, and end all
    /// work that the session has, with `reason`. One transaction: no command
    /// of the new owner can be claimed before the old containers are recorded.
    pub fn replace_owner_lease(
        &self,
        lease: &OwnerLease,
        reason: CancelReason,
    ) -> Result<EndedWork, DataError> {
        self.store.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let raised = tx.execute(
                "UPDATE sessions SET snapshot_epoch = MAX(COALESCE(snapshot_epoch, 0), ?2) \
                 WHERE id = ?1",
                params![lease.session_id, lease.epoch as i64],
            )?;
            if raised == 0 {
                return Err(DataError::Other("the leased session is gone".into()));
            }
            tx.execute(
                "INSERT OR REPLACE INTO worker_leases \
                 (id, kind, server, server_lease_id, epoch, item_id, state, claimed_at, \
                  owner, ttl_ms, expires_at, record) \
                 VALUES (?1, 'owner', '', '', ?2, '', ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    lease.session_id,
                    lease.epoch as i64,
                    lease.state.as_str(),
                    format_timestamp(Utc::now()),
                    lease.owner,
                    lease.ttl_ms as i64,
                    format_timestamp(lease.expires_at),
                    record_for_older_awman(lease.expires_at),
                ],
            )?;
            let ended = end_work(&tx, &lease.session_id, reason)?;
            tx.commit()?;
            Ok(ended)
        })
    }

    /// `false`, and nothing changed, if the lease is not held any more.
    pub fn renew_owner_lease(
        &self,
        session: &str,
        epoch: u64,
        ttl_ms: u64,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, DataError> {
        self.store.with_conn(|conn| {
            let renewed = conn.execute(
                "UPDATE worker_leases SET ttl_ms = ?3, expires_at = ?4 \
                 WHERE id = ?1 AND kind = 'owner' AND epoch = ?2 AND state = 'held'",
                params![
                    session,
                    epoch as i64,
                    ttl_ms as i64,
                    format_timestamp(expires_at)
                ],
            )?;
            Ok(renewed > 0)
        })
    }

    /// End a held lease and all work of its session in one transaction.
    /// `None`, and nothing changed, if it is not held any more.
    pub fn end_owner_lease(
        &self,
        session: &str,
        epoch: u64,
        state: OwnerLeaseState,
        reason: CancelReason,
    ) -> Result<Option<EndedWork>, DataError> {
        self.store.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let ended = tx.execute(
                "UPDATE worker_leases SET state = ?3 \
                 WHERE id = ?1 AND kind = 'owner' AND epoch = ?2 AND state = 'held'",
                params![session, epoch as i64, state.as_str()],
            )?;
            if ended == 0 {
                return Ok(None);
            }
            let work = end_work(&tx, session, reason)?;
            tx.commit()?;
            Ok(Some(work))
        })
    }
}

/// awman 0.15 reads `record` of every row as the lease of a work server, and
/// its worker does not start if one can't be read. So that going back to it
/// stays possible, the record of an owner lease is one that was released
/// long ago. Nothing else reads it.
fn record_for_older_awman(at: DateTime<Utc>) -> String {
    serde_json::json!({
        "id": LeaseId::new(), "server": "", "server_lease_id": "", "epoch": 0,
        "item_id": "",
        "item": {
            "id": "", "title": "", "kind": "prompt", "body": "", "exec": {},
            "repo": {"url": "", "base_ref": "", "branch": ""},
        },
        "job_id": null, "state": "released", "host": {"kind": "daemon"},
        "claimed_at": at, "expires_at": at, "ended_at": at, "terminal": false,
        "remote_input": false, "release": null,
    })
    .to_string()
}

/// Cancel what is queued, mark what runs, and hold the session for every
/// container that may be left. A command that was cancelled before and still
/// waits for its containers to go is marked too: the teardown that it owes
/// must not run in the next owner's workspace.
///
/// Like [`OwnerLease::admits`], this is a rule about leases in Layer 0. Layer
/// 2 (`SessionLeases`) decides when a lease ends and what follows, but the
/// lease row, the commands and their cleanup rows have to change in one
/// transaction, and only this layer can hold one: with a stop of awman in
/// between, a command of the next owner could start beside the old containers.
fn end_work(
    tx: &Transaction<'_>,
    session: &str,
    reason: CancelReason,
) -> Result<EndedWork, DataError> {
    let now = Utc::now().to_rfc3339();
    let queued = tx
        .prepare(&format!(
            "UPDATE commands SET status = 'cancelled', exit_code = ?2, finished_at = ?3, \
             result = {} WHERE session_id = ?1 AND status IN ('queued', 'pending') RETURNING id",
            with_pushed("?4")
        ))?
        .query_map(
            params![
                session,
                CANCELLED_EXIT_CODE,
                now,
                cancelled_result_json(None, reason)
            ],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<CommandId>>>()?;
    let active = tx
        .prepare(
            "SELECT id, completion_recorded FROM commands \
             WHERE session_id = ?1 AND status = 'running'",
        )?
        .query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(CommandId, bool)>>>()?;
    let mut ended = EndedWork {
        queued,
        ..Default::default()
    };
    for (command, recorded) in active {
        CommandCleanupStore::insert_in(tx, &command, CleanupReason::LeaseEnded)?;
        if recorded {
            ended.finishing.push(command);
            continue;
        }
        mark_ended(tx, &command, &now, reason)?;
        ended.running.push(command);
    }
    let owing = tx
        .prepare(
            "SELECT c.id FROM commands c JOIN command_cleanups k ON k.command_id = c.id \
             WHERE c.session_id = ?1 AND c.status = 'cancelled'",
        )?
        .query_map([session], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<CommandId>>>()?;
    for command in owing {
        CommandCleanupStore::insert_in(tx, &command, CleanupReason::LeaseEnded)?;
        mark_ended(tx, &command, &now, reason)?;
    }
    Ok(ended)
}

/// The end of the lease outranks a cancel that was asked for before it:
/// nothing of the command may go on, its teardown included.
fn mark_ended(
    tx: &Transaction<'_>,
    command: &CommandId,
    now: &str,
    reason: CancelReason,
) -> Result<(), DataError> {
    tx.execute(
        "INSERT INTO command_cancellations (command_id, requested_at, reason) \
         VALUES (?1, ?2, ?3) ON CONFLICT (command_id) DO UPDATE SET reason = excluded.reason \
         WHERE reason = 'cancelled'",
        params![command, now, reason.as_str()],
    )?;
    Ok(())
}

impl SqliteSessionStore {
    /// Fix the completion that a running command is about to record. From here
    /// on the end of a lease leaves it alone. If the lease ended first, that
    /// reason is returned instead, and the command ends with it.
    pub fn seal_completion(&self, command: &CommandId) -> Result<Option<CancelReason>, DataError> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE commands SET completion_recorded = 1 WHERE id = ?1 AND status = 'running' \
                 AND NOT EXISTS (SELECT 1 FROM command_cancellations k \
                                 WHERE k.command_id = commands.id AND k.reason != 'cancelled')",
                params![command],
            )?;
            let reason: Option<String> = conn
                .query_row(
                    "SELECT reason FROM command_cancellations \
                     WHERE command_id = ?1 AND reason != 'cancelled'",
                    params![command],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(reason.map(|reason| CancelReason::parse(&reason)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_request_needs_the_epoch_that_owns_the_session_now() {
        let lease = |state| OwnerLease {
            session_id: "ses_1".into(),
            owner: "runner-7".into(),
            epoch: 12,
            ttl_ms: 6000,
            expires_at: Utc::now(),
            state,
        };
        let held = lease(OwnerLeaseState::Held);
        let expired = lease(OwnerLeaseState::Expired);
        let released = lease(OwnerLeaseState::Released);
        let (required, lost) = (Err(LeaseRefusal::Required), Err(LeaseRefusal::Lost));
        for (lease, epoch, expected) in [
            (None, None, Ok(())),
            (None, Some(12), lost),
            (Some(&held), Some(12), Ok(())),
            (Some(&held), None, required),
            (Some(&held), Some(11), lost),
            (Some(&held), Some(13), lost),
            (Some(&expired), Some(12), lost),
            (Some(&expired), None, required),
            (Some(&released), None, Ok(())),
            (Some(&released), Some(12), lost),
        ] {
            assert_eq!(
                OwnerLease::admits(lease, epoch),
                expected,
                "{lease:?} {epoch:?}"
            );
        }
    }

    /// Without it, going back to awman 0.15 leaves its worker unable to start.
    #[test]
    fn an_older_awman_can_read_the_record_as_a_lease_that_is_over() {
        let f = Fixture::new();
        let record: String = f
            .store
            .with_conn(|conn| {
                Ok(conn.query_row("SELECT record FROM worker_leases", [], |row| row.get(0))?)
            })
            .unwrap();
        let read: crate::data::worker::LeaseRecord = serde_json::from_str(&record).unwrap();
        assert!(!read.state.is_active());
        assert_eq!(read.job_id, None);
        assert!(f.rows.list(&Default::default()).unwrap().is_empty());
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Arc<SqliteSessionStore>,
        rows: LeaseStore,
    }

    impl Fixture {
        /// A ready session with the lease of epoch 1.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(SqliteSessionStore::open(dir.path()).unwrap());
            store
                .insert_session("s", "/w", "2026-01-01T00:00:00Z")
                .unwrap();
            let ready = "UPDATE sessions SET setup_status = 'ready'";
            store
                .with_conn(|conn| Ok(conn.execute(ready, [])?))
                .unwrap();
            let rows = LeaseStore::open(store.clone()).unwrap();
            let this = Self {
                _dir: dir,
                store,
                rows,
            };
            assert_eq!(this.take(1).stopping(), []);
            this
        }

        fn take(&self, epoch: u64) -> EndedWork {
            let lease = OwnerLease {
                session_id: "s".into(),
                owner: format!("owner-{epoch}"),
                epoch,
                ttl_ms: 6000,
                expires_at: Utc::now() + awman_time::Duration::seconds(6),
                state: OwnerLeaseState::Held,
            };
            let reason = CancelReason::LeaseLost;
            self.rows.replace_owner_lease(&lease, reason).unwrap()
        }

        fn end(&self, epoch: u64) -> Option<EndedWork> {
            let (state, reason) = (OwnerLeaseState::Expired, CancelReason::LeaseExpired);
            self.rows
                .end_owner_lease("s", epoch, state, reason)
                .unwrap()
        }

        fn enqueue(&self, lease_epoch: Option<u64>) -> Result<CommandId, DataError> {
            let id = CommandId::new();
            let terms = crate::data::fs::api_db::CommandTerms {
                lease_epoch,
                ..Default::default()
            };
            self.store.enqueue_command_with_terms(
                id.as_str(),
                "s",
                "exec prompt",
                "[]",
                "/log",
                &Default::default(),
                &Default::default(),
                terms,
            )?;
            Ok(id)
        }

        fn claim(&self) -> Option<CommandId> {
            let claimed = self.store.claim_next_command("w").unwrap()?;
            Some(CommandId::parse(&claimed.id).unwrap())
        }

        fn status(&self, id: &CommandId) -> String {
            let row = self.store.get_command(id.as_str()).unwrap().unwrap();
            row.status.as_str().into()
        }
    }

    #[test]
    fn the_end_of_a_lease_ends_its_work_and_holds_the_session_until_that_is_gone() {
        let f = Fixture::new();
        let running = f.enqueue(Some(1)).unwrap();
        let queued = f.enqueue(Some(1)).unwrap();
        assert_eq!(f.claim().as_ref(), Some(&running));
        let ended = f.end(1).unwrap();
        assert_eq!(
            (&ended.queued[..], &ended.running[..]),
            (&[queued.clone()][..], &[running.clone()][..])
        );
        assert_eq!(
            (&*f.status(&queued), &*f.status(&running)),
            ("cancelled", "running")
        );
        assert!(f.end(1).is_none(), "a lease ended twice");
        let later = Utc::now() + awman_time::Duration::seconds(6);
        assert!(!f.rows.renew_owner_lease("s", 1, 6000, later).unwrap());
        assert!(matches!(
            f.enqueue(Some(1)),
            Err(DataError::SessionLease(LeaseRefusal::Lost))
        ));

        // The next owner's command waits, also once the row of the last one's
        // is final, for the runtime to confirm that its containers are gone.
        f.take(2);
        assert!(matches!(
            f.enqueue(Some(1)),
            Err(DataError::SessionLease(LeaseRefusal::Lost))
        ));
        assert!(matches!(
            f.enqueue(None),
            Err(DataError::SessionLease(LeaseRefusal::Required))
        ));
        let next = f.enqueue(Some(2)).unwrap();
        let done = crate::data::command_status::CommandStatus::Cancelled;
        f.store
            .complete_command(running.as_str(), done, Some(130), None)
            .unwrap();
        assert_eq!(f.claim(), None);
        crate::data::command_cleanups::CommandCleanupStore::new(f.store.clone())
            .confirmed_gone(&running)
            .unwrap();
        assert_eq!(f.claim(), Some(next));
        assert!(!f.store.raise_snapshot_epoch("s", 9).unwrap());
    }

    #[test]
    fn a_close_is_decided_by_the_lease_of_the_moment_it_is_written() {
        use crate::data::session_status::SessionStatus;
        let f = Fixture::new();
        f.take(2);
        let status = || f.store.get_session("s").unwrap().unwrap().status;
        for (epoch, refusal) in [
            (Some(1), LeaseRefusal::Lost),
            (None, LeaseRefusal::Required),
        ] {
            let closed = f.store.begin_close("s", epoch);
            assert!(matches!(closed, Err(DataError::SessionLease(refused)) if refused == refusal));
            assert_ne!(status(), SessionStatus::Closing);
        }
        assert!(f.store.begin_close("s", Some(2)).unwrap());
        assert_eq!(status(), SessionStatus::Closing);
    }

    #[test]
    fn the_end_of_a_lease_also_ends_what_a_cancelled_command_still_owes() {
        let f = Fixture::new();
        let id = f.enqueue(Some(1)).unwrap();
        f.claim().unwrap();
        let done = crate::data::command_status::CommandStatus::Cancelled;
        f.store
            .complete_command(id.as_str(), done, Some(130), None)
            .unwrap();
        let rows = CommandCleanupStore::new(f.store.clone());
        rows.insert(&id, CleanupReason::StopNotConfirmed).unwrap();
        let ended = f.end(1).unwrap();
        assert_eq!(ended.stopping(), [], "it ended before");
        let row = rows.get(&id).unwrap().unwrap();
        assert_eq!(row.reason, CleanupReason::LeaseEnded);
        let read = |conn: &Connection| crate::data::command_status::CancelRequest::read(conn, &id);
        let request = f.store.with_conn(read).unwrap().unwrap();
        assert_eq!(request.reason, CancelReason::LeaseExpired);
    }

    #[test]
    fn a_completion_and_the_end_of_the_lease_go_by_which_was_recorded_first() {
        // The completion first: it stands, and its containers still go.
        let f = Fixture::new();
        let id = f.enqueue(Some(1)).unwrap();
        f.claim().unwrap();
        assert_eq!(f.store.seal_completion(&id).unwrap(), None);
        let ended = f.end(1).unwrap();
        assert_eq!(ended.finishing, std::slice::from_ref(&id));
        assert_eq!((ended.running, ended.queued), (vec![], vec![]));
        assert_eq!(f.store.seal_completion(&id).unwrap(), None);
        f.take(2);
        f.enqueue(Some(2)).unwrap();
        assert_eq!(f.claim(), None);

        // The end first: whatever the command reports later is discarded.
        let f = Fixture::new();
        let id = f.enqueue(Some(1)).unwrap();
        f.claim().unwrap();
        assert_eq!(f.end(1).unwrap().running, std::slice::from_ref(&id));
        let ended = Some(CancelReason::LeaseExpired);
        assert_eq!(f.store.seal_completion(&id).unwrap(), ended);
    }
}
