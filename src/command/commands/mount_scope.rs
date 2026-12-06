//! `MountScope` — Layer 2 helper that decides whether to mount the entire
//! git root or just the current directory when the two differ.

use crate::data::project::ProjectErrorCode;
use std::path::{Path, PathBuf};

use crate::command::error::CommandError;
use crate::data::message::UserMessageSink;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountScopeDecision {
    MountGitRoot,
    MountCurrentDirOnly,
    Abort,
}

pub trait MountScopeFrontend: UserMessageSink + Send + Sync {
    /// Prompt the user when cwd is below git_root. The frontend may apply a
    /// safe default (e.g. API returns `MountGitRoot`).
    fn ask_mount_scope(
        &mut self,
        git_root: &Path,
        cwd: &Path,
    ) -> Result<MountScopeDecision, CommandError>;
}

pub struct MountScope;

/// What [`MountScope::resolve`] decided, with the canonical path to mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountRoot {
    /// The whole Git root (also when the working directory is the root and
    /// nothing was asked).
    GitRoot(PathBuf),
    /// Only the working directory below the Git root.
    CurrentDir(PathBuf),
}

impl MountRoot {
    /// The directory to mount.
    pub fn into_path(self) -> PathBuf {
        match self {
            Self::GitRoot(path) | Self::CurrentDir(path) => path,
        }
    }

    /// The working directory when only it is mounted.
    pub fn current_dir_only(self) -> Option<PathBuf> {
        match self {
            Self::GitRoot(_) => None,
            Self::CurrentDir(path) => Some(path),
        }
    }
}

impl MountScope {
    /// Decide what to mount. Calls the frontend only when the two paths
    /// differ; otherwise the Git root is mounted without asking.
    pub fn resolve(
        cwd: &Path,
        git_root: &Path,
        frontend: &mut dyn MountScopeFrontend,
    ) -> Result<MountRoot, CommandError> {
        let cwd_canon = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let root_canon = git_root
            .canonicalize()
            .unwrap_or_else(|_| git_root.to_path_buf());
        if cwd_canon == root_canon {
            return Ok(MountRoot::GitRoot(root_canon));
        }
        match frontend.ask_mount_scope(&root_canon, &cwd_canon)? {
            MountScopeDecision::MountGitRoot => Ok(MountRoot::GitRoot(root_canon)),
            MountScopeDecision::MountCurrentDirOnly => Ok(MountRoot::CurrentDir(cwd_canon)),
            MountScopeDecision::Abort => Err(CommandError::Aborted),
        }
    }
}

impl MountScope {
    /// Decide the mount root of one project binding (WI 0045).
    ///
    /// `path` is the directory the user picked and `git_root` the Git root
    /// containing it (`None` outside Git). A directory that is its own Git
    /// root binds as `GitRoot`; a plain directory binds as `Directory`. A
    /// directory *inside* a repository needs an explicit `decision`: the
    /// whole Git root or exactly that directory. A parent is never chosen
    /// silently, and `GitRoot` is refused outside Git.
    pub fn resolve_binding(
        path: &Path,
        git_root: Option<&Path>,
        decision: Option<crate::data::project::BindingMountScope>,
    ) -> Result<(PathBuf, crate::data::project::BindingMountScope), CommandError> {
        use crate::data::project::BindingMountScope;
        let unavailable = |reason: String| CommandError::ProjectBindingUnavailable {
            slug: path.display().to_string(),
            reason,
        };
        let path = path
            .canonicalize()
            .map_err(|e| unavailable(format!("cannot resolve {}: {e}", path.display())))?;
        if !path.is_dir() {
            return Err(unavailable(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        let git_root = git_root
            .map(|root| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
            .filter(|root| path.starts_with(root));
        match (git_root, decision) {
            (None, Some(BindingMountScope::GitRoot)) => Err(unavailable(format!(
                "{} is not inside a Git repository; choose directory-only mount scope or select a Git checkout",
                path.display()
            ))),
            (None, _) => Ok((path, BindingMountScope::Directory)),
            (Some(root), None | Some(BindingMountScope::GitRoot)) if root == path => {
                Ok((path, BindingMountScope::GitRoot))
            }
            (Some(_), Some(BindingMountScope::Directory)) => {
                Ok((path, BindingMountScope::Directory))
            }
            (Some(root), Some(BindingMountScope::GitRoot)) => {
                Ok((root, BindingMountScope::GitRoot))
            }
            (Some(root), None) => Err(CommandError::Project(
                crate::command::error::ProjectOpErrorData {
                    code: ProjectErrorCode::ProjectMountScopeRequired,
                    message: format!(
                        "{} is inside the Git repository {}; choose the Git root or exactly this directory",
                        path.display(),
                        root.display()
                    ),
                },
            )),
        }
    }
}
