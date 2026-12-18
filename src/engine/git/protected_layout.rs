//! Host derivation of the protected Git view (WI 0148).
//!
//! Layer 1 asks Git which common directory a checkout belongs to and
//! reuses [`GitEngine::validate_worktree_owner`] for linked checkouts; the
//! Layer 0 [`ProtectedGitLayout`] then inspects the verified structure. No
//! guest-written pointer chooses a mount source: a linked checkout's common
//! directory is the one Git reports for the trusted invocation root, and the
//! checkout's own registration must agree with it in both directions.

use std::path::{Path, PathBuf};

use crate::data::git_layout::{
    ensure_registry_dir, CheckoutKind, GitLayoutError, PresentOptionalPaths, ProtectedGitLayout,
    ProtectedGitMounts,
};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::error::EngineError;

use super::{host_command, GitEngine};

impl From<GitLayoutError> for EngineError {
    fn from(error: GitLayoutError) -> Self {
        match error {
            GitLayoutError::Unsupported { path, reason } => {
                EngineError::UnsupportedGitLayout { path, reason }
            }
        }
    }
}

impl GitEngine {
    /// The authorized Git layout of `checkout`, which must be `git_root`'s
    /// main checkout or one of its verified linked worktrees. `Ok(None)` when
    /// `checkout` has no Git view (not a Git checkout; a `.git` pointer that
    /// is not a linked worktree of `git_root`'s repository gets no mount, as
    /// before). An unsupported or unverifiable layout is
    /// [`EngineError::UnsupportedGitLayout`].
    pub fn protected_layout(
        &self,
        git_root: &Path,
        checkout: &Path,
    ) -> Result<Option<ProtectedGitLayout>, EngineError> {
        let dot_git = checkout.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            if checkout.exists() {
                ProtectedGitLayout::inspect(checkout, &[])?;
            }
            return Ok(None);
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let layout = ProtectedGitLayout::inspect(checkout, &[])?.ok_or_else(|| {
                EngineError::UnsupportedGitLayout {
                    path: dot_git.clone(),
                    reason: "`.git` could not be inspected".into(),
                }
            })?;
            // The checkout must be the main checkout of the invoking
            // repository, as Git itself reports it.
            let common = self.common_dir(git_root)?;
            if common != layout.common_dir() {
                return Err(EngineError::UnsupportedGitLayout {
                    path: dot_git,
                    reason: "the checkout's Git directory is not the invoking repository's common directory"
                        .into(),
                });
            }
            return Ok(Some(layout));
        }
        if meta.is_file() {
            let common = self.common_dir(git_root)?;
            let pointer = std::fs::read_to_string(&dot_git).unwrap_or_default();
            if let Some(target) = pointer.trim_end().strip_prefix("gitdir: ") {
                if checkout.join(target).canonicalize().ok().as_deref() == Some(common.as_path()) {
                    if common.starts_with(checkout) {
                        return Err(EngineError::UnsupportedGitLayout { path: dot_git, reason: "the common Git directory has a second writable name inside the workspace".into() });
                    }
                    return Ok(None);
                }
            }
            let common = self.validate_worktree_owner(git_root, checkout)?;
            let layout = ProtectedGitLayout::inspect(checkout, std::slice::from_ref(&common))?
                .ok_or_else(|| EngineError::UnsupportedGitLayout {
                    path: dot_git.clone(),
                    reason: "the linked worktree's registration does not verify".into(),
                })?;
            if layout.kind() != CheckoutKind::Linked || layout.common_dir() != common {
                return Err(EngineError::UnsupportedGitLayout {
                    path: dot_git,
                    reason: "the linked worktree's common directory changed during inspection"
                        .into(),
                });
            }
            return Ok(Some(layout));
        }
        // Symlinks and special files.
        ProtectedGitLayout::inspect(checkout, &[])?;
        Err(EngineError::UnsupportedGitLayout {
            path: dot_git,
            reason: "`.git` is neither a directory nor a regular file".into(),
        })
    }

    /// The protected mount plan for `checkout` mounted at `workspace_guest`
    /// with `access`. `Ok(None)` means no Git view (see
    /// [`Self::protected_layout`]), and also a linked worktree on a host
    /// whose paths a Linux guest cannot spell (Windows): the view lives at
    /// the host-absolute path, so such launches run without Git metadata, as
    /// before; nothing protected is exposed.
    ///
    /// For a writable main checkout this creates the absent, empty
    /// `worktrees` registry directory (the protection's mount point) and
    /// nothing else.
    pub fn protected_git_mounts(
        &self,
        git_root: &Path,
        checkout: &Path,
        workspace_guest: &Path,
        access: WorkspaceAccess,
    ) -> Result<Option<ProtectedGitMounts>, EngineError> {
        let Some(layout) = self.protected_layout(git_root, checkout)? else {
            return Ok(None);
        };
        if layout.kind() == CheckoutKind::Linked && !cfg!(unix) {
            return Ok(None);
        }
        Ok(Some(plan_layout(&layout, workspace_guest, access)?))
    }

    /// Canonical common Git directory of `root` as Git reports it.
    fn common_dir(&self, root: &Path) -> Result<PathBuf, EngineError> {
        let output = host_command::command(&self.env, root)?
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(root)
            .output()
            .map_err(|e| EngineError::Git(format!("invoke `git rev-parse`: {e}")))?;
        if !output.status.success() {
            return Err(EngineError::UnsupportedGitLayout {
                path: root.to_path_buf(),
                reason: "Git cannot resolve the repository's common directory".into(),
            });
        }
        let common =
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end_matches(['\n', '\r']));
        common
            .canonicalize()
            .map_err(|e| EngineError::UnsupportedGitLayout {
                path: common,
                reason: format!("the common Git directory cannot be resolved: {e}"),
            })
    }
}

/// Plan an inspected layout: create the registry mount point for a writable
/// main checkout, observe optional sources and derive the mounts.
pub fn plan_layout(
    layout: &ProtectedGitLayout,
    workspace_guest: &Path,
    access: WorkspaceAccess,
) -> Result<ProtectedGitMounts, EngineError> {
    if layout.kind() == CheckoutKind::Main && !access.is_read_only() {
        ensure_registry_dir(layout)?;
    }
    let present = PresentOptionalPaths::observe(layout);
    Ok(layout.plan(workspace_guest, access, &present)?)
}
