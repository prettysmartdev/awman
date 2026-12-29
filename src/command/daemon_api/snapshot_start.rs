//! Start a session from a workspace snapshot (`snapshots.from`).
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::command::error::CommandError;
use crate::data::fs::api_db::SqliteSessionStore;
use crate::data::message::RecordingMessageSink;
use crate::data::session_snapshots::SnapshotKind;
use crate::data::workspace_snapshot::{
    SessionSnapshots, SnapshotId, SnapshotKey, WorkspaceSnapshot,
};
use crate::engine::error::EngineError;
use crate::engine::git::remote_push::RemotePushGit;
use crate::engine::git::snapshot::SnapshotMethod;
use crate::engine::git::snapshot_methods::SnapshotStore;
use crate::engine::git::transport::TransportGuard;

/// Runs in a fresh clone with the session's branch checked out, before any
/// agent does.
pub struct SnapshotStart {
    pub store: Arc<SqliteSessionStore>,
    pub session: String,
    pub clone: PathBuf,
    pub branch: Option<String>,
    pub snapshots: SessionSnapshots,
    pub method: SnapshotStore,
}

/// What the session starts with.
enum Start {
    /// The newest commit of its branch, which is checked out already.
    Tip,
    /// These files, on top of this commit.
    Files { tree: String, head: String },
    /// Exactly the snapshot.
    Snapshot,
}

impl SnapshotStart {
    pub fn run(self, guard: &TransportGuard) -> Result<(), CommandError> {
        let own = SnapshotKey::new(&self.snapshots.key);
        let sink = &mut RecordingMessageSink::new();
        let Some(from) = self.snapshots.from.as_deref() else {
            let known = self.method.list(&own, sink, guard)?;
            return self.go_on_from(known);
        };
        let from: SnapshotId = from
            .parse()
            .map_err(|_| CommandError::SnapshotNotFound { id: from.into() })?;
        let git_refs = &self.method.git;
        let mut git = git_refs.engine.isolate_remote_push_guarded(
            &self.clone,
            &git_refs.url,
            git_refs.transport.clone(),
            guard.clone(),
        )?;
        self.method.fetch(&from, &git, sink, guard)?;
        let snapshot = git.read_snapshot(&from, guard)?;
        let known = self.method.list(from.key(), sink, guard)?;
        let start = self.choose(&git, &snapshot, &known, guard)?;
        match &start {
            Start::Tip => {}
            Start::Files { tree, head } => git.put_into_clone(tree, head, guard)?,
            Start::Snapshot => git.put_into_clone(&snapshot.tree, &snapshot.head, guard)?,
        }
        if *from.key() != own {
            // Another line of work, which is only read.
            let known = self.method.list(&own, sink, guard)?;
            return self.go_on_from(known);
        }
        self.go_on_from(known)?;
        if matches!(start, Start::Snapshot) {
            self.store
                .insert_snapshot(&self.session, SnapshotKind::From, &snapshot)?;
        }
        Ok(())
    }

    /// The session's own numbers go on from the newest of each epoch, also
    /// without a snapshot to start from: an earlier session of the key may have
    /// left a ref, and a new snapshot must never look older than that.
    fn go_on_from(&self, known: Vec<SnapshotId>) -> Result<(), CommandError> {
        let mut newest: BTreeMap<u64, SnapshotId> = BTreeMap::new();
        for id in known {
            let known = newest.entry(id.epoch()).or_insert_with(|| id.clone());
            if known.number() < id.number() {
                *known = id;
            }
        }
        for id in newest.into_values() {
            let (tree, head) = (String::new(), String::new());
            let seen = WorkspaceSnapshot { id, tree, head };
            self.store
                .insert_snapshot(&self.session, SnapshotKind::Seen, &seen)?;
        }
        Ok(())
    }

    /// Where to start if the branch has moved on since the snapshot. It matters
    /// who pushed: work that awman pushed later has the snapshot's files in it.
    fn choose(
        &self,
        git: &RemotePushGit,
        snapshot: &WorkspaceSnapshot,
        known: &[SnapshotId],
        guard: &TransportGuard,
    ) -> Result<Start, EngineError> {
        let order = |id: &SnapshotId| (id.epoch(), id.number());
        let mut newer: Vec<_> = known
            .iter()
            .filter(|id| order(id) > order(&snapshot.id))
            .collect();
        newer.sort_by_key(|id| std::cmp::Reverse(order(id)));
        let tip = match &self.branch {
            Some(branch) => git.fetched_branch(branch, guard)?,
            // The default branch is checked out as it is on the remote.
            None => Some(git.head_guarded(guard)?),
        };
        // A push may have ended after the clone was made: its ref is in the list,
        // and its commit isn't here.
        let mut checked_out = true;
        let mut tip = tip;
        if let Some(branch) = &self.branch {
            let mut missing = false;
            for id in &newer {
                missing |= git.resolve_commit(id.commit(), guard)?.is_none();
            }
            if missing {
                let now = self.method.git.fetch_branch(branch, git, guard)?;
                checked_out = now == tip;
                tip = now;
            }
        }
        let Some(tip) = tip else {
            for id in newer {
                let sink = &mut RecordingMessageSink::new();
                self.method.fetch(id, git, sink, guard)?;
                if !git.is_snapshot_commit(id.commit(), guard)? {
                    let commit = id.commit().to_owned();
                    let (tree, head) = (commit.clone(), commit);
                    return Ok(Start::Files { tree, head });
                }
            }
            return Ok(Start::Snapshot);
        };
        for id in newer {
            // The commit of a snapshot is never in a branch.
            if git.is_ancestor(id.commit(), &tip, guard)? {
                return Ok(match checked_out {
                    true => Start::Tip,
                    false => Start::Files {
                        tree: tip.clone(),
                        head: tip,
                    },
                });
            }
        }
        if git.is_ancestor(&tip, &snapshot.head, guard)? {
            return Ok(Start::Snapshot);
        }
        let reason = if git.is_ancestor(&snapshot.head, &tip, guard)? {
            if let Some(tree) = git.merge_onto(snapshot, &tip, guard)? {
                return Ok(Start::Files { tree, head: tip });
            }
            "the changes are in conflict, or Git is older than 2.38"
        } else {
            "both have commits that the other one lacks"
        };
        tracing::warn!(session_id = %self.session, %tip, snapshot = %snapshot.id, reason, "The branch has moved on and could not be merged; the session starts with exactly the snapshot");
        Ok(Start::Snapshot)
    }
}
