//! Shared protected Git plan for a verified linked checkout.

pub(crate) fn worktree_git_overlay(
    git: &crate::engine::git::GitEngine,
    git_root: &std::path::Path,
    worktree_path: &std::path::Path,
) -> Result<Option<crate::data::git_layout::ProtectedGitMounts>, crate::engine::error::EngineError>
{
    git.protected_git_mounts(
        git_root,
        worktree_path,
        std::path::Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH),
        crate::data::workspace::WorkspaceAccess::ReadWrite,
    )
}
