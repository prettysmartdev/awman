//! Recreation is a run-wide decision: validate every existing checkout before
//! discarding any of them. The owning ProjectWorktreeSet holds the run lease.

use super::*;
use crate::data::project::ProjectErrorCode;

#[derive(Clone)]
pub(super) struct RecreateCheckout {
    pub slug: String,
    pub root: PathBuf,
    pub path: PathBuf,
    pub branch: String,
}

impl RecreateCheckout {
    fn blocked(&self, reason: impl std::fmt::Display) -> CommandError {
        CommandError::ProjectUnavailable {
            name: self.slug.clone(),
            code: ProjectErrorCode::ProjectWorktreeRecreateBlocked,
            reason: format!(
                "cannot recreate repository '{}' at {}: {reason}",
                self.slug,
                self.path.display()
            ),
        }
    }

    fn verify(&self, git: &GitEngine) -> Result<(), CommandError> {
        git.validate_worktree_owner(&self.root, &self.path)
            .map_err(|error| self.blocked(error))?;
        let branch = git
            .try_current_branch(&self.path)
            .map_err(|error| self.blocked(error))?;
        if branch.as_deref() != Some(&self.branch) {
            return Err(self.blocked(format!(
                "expected run branch '{}', found {}; switch it back before recreating",
                self.branch,
                branch.as_deref().unwrap_or("a detached HEAD")
            )));
        }
        let path = self.path.canonicalize().map_err(|e| self.blocked(e))?;
        let entries = git
            .list_worktree_entries(&self.root)
            .map_err(|e| self.blocked(e))?;
        if entries
            .iter()
            .any(|entry| entry.locked && entry.path.canonicalize().ok().as_ref() == Some(&path))
        {
            return Err(
                self.blocked("the worktree is locked; review and unlock it before recreating")
            );
        }
        if entries.iter().any(|entry| {
            entry.branch.as_deref() == Some(&self.branch)
                && entry.path.canonicalize().ok().as_ref() != Some(&path)
        }) {
            return Err(self.blocked("the run branch is also checked out elsewhere"));
        }
        Ok(())
    }
}

pub(super) fn remove_project_checkouts(
    git: &GitEngine,
    planned: &[RecreateCheckout],
    sink: &mut dyn GitFrontend,
) -> Result<(), CommandError> {
    let mut existing = Vec::new();
    for checkout in planned {
        match std::fs::symlink_metadata(&checkout.path) {
            Ok(_) => {
                // A symlink, foreign repository or switched branch must stop
                // the entire operation before even the primary is removed.
                checkout.verify(git)?;
                existing.push(checkout);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(checkout.blocked(error)),
        }
    }
    for checkout in existing {
        checkout.verify(git)?;
        sink.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "recreating worktree for repository '{}' at {} (discarding branch {})",
                checkout.slug,
                checkout.path.display(),
                checkout.branch
            ),
        });
        git.delete_recreated_branch_logged(&checkout.root, &checkout.path, &checkout.branch, sink)
            .map_err(|e| checkout.blocked(e))?;
        git.remove_worktree_logged(&checkout.root, &checkout.path, sink)
            .map_err(|e| checkout.blocked(e))?;
    }
    Ok(())
}
