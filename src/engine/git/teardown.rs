//! Worktree teardown with separate directory and registration outcomes.
//!
//! `git worktree remove` deletes the registration even when it could not
//! delete the directory (a read-only subdirectory, a file written while it
//! ran). It then fails, but every retry is refused because the path "is not a
//! working tree", so the directory used to stay on disk forever. Every awman
//! worktree removal goes through [`GitEngine::teardown_worktree`], which
//! finishes the directory itself and otherwise says exactly what remains.

use std::path::{Path, PathBuf};

use super::session_worktree::{failed, run_git};
use super::{host_command, log_git_output, run_git_logged, GitCommand, GitEngine, GitFrontend};
use crate::data::checkout_paths::teardown::{
    make_directories_removable, TeardownRecord, TeardownStore, TreeSnapshot, TEARDOWN_SCHEMA,
};
use crate::data::cleanup::confined::{self, ConfinedRemoval};
use crate::data::cleanup::{NodeIdentity, ResourceIdentity};
use crate::data::error::DataError;
use crate::data::fs::path_guard::TrustedBase;
use crate::engine::error::EngineError;

/// How much the caller was authorised to discard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownMode {
    /// The user chose to discard the worktree, or its work was merged:
    /// `git worktree remove --force`.
    Discard,
    /// Only a clean worktree may go. Git refuses one with changes, and a
    /// file written after Git's check is kept.
    CleanOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryOutcome {
    Removed,
    /// Nothing was there to begin with.
    AlreadyAbsent,
    /// It is still on disk.
    Remaining {
        reason: String,
    },
}

/// What happened to one worktree. Git's registration is gone in every value
/// of this type: a worktree Git refuses to unregister is an `Err` and keeps
/// both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeTeardown {
    pub path: PathBuf,
    pub directory: DirectoryOutcome,
}

impl WorktreeTeardown {
    pub fn is_complete(&self) -> bool {
        !matches!(self.directory, DirectoryOutcome::Remaining { .. })
    }

    /// The sentence for an incomplete teardown.
    pub fn incomplete_reason(&self) -> Option<String> {
        match &self.directory {
            DirectoryOutcome::Remaining { reason } => Some(format!(
                "worktree teardown is incomplete: Git no longer registers {}, but its directory is still on disk ({reason}). `awman clean` lists it and removes it once that is possible",
                self.path.display()
            )),
            _ => None,
        }
    }

    /// Require the directory to be gone too.
    pub fn complete(self) -> Result<(), EngineError> {
        match self.incomplete_reason() {
            None => Ok(()),
            Some(reason) => Err(EngineError::Git(reason)),
        }
    }
}

/// The directory as it was before Git ran.
struct Before {
    node: Option<NodeIdentity>,
    /// Trusted spelling of the parent, and the leaf inside it.
    root: TrustedBase,
    leaf: PathBuf,
    /// `CleanOnly`: what Git is about to check.
    tree: Option<TreeSnapshot>,
}

impl GitEngine {
    /// Remove the worktree at `path`: its registration and its directory.
    ///
    /// `Err` means Git refused (it is locked, dirty in `CleanOnly`, or not a
    /// worktree of `repo`) and nothing was removed. A directory that could
    /// not be deleted is `Ok` with [`DirectoryOutcome::Remaining`], and its
    /// identity is recorded for `awman clean`. The directory is only touched
    /// after Git itself unregistered it, and only while it is the same node.
    pub fn teardown_worktree(
        &self,
        repo: &Path,
        path: &Path,
        mode: TeardownMode,
        sink: Option<&mut dyn GitFrontend>,
    ) -> Result<WorktreeTeardown, EngineError> {
        let before = match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => Some(Before::of(path, &meta, mode)?),
            Ok(_) => {
                return Err(EngineError::Git(format!(
                    "refusing to remove {}: it is a link or a file, not a worktree directory",
                    path.display()
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(EngineError::io(path, e)),
        };
        let was_registered = self.registers_worktree(repo, path)?;
        // Named while the path can still be resolved.
        let kept_forks = crate::data::fs::data_paths::data_home(self.env())
            .map(|home| crate::data::fs::aw_forks::dir(&home, path));

        let text = path
            .to_str()
            .ok_or_else(|| EngineError::Git("worktree path not UTF-8".into()))?;
        let mut args = vec!["worktree", "remove"];
        if mode == TeardownMode::Discard {
            args.push("--force");
        }
        args.push(text);
        let output = match (mode, sink) {
            // Git reads the files to see whether they have changed.
            (TeardownMode::CleanOnly, sink) => {
                let output = host_command::settled_output(self.env(), repo, &args)?;
                if let Some(sink) = sink {
                    sink.command_started(&GitCommand::new(&args));
                    log_git_output(&output, sink);
                }
                output
            }
            (_, Some(sink)) => run_git_logged(self.env(), &args, repo, sink)?,
            (_, None) => run_git(self.env(), repo, &args)?,
        };
        if !output.status.success() && (!was_registered || self.registers_worktree(repo, path)?) {
            return Err(failed(&args, &output));
        }

        let directory = match (before, present(path)) {
            (None, false) => DirectoryOutcome::AlreadyAbsent,
            (Some(_), false) => DirectoryOutcome::Removed,
            (None, true) => DirectoryOutcome::Remaining {
                reason: "it was created while the worktree was being removed".into(),
            },
            (Some(before), true) => match before.finish(path) {
                Ok(()) => DirectoryOutcome::Removed,
                Err(reason) => {
                    let reason = match self.record_leftover(repo, path, &before, &reason) {
                        Ok(()) => reason,
                        Err(e) => {
                            format!("{reason}; its cleanup record could not be saved either: {e}")
                        }
                    };
                    DirectoryOutcome::Remaining { reason }
                }
            },
        };
        let outcome = WorktreeTeardown {
            path: path.to_path_buf(),
            directory,
        };
        if outcome.is_complete() {
            // A record from an earlier attempt names nothing any more.
            if let Err(error) =
                TeardownStore::from_env(self.env()).and_then(|s| s.remove(&trusted(path)))
            {
                tracing::debug!(%error, "could not forget a worktree teardown record");
            }
            // Forks kept for a worktree are of no use once it is gone.
            if let Err(error) =
                kept_forks.and_then(|store| crate::data::fs::aw_forks::remove(&store))
            {
                tracing::debug!(%error, "could not remove a removed worktree's kept aw forks");
            }
        }
        Ok(outcome)
    }

    /// Whether `repo` registers a worktree at `path`, present or not.
    pub fn registers_worktree(&self, repo: &Path, path: &Path) -> Result<bool, EngineError> {
        let wanted = trusted(path);
        Ok(self
            .list_worktree_entries(repo)?
            .iter()
            .any(|entry| entry.path == path || trusted(&entry.path) == wanted))
    }

    fn record_leftover(
        &self,
        repo: &Path,
        path: &Path,
        before: &Before,
        reason: &str,
    ) -> Result<(), DataError> {
        // A replacement at the path is not what was authorised for removal.
        if node_at(path) != before.node {
            return Ok(());
        }
        TeardownStore::from_env(self.env())?.save(&TeardownRecord {
            schema_version: TEARDOWN_SCHEMA,
            repo_root: trusted(repo),
            worktree_path: trusted(path),
            node: before.node,
            leftover: before.may_discard(path).ok().map(|tree| tree.fingerprint()),
            reason: reason.to_string(),
            recorded_at: awman_time::Utc::now(),
        })
    }
}

impl Before {
    fn of(path: &Path, meta: &std::fs::Metadata, mode: TeardownMode) -> Result<Self, EngineError> {
        let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
            return Err(EngineError::Git(format!(
                "refusing to remove {}: it is not a worktree directory",
                path.display()
            )));
        };
        Ok(Self {
            node: NodeIdentity::from_metadata(meta),
            root: TrustedBase::resolve(parent),
            leaf: leaf.into(),
            // An unreadable tree leaves nothing to compare a leftover with.
            tree: (mode == TeardownMode::CleanOnly)
                .then(|| TreeSnapshot::read(path, &mut || Ok(())).unwrap_or_default()),
        })
    }

    /// The leftover, when all of it may be discarded: anything in `Discard`
    /// mode, and in `CleanOnly` mode only entries that were there, unchanged,
    /// when Git found the worktree clean.
    fn may_discard(&self, path: &Path) -> Result<TreeSnapshot, String> {
        let left = TreeSnapshot::read(path, &mut || Ok(())).map_err(|e| e.to_string())?;
        match &self.tree {
            Some(tree) if !left.is_remainder_of(tree) => {
                Err("files were written while it was being removed; they were kept".into())
            }
            _ => Ok(left),
        }
    }

    /// Delete what Git left of the directory.
    fn finish(&self, path: &Path) -> Result<(), String> {
        if self.tree.is_some() {
            self.may_discard(path)?;
        }
        remove_directory(&self.root, &self.leaf, None, self.node, &mut || Ok(()))
            .map_err(|e| e.to_string())
            .and_then(|removal| match removal {
                ConfinedRemoval::Removed { .. } | ConfinedRemoval::AlreadyAbsent => Ok(()),
                ConfinedRemoval::Changed { reason } => Err(reason),
                ConfinedRemoval::Unsupported => Err(confined::UNSUPPORTED_REMOVAL.into()),
            })
    }
}

/// Remove `root/relative` while it is still `node`, first giving the owner
/// access to read-only directories inside it.
pub(crate) fn remove_directory(
    root: &Path,
    relative: &Path,
    root_node: Option<NodeIdentity>,
    node: Option<NodeIdentity>,
    check: &mut dyn FnMut() -> Result<(), DataError>,
) -> Result<ConfinedRemoval, DataError> {
    let identity = ResourceIdentity::confined_path(root, relative, root_node, node)?;
    make_directories_removable(root, relative, node);
    confined::remove(&identity, check)
}

/// `path` with its parent resolved; the leaf itself is never followed.
pub(crate) fn trusted(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(leaf)) => TrustedBase::resolve(parent).join(leaf),
        _ => path.to_path_buf(),
    }
}

fn present(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

fn node_at(path: &Path) -> Option<NodeIdentity> {
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| NodeIdentity::from_metadata(&meta))
}

#[cfg(test)]
mod tests;
