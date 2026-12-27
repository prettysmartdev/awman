//! Prelaunch worktree-creation record (WI 0118, F15/L15).
//!
//! The record, the pure cleanup decision and the private adoption evidence.
//! Layer 2 (`command::project::worktree_guard` and
//! `command::commands::session_worktree`) fills a record while it prepares
//! session worktrees and holds it until the run or container owns the
//! checkouts. If prelaunch fails or is cancelled first, cleanup may remove
//! only what this record proves the attempt created and nothing has used.
use super::{ProjectRevision, RepoBindingId};
use crate::data::{
    config::env::EnvSnapshot,
    error::DataError,
    fs::{data_paths, private_files},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    time::Duration,
};

/// How a worktree came to be part of this attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOrigin {
    /// `git worktree add` by this attempt. The only removable origin.
    CreatedByAttempt,
    /// It existed before this attempt (reused by name, branch or path).
    PreExisting,
    /// A resumed run's worktree.
    Resumed,
}

/// One worktree this attempt prepared or adopted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrelaunchWorktree {
    /// The binding it is a checkout of; `None` for a Default-project session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<RepoBindingId>,
    /// The repository the worktree is registered in.
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub origin: WorktreeOrigin,
    /// The commit the worktree was created at. Cleanup compares it with the
    /// current head: a different head means work was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_commit: Option<String>,
    /// Whether this attempt also created the branch (so cleanup may delete
    /// the branch with the worktree).
    #[serde(default)]
    pub branch_created: bool,
}

/// What cleanup observed about a worktree immediately before deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeObservation {
    /// Uncommitted or untracked changes are present.
    pub dirty: bool,
    /// The head differs from `created_at_commit` (or could not be compared).
    pub head_moved: bool,
    /// A container or run was started with this checkout mounted.
    pub used: bool,
}

/// Why a worktree is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeRetainReason {
    PreExisting,
    Resumed,
    Dirty,
    Committed,
    /// It holds submodules or other repositories that awman does not look
    /// into, so unsaved work in them cannot be ruled out.
    NotChecked,
    Used,
    /// The run or container took ownership; postlaunch finalization applies.
    OwnershipTransferred,
}

/// The cleanup decision for one worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeCleanupDecision {
    Remove,
    Retain(WorktreeRetainReason),
}

impl PrelaunchWorktree {
    /// Decide cleanup from the record and a fresh observation. Removal needs
    /// every condition: created by this attempt, clean, head unmoved, unused.
    pub fn cleanup_decision(&self, seen: WorktreeObservation) -> WorktreeCleanupDecision {
        use WorktreeCleanupDecision::{Remove, Retain};
        match self.origin {
            WorktreeOrigin::PreExisting => Retain(WorktreeRetainReason::PreExisting),
            WorktreeOrigin::Resumed => Retain(WorktreeRetainReason::Resumed),
            WorktreeOrigin::CreatedByAttempt if seen.used => Retain(WorktreeRetainReason::Used),
            WorktreeOrigin::CreatedByAttempt if seen.dirty => Retain(WorktreeRetainReason::Dirty),
            WorktreeOrigin::CreatedByAttempt
                if seen.head_moved || self.created_at_commit.is_none() =>
            {
                Retain(WorktreeRetainReason::Committed)
            }
            WorktreeOrigin::CreatedByAttempt => Remove,
        }
    }
}

/// Everything one launch attempt prepared. Held by the Layer 2 guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrelaunchWorktreeRecord {
    /// Identifies the attempt (the invocation ID when one exists).
    pub attempt: uuid::Uuid,
    #[serde(default)]
    pub worktrees: Vec<PrelaunchWorktree>,
}
impl PrelaunchWorktreeRecord {
    pub fn new(attempt: uuid::Uuid) -> Self {
        Self {
            attempt,
            worktrees: vec![],
        }
    }
    /// The worktrees this attempt created (the only cleanup candidates).
    pub fn created(&self) -> impl Iterator<Item = &PrelaunchWorktree> {
        self.worktrees
            .iter()
            .filter(|w| w.origin == WorktreeOrigin::CreatedByAttempt)
    }
}

/// What cleanup did with one worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum WorktreeCleanupResult {
    Removed,
    Retained {
        reason: WorktreeRetainReason,
    },
    /// Removal was decided but failed; the path is still there.
    Failed {
        message: String,
    },
}

/// The report a failed or cancelled prelaunch gives the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrelaunchCleanupReport {
    #[serde(default)]
    pub entries: Vec<PrelaunchCleanupEntry>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrelaunchCleanupEntry {
    pub path: PathBuf,
    pub branch: String,
    pub result: WorktreeCleanupResult,
}
impl PrelaunchCleanupReport {
    /// Paths that still exist and must be named to the user.
    pub fn retained(&self) -> impl Iterator<Item = &PrelaunchCleanupEntry> {
        self.entries
            .iter()
            .filter(|e| !matches!(e.result, WorktreeCleanupResult::Removed))
    }
    pub fn has_failures(&self) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.result, WorktreeCleanupResult::Failed { .. }))
    }
}

/// How long to wait for another launch's check-and-remove to finish.
const ADOPTION_LOCK_WAIT: Duration = Duration::from_secs(30);

/// Private, cross-process evidence that a launch adopted a worktree it did not
/// create. A worktree with a stable name can be picked up by a second launch
/// while the launch that created it is still preparing; the creator must then
/// treat it as used. A record that cannot be proved absent counts as adopted.
#[derive(Debug, Clone)]
pub struct WorktreeAdoptions {
    root: PathBuf,
}

#[derive(Serialize)]
struct AdoptionRecord<'a> {
    worktree: &'a str,
}

impl WorktreeAdoptions {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_paths::data_home(env)?.join("worktree-adoptions"),
        })
    }

    /// One lock for every record: adoption and check-then-remove never overlap.
    fn lock(&self) -> Result<File, DataError> {
        private_files::create_private_dir(&self.root)?;
        private_files::lock_private_timeout(
            &self.root.join("adoptions.lock"),
            private_files::LockMode::Exclusive,
            ADOPTION_LOCK_WAIT,
            || Ok(()),
        )?
        .ok_or_else(|| DataError::Other("worktree adoption records are busy".into()))
    }

    /// The record path, the same whether or not the worktree exists yet.
    fn record_path(&self, worktree: &Path) -> PathBuf {
        let resolved = std::fs::canonicalize(worktree).unwrap_or_else(|_| {
            match (worktree.parent(), worktree.file_name()) {
                (Some(parent), Some(name)) => std::fs::canonicalize(parent)
                    .map(|parent| parent.join(name))
                    .unwrap_or_else(|_| worktree.to_path_buf()),
                _ => worktree.to_path_buf(),
            }
        });
        let key = ProjectRevision::of_bytes(resolved.as_os_str().as_encoded_bytes());
        self.root.join(format!("{key}.json"))
    }

    /// A launch is about to use an existing worktree.
    pub fn adopt(&self, worktree: &Path) -> Result<(), DataError> {
        let _lock = self.lock()?;
        private_files::write_private_json_atomic(
            &self.record_path(worktree),
            &AdoptionRecord {
                worktree: &worktree.to_string_lossy(),
            },
            || Ok(()),
        )
    }

    /// Create a new worktree at `worktree` with `create`, as one step that no
    /// adoption, cleanup or other creation can interleave with.
    ///
    /// Older evidence for the path is dropped only when the path is absent
    /// under the lock: no launch can be using a worktree that does not exist,
    /// and a launch that lost the creation race (the path exists) never
    /// erases another generation's adoption. If the lock is unavailable the
    /// creation still runs but forgets nothing; a stale record only ever
    /// keeps a worktree.
    pub fn create_at<T>(&self, worktree: &Path, create: impl FnOnce() -> T) -> T {
        let lock = match self.lock() {
            Ok(lock) => lock,
            Err(e) => {
                tracing::debug!(error = %e, "worktree adoption lock unavailable; nothing forgotten");
                return create();
            }
        };
        if matches!(
            std::fs::symlink_metadata(worktree),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        ) {
            if let Err(e) = private_files::remove_private_file(&self.record_path(worktree)) {
                tracing::debug!(error = %e, "could not forget a worktree adoption record");
            }
        }
        let created = create();
        drop(lock);
        created
    }

    /// Drop the record after the worktree was removed.
    pub fn forget(&self, worktree: &Path) -> Result<(), DataError> {
        let _lock = self.lock()?;
        private_files::remove_private_file(&self.record_path(worktree))
    }

    /// Run `act` while no launch can adopt a worktree, telling it whether one
    /// already adopted `worktree`.
    pub fn while_locked<T>(
        &self,
        worktree: &Path,
        act: impl FnOnce(bool) -> T,
    ) -> Result<T, DataError> {
        let _lock = self.lock()?;
        let adopted = !matches!(
            std::fs::symlink_metadata(self.record_path(worktree)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        );
        Ok(act(adopted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worktree(origin: WorktreeOrigin, commit: Option<&str>) -> PrelaunchWorktree {
        PrelaunchWorktree {
            binding: None,
            repo_root: "/repo".into(),
            path: "/repo/.worktrees/x".into(),
            branch: "awman/x".into(),
            origin,
            created_at_commit: commit.map(str::to_string),
            branch_created: true,
        }
    }
    const CLEAN: WorktreeObservation = WorktreeObservation {
        dirty: false,
        head_moved: false,
        used: false,
    };

    #[test]
    fn only_a_clean_unused_worktree_this_attempt_created_is_removed() {
        use WorktreeCleanupDecision::{Remove, Retain};
        let created = worktree(WorktreeOrigin::CreatedByAttempt, Some("abc"));
        assert_eq!(created.cleanup_decision(CLEAN), Remove);
        assert_eq!(
            created.cleanup_decision(WorktreeObservation {
                dirty: true,
                ..CLEAN
            }),
            Retain(WorktreeRetainReason::Dirty)
        );
        assert_eq!(
            created.cleanup_decision(WorktreeObservation {
                head_moved: true,
                ..CLEAN
            }),
            Retain(WorktreeRetainReason::Committed)
        );
        assert_eq!(
            created.cleanup_decision(WorktreeObservation {
                used: true,
                ..CLEAN
            }),
            Retain(WorktreeRetainReason::Used)
        );
        // Without a recorded creation commit "unchanged" cannot be proved.
        assert_eq!(
            worktree(WorktreeOrigin::CreatedByAttempt, None).cleanup_decision(CLEAN),
            Retain(WorktreeRetainReason::Committed)
        );
        assert_eq!(
            worktree(WorktreeOrigin::PreExisting, Some("abc")).cleanup_decision(CLEAN),
            Retain(WorktreeRetainReason::PreExisting)
        );
        assert_eq!(
            worktree(WorktreeOrigin::Resumed, Some("abc")).cleanup_decision(CLEAN),
            Retain(WorktreeRetainReason::Resumed)
        );
    }

    #[test]
    fn the_report_names_everything_that_is_still_on_disk() {
        let mut record = PrelaunchWorktreeRecord::new(uuid::Uuid::nil());
        record
            .worktrees
            .push(worktree(WorktreeOrigin::CreatedByAttempt, Some("abc")));
        record
            .worktrees
            .push(worktree(WorktreeOrigin::PreExisting, None));
        assert_eq!(record.created().count(), 1);
        let entry = |result| PrelaunchCleanupEntry {
            path: "/repo/.worktrees/x".into(),
            branch: "awman/x".into(),
            result,
        };
        let report = PrelaunchCleanupReport {
            entries: vec![
                entry(WorktreeCleanupResult::Removed),
                entry(WorktreeCleanupResult::Retained {
                    reason: WorktreeRetainReason::Dirty,
                }),
                entry(WorktreeCleanupResult::Failed {
                    message: "locked".into(),
                }),
            ],
        };
        assert_eq!(report.retained().count(), 2);
        assert!(report.has_failures());
        assert!(!PrelaunchCleanupReport::default().has_failures());
    }
}
