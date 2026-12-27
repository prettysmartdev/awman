//! Prelaunch worktree ownership guard (WI 0118, F15/L15).
//!
//! The record, the pure cleanup decision and the adoption evidence are in
//! `data::project::worktree_guard`. Session worktree preparation returns this
//! guard, and chat, `exec prompt` and `exec workflow` hold it until a
//! container owns the checkouts ([`LaunchMarker`]). If prelaunch fails or is
//! cancelled first, cleanup removes only clean, unused worktrees this attempt
//! created and reports everything it kept or could not remove. A guard dropped
//! without being settled (a cancelled future, an early return) cleans up the
//! same way.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::worktree_guard::{
    PrelaunchCleanupEntry, PrelaunchCleanupReport, PrelaunchWorktree, PrelaunchWorktreeRecord,
    WorktreeAdoptions, WorktreeCleanupDecision, WorktreeCleanupResult, WorktreeObservation,
    WorktreeOrigin, WorktreeRetainReason,
};
use crate::engine::git::GitEngine;

/// Set by whatever starts a container that mounts the attempt's checkouts.
/// From then on the checkouts are used: prelaunch cleanup no longer applies
/// and postlaunch finalization keeps its own lifecycle.
#[derive(Debug, Clone, Default)]
pub struct LaunchMarker(Arc<AtomicBool>);

impl LaunchMarker {
    pub fn mark(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_marked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A worktree that this invocation's preparation added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub branch: String,
    /// HEAD immediately after the add; `None` when it could not be read, which
    /// keeps the worktree.
    pub commit: Option<String>,
    /// The branch did not exist before, so cleanup may delete it too.
    pub branch_created: bool,
}

/// Holds what one launch attempt prepared.
pub struct PrelaunchWorktreeGuard {
    git: Arc<GitEngine>,
    record: PrelaunchWorktreeRecord,
    launched: LaunchMarker,
    /// Where a cleanup that runs from `Drop` reports.
    reporter: Option<Box<dyn UserMessageSink + Send>>,
    settled: bool,
}

impl std::fmt::Debug for PrelaunchWorktreeGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrelaunchWorktreeGuard")
            .field("record", &self.record)
            .field("launched", &self.launched.is_marked())
            .field("settled", &self.settled)
            .finish_non_exhaustive()
    }
}

impl PrelaunchWorktreeGuard {
    pub fn new(git: Arc<GitEngine>, attempt: uuid::Uuid) -> Self {
        Self {
            git,
            record: PrelaunchWorktreeRecord::new(attempt),
            launched: LaunchMarker::default(),
            reporter: None,
            settled: false,
        }
    }

    pub fn record(&self) -> &PrelaunchWorktreeRecord {
        &self.record
    }

    /// Note a worktree this attempt prepared or adopted.
    pub fn track(&mut self, worktree: PrelaunchWorktree) {
        self.record.worktrees.push(worktree);
    }

    /// Whether this attempt added any worktree, so there is something that
    /// prelaunch cleanup could remove.
    pub fn has_created(&self) -> bool {
        self.record.created().next().is_some()
    }

    /// The marker every container start of this run sets.
    pub fn launch_marker(&self) -> LaunchMarker {
        self.launched.clone()
    }

    pub fn is_launched(&self) -> bool {
        self.launched.is_marked()
    }

    /// Report a cleanup that runs from `Drop` through `sink` instead of the log.
    pub fn report_to(&mut self, sink: Box<dyn UserMessageSink + Send>) {
        self.reporter = Some(sink);
    }

    /// The run or container now owns the checkouts; prelaunch cleanup no
    /// longer applies and postlaunch finalization keeps its lifecycle.
    pub fn transfer(mut self) -> PrelaunchWorktreeRecord {
        self.settled = true;
        std::mem::replace(
            &mut self.record,
            PrelaunchWorktreeRecord::new(uuid::Uuid::nil()),
        )
    }

    /// Prelaunch failed or was cancelled: remove what this attempt created and
    /// nothing used, and report the rest. After a container started this only
    /// transfers ownership and reports nothing.
    pub fn cleanup(mut self, sink: &mut dyn UserMessageSink) -> PrelaunchCleanupReport {
        self.settled = true;
        if self.launched.is_marked() {
            return PrelaunchCleanupReport::default();
        }
        run_cleanup(&self.git, &self.record, &self.launched, sink)
    }

    /// [`Self::cleanup`] when the command failed, [`Self::transfer`] otherwise.
    pub fn settle(self, failed: bool, sink: &mut dyn UserMessageSink) {
        if failed {
            self.cleanup(sink);
        } else {
            self.transfer();
        }
    }
}

impl Drop for PrelaunchWorktreeGuard {
    fn drop(&mut self) {
        if self.settled || self.launched.is_marked() {
            return;
        }
        let mut log = LogSink;
        let sink: &mut dyn UserMessageSink = match self.reporter.as_mut() {
            Some(reporter) => reporter.as_mut(),
            None => &mut log,
        };
        run_cleanup(&self.git, &self.record, &self.launched, sink);
    }
}

struct LogSink;
impl UserMessageSink for LogSink {
    fn write_message(&mut self, message: UserMessage) {
        tracing::warn!(target: "awman::prelaunch", "{}", message.text);
    }
    fn replay_queued(&mut self) {}
}

/// Secondaries are prepared after the primary, so they are handled first.
fn run_cleanup(
    git: &GitEngine,
    record: &PrelaunchWorktreeRecord,
    launched: &LaunchMarker,
    sink: &mut dyn UserMessageSink,
) -> PrelaunchCleanupReport {
    let mut report = PrelaunchCleanupReport::default();
    for worktree in record.worktrees.iter().rev() {
        let result = clean_one(git, worktree, launched);
        if result
            == (WorktreeCleanupResult::Retained {
                reason: WorktreeRetainReason::NotChecked,
            })
        {
            if let Ok(nested) = git.nested_repositories(&worktree.path) {
                nested.report(sink);
            }
        }
        sink.write_message(describe(worktree, &result));
        report.entries.push(PrelaunchCleanupEntry {
            path: worktree.path.clone(),
            branch: worktree.branch.clone(),
            result,
        });
    }
    report.entries.reverse();
    report
}

fn failed(message: impl std::fmt::Display) -> WorktreeCleanupResult {
    WorktreeCleanupResult::Failed {
        message: message.to_string(),
    }
}

fn clean_one(
    git: &GitEngine,
    worktree: &PrelaunchWorktree,
    launched: &LaunchMarker,
) -> WorktreeCleanupResult {
    // The origin alone keeps a worktree this attempt did not create; it is
    // never even inspected.
    if worktree.origin != WorktreeOrigin::CreatedByAttempt {
        return match worktree.cleanup_decision(WorktreeObservation {
            dirty: true,
            head_moved: true,
            used: true,
        }) {
            WorktreeCleanupDecision::Retain(reason) => WorktreeCleanupResult::Retained { reason },
            WorktreeCleanupDecision::Remove => failed("refusing to remove an adopted worktree"),
        };
    }
    let adoptions = match WorktreeAdoptions::from_env(git.env()) {
        Ok(adoptions) => adoptions,
        Err(e) => return failed(format!("cannot prove that it is unused: {e}")),
    };
    let result = adoptions.while_locked(&worktree.path, |adopted| {
        remove_if_unused(git, worktree, adopted || launched.is_marked())
    });
    match result {
        Ok(result) => {
            if result == WorktreeCleanupResult::Removed {
                if let Err(e) = forget_removed_checkout(git, worktree) {
                    return failed(format!(
                        "checkout removed, but its allocation record could not be removed: {e}"
                    ));
                }
                // Best effort: a stale record only ever keeps a worktree, and
                // creation forgets it again.
                if let Err(e) = adoptions.forget(&worktree.path) {
                    tracing::debug!(error = %e, "could not forget a worktree adoption record");
                }
            }
            result
        }
        Err(e) => failed(format!("cannot prove that it is unused: {e}")),
    }
}

/// Forget the allocation record of a checkout this guard removed. The proof
/// that the directory (and, for a branch the record created, the branch) is
/// gone is made while holding the
/// repository's allocation lock, so a concurrent allocation that re-creates
/// the same names cannot have its new record removed.
fn forget_removed_checkout(
    git: &GitEngine,
    worktree: &PrelaunchWorktree,
) -> Result<(), crate::command::error::CommandError> {
    use crate::data::checkout_allocation::CheckoutAllocationStore;
    let store = CheckoutAllocationStore::from_env(git.env())?;
    // Records and locks are keyed by the canonical repository root.
    let Ok(repo_root) = worktree.repo_root.canonicalize() else {
        return Ok(());
    };
    let lock = store.lock(&repo_root)?;
    // A failed query keeps the record: a stale record only ever keeps work.
    if worktree.path.try_exists().unwrap_or(true) {
        return Ok(());
    }
    // The removed leaf can no longer be canonicalized, so resolve its parent
    // and retain the same host spelling used by allocation records.
    let path = match (worktree.path.parent(), worktree.path.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|parent| parent.join(name))
            .unwrap_or_else(|_| worktree.path.clone()),
        _ => worktree.path.clone(),
    };
    let path = crate::data::mount_authority::session_spelling(&path, &worktree.path);
    match git.try_branch_exists(&worktree.repo_root, &worktree.branch) {
        Ok(false) => store.remove_completed_checkout(&lock, &repo_root, &path, &worktree.branch)?,
        // The kept branch existed before this attempt (an explicit or
        // reattached branch): the removed checkout was the allocation's only
        // resource. Forgetting it lets a corrected retry allocate again
        // instead of reporting this attempt's record as another invocation.
        Ok(true) if !worktree.branch_created => {
            store.remove_released_checkout(&lock, &repo_root, &path, &worktree.branch)?
        }
        _ => {}
    }
    Ok(())
}

fn remove_if_unused(
    git: &GitEngine,
    worktree: &PrelaunchWorktree,
    used: bool,
) -> WorktreeCleanupResult {
    match std::fs::symlink_metadata(&worktree.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return WorktreeCleanupResult::Removed
        }
        Err(e) => return failed(format!("cannot inspect it: {e}")),
        Ok(_) => {}
    }
    // A replaced directory or another repository's checkout is never removed.
    if let Err(e) = git.validate_worktree_owner(&worktree.repo_root, &worktree.path) {
        return failed(e);
    }
    let changes = match git.inspect_unused_worktree(
        &worktree.path,
        &worktree.branch,
        worktree.created_at_commit.as_deref(),
    ) {
        Ok(changes) => changes,
        Err(e) => return failed(format!("cannot inspect it: {e}")),
    };
    match worktree.cleanup_decision(WorktreeObservation {
        dirty: changes.dirty,
        head_moved: changes.head_moved,
        used,
    }) {
        WorktreeCleanupDecision::Retain(reason) => WorktreeCleanupResult::Retained { reason },
        WorktreeCleanupDecision::Remove if changes.nested => WorktreeCleanupResult::Retained {
            reason: WorktreeRetainReason::NotChecked,
        },
        WorktreeCleanupDecision::Remove => {
            if let Err(e) = git.remove_clean_worktree(&worktree.repo_root, &worktree.path) {
                return failed(e);
            }
            match &worktree.created_at_commit {
                Some(commit) if worktree.branch_created => {
                    match git.delete_branch_at(&worktree.repo_root, &worktree.branch, commit) {
                        Ok(_) => WorktreeCleanupResult::Removed,
                        Err(e) => failed(format!(
                            "the worktree directory was removed, but its branch could not be deleted: {e}"
                        )),
                    }
                }
                _ => WorktreeCleanupResult::Removed,
            }
        }
    }
}

fn describe(worktree: &PrelaunchWorktree, result: &WorktreeCleanupResult) -> UserMessage {
    let path = worktree.path.display();
    let branch = &worktree.branch;
    let (level, text) = match result {
        WorktreeCleanupResult::Removed => (
            MessageLevel::Info,
            format!(
                "removed the unused worktree {path} (branch {branch}) created for this launch"
            ),
        ),
        WorktreeCleanupResult::Retained { reason } => {
            let why = match reason {
                WorktreeRetainReason::PreExisting => "it existed before this launch",
                WorktreeRetainReason::Resumed => "it belongs to a resumed run",
                WorktreeRetainReason::Dirty => "it has uncommitted changes",
                WorktreeRetainReason::Committed => "it has new commits or another checkout",
                WorktreeRetainReason::NotChecked => {
                    "it holds submodules or nested repositories that were not checked"
                }
                WorktreeRetainReason::Used => "another launch is using it",
                WorktreeRetainReason::OwnershipTransferred => "the run owns it",
            };
            (
                MessageLevel::Warning,
                format!("kept worktree {path} (branch {branch}): {why}"),
            )
        }
        WorktreeCleanupResult::Failed { message } => (
            MessageLevel::Error,
            format!(
                "could not clean up worktree {path} (branch {branch}): {message}. Inspect it before removing it."
            ),
        ),
    };
    UserMessage { level, text }
}
