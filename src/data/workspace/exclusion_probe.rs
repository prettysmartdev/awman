//! No-follow observations of workspace exclusion targets — Layer 0.
//!
//! The pure merge in [`super::exclusions`] never touches a filesystem; it asks
//! a [`WorkspaceExclusionProbe`] what is at each candidate path. The host
//! probe walks from the authorized mount root one component at a time
//! without following links (descriptor-relative `openat`/`fstatat` with
//! `O_NOFOLLOW` on Unix, as `data::fs::repo_tree` does) and reads metadata
//! only: it never opens, lists, walks or changes the excluded content.
//!
//! Only a verified absence is a miss. A symbolic link or reparse point, a
//! non-directory ancestor, a special file or an unreadable component is a
//! [`ProbeProblem`], never a miss.

use std::path::Path;

use crate::data::config::workspace::{WorkspaceExclusionKind, WorkspaceRelativePath};
use crate::data::mount_authority::SourceIdentity;

/// What is at one candidate exclusion target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetObservation {
    /// The target exists with this kind. `components` holds the identity of
    /// every component below the root, in order, the target last.
    Present {
        kind: WorkspaceExclusionKind,
        components: Vec<SourceIdentity>,
    },
    /// A verified absence: `components` holds the identities of the existing
    /// directory ancestors below the root, in order; the next one is absent.
    Missing { components: Vec<SourceIdentity> },
}

impl TargetObservation {
    pub fn is_present(&self) -> bool {
        matches!(self, Self::Present { .. })
    }

    pub fn components(&self) -> &[SourceIdentity] {
        match self {
            Self::Present { components, .. } | Self::Missing { components } => components,
        }
    }
}

/// Why a path could not be observed safely. `at` is the relative prefix
/// (or empty for the root) where the walk stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeProblem {
    pub at: String,
    pub reason: String,
}

impl ProbeProblem {
    fn new(at: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            at: at.into(),
            reason: reason.into(),
        }
    }
}

/// Metadata-only observation of exclusion targets below a mount root.
pub trait WorkspaceExclusionProbe {
    /// The identity of the mount root itself.
    fn root(&self, host_root: &Path) -> Result<SourceIdentity, ProbeProblem>;
    /// What is at `relative` below `host_root`, without following links.
    fn observe(
        &self,
        host_root: &Path,
        relative: &WorkspaceRelativePath,
    ) -> Result<TargetObservation, ProbeProblem>;
}

/// The production probe for host checkouts.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostExclusionProbe;

fn prefix(relative: &WorkspaceRelativePath, count: usize) -> String {
    relative
        .components()
        .take(count)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(unix)]
mod imp {
    use super::*;
    use nix::errno::Errno;
    use nix::fcntl::{openat, AtFlags, OFlag, AT_FDCWD};
    use nix::sys::stat::{fstat, fstatat, FileStat, Mode, SFlag};
    use std::os::fd::OwnedFd;

    const DIR: OFlag = OFlag::O_RDONLY
        .union(OFlag::O_CLOEXEC)
        .union(OFlag::O_DIRECTORY);

    fn identity(stat: &FileStat) -> SourceIdentity {
        // `st_dev`/`st_ino` widths differ by platform.
        #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
        SourceIdentity::from_dev_ino(stat.st_dev as u64, stat.st_ino as u64)
    }

    fn kind(stat: &FileStat) -> SFlag {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
    }

    fn open_root(host_root: &Path) -> Result<(OwnedFd, SourceIdentity), ProbeProblem> {
        let fd = openat(AT_FDCWD, host_root, DIR | OFlag::O_NOFOLLOW, Mode::empty())
            .map_err(|e| ProbeProblem::new("", format!("mount root is unusable: {e}")))?;
        let stat = fstat(&fd)
            .map_err(|e| ProbeProblem::new("", format!("mount root is unusable: {e}")))?;
        Ok((fd, identity(&stat)))
    }

    pub(super) fn root(host_root: &Path) -> Result<SourceIdentity, ProbeProblem> {
        open_root(host_root).map(|(_, id)| id)
    }

    pub(super) fn observe(
        host_root: &Path,
        relative: &WorkspaceRelativePath,
    ) -> Result<TargetObservation, ProbeProblem> {
        let (mut dir, _) = open_root(host_root)?;
        let names: Vec<&str> = relative.components().collect();
        let mut components = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            let at = || prefix(relative, i + 1);
            let last = i + 1 == names.len();
            let stat = match fstatat(&dir, *name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::ENOENT) => return Ok(TargetObservation::Missing { components }),
                Err(e) => return Err(ProbeProblem::new(at(), format!("cannot inspect: {e}"))),
            };
            let id = identity(&stat);
            match kind(&stat) {
                SFlag::S_IFLNK => {
                    return Err(ProbeProblem::new(
                        at(),
                        "is a symbolic link; exclusions never follow links",
                    ))
                }
                SFlag::S_IFREG => {
                    components.push(id);
                    if last {
                        return Ok(TargetObservation::Present {
                            kind: WorkspaceExclusionKind::File,
                            components,
                        });
                    }
                    return Err(ProbeProblem::new(at(), "is a file, not a directory"));
                }
                SFlag::S_IFDIR => {
                    components.push(id);
                    if last {
                        return Ok(TargetObservation::Present {
                            kind: WorkspaceExclusionKind::Directory,
                            components,
                        });
                    }
                    let next = openat(&dir, *name, DIR | OFlag::O_NOFOLLOW, Mode::empty())
                        .map_err(|e| match e {
                            Errno::ELOOP | Errno::ENOTDIR | Errno::ENOENT => {
                                ProbeProblem::new(at(), "was replaced while it was inspected")
                            }
                            e => ProbeProblem::new(at(), format!("cannot open: {e}")),
                        })?;
                    let held = fstat(&next)
                        .map_err(|e| ProbeProblem::new(at(), format!("cannot inspect: {e}")))?;
                    if identity(&held) != id {
                        return Err(ProbeProblem::new(
                            at(),
                            "was replaced while it was inspected",
                        ));
                    }
                    dir = next;
                }
                _ => return Err(ProbeProblem::new(at(), "is a special file")),
            }
        }
        unreachable!("a validated relative path has at least one component")
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    fn identity(path: &Path, at: &str) -> Result<SourceIdentity, ProbeProblem> {
        match SourceIdentity::of_no_follow(path) {
            Ok(Some(id)) => Ok(id),
            Ok(None) => Err(ProbeProblem::new(
                at,
                "this platform offers no stable file identity",
            )),
            Err(e) => Err(ProbeProblem::new(at, e.to_string())),
        }
    }

    pub(super) fn root(host_root: &Path) -> Result<SourceIdentity, ProbeProblem> {
        identity(host_root, "")
    }

    pub(super) fn observe(
        host_root: &Path,
        relative: &WorkspaceRelativePath,
    ) -> Result<TargetObservation, ProbeProblem> {
        let names: Vec<&str> = relative.components().collect();
        let mut path = host_root.to_path_buf();
        let mut components = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            let at = prefix(relative, i + 1);
            path.push(name);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(TargetObservation::Missing { components })
                }
                Err(e) => return Err(ProbeProblem::new(at, format!("cannot inspect: {e}"))),
            };
            let id = identity(&path, &at)?;
            components.push(id);
            let last = i + 1 == names.len();
            if metadata.is_file() {
                if last {
                    return Ok(TargetObservation::Present {
                        kind: WorkspaceExclusionKind::File,
                        components,
                    });
                }
                return Err(ProbeProblem::new(at, "is a file, not a directory"));
            }
            if !metadata.is_dir() {
                return Err(ProbeProblem::new(at, "is a special file"));
            }
            if last {
                return Ok(TargetObservation::Present {
                    kind: WorkspaceExclusionKind::Directory,
                    components,
                });
            }
        }
        unreachable!("a validated relative path has at least one component")
    }
}

impl WorkspaceExclusionProbe for HostExclusionProbe {
    fn root(&self, host_root: &Path) -> Result<SourceIdentity, ProbeProblem> {
        imp::root(host_root)
    }

    fn observe(
        &self,
        host_root: &Path,
        relative: &WorkspaceRelativePath,
    ) -> Result<TargetObservation, ProbeProblem> {
        imp::observe(host_root, relative)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(s: &str) -> WorkspaceRelativePath {
        WorkspaceRelativePath::parse(s).unwrap()
    }

    #[test]
    fn present_missing_and_kinds_are_reported_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("app/node_modules")).unwrap();
        std::fs::write(root.join("app/.env"), "").unwrap();
        let probe = HostExclusionProbe;
        let present = probe.observe(root, &rel("app/node_modules")).unwrap();
        assert!(matches!(
            present,
            TargetObservation::Present {
                kind: WorkspaceExclusionKind::Directory,
                ref components
            } if components.len() == 2
        ));
        assert!(matches!(
            probe.observe(root, &rel("app/.env")).unwrap(),
            TargetObservation::Present {
                kind: WorkspaceExclusionKind::File,
                ..
            }
        ));
        match probe.observe(root, &rel("app/dist/cache")).unwrap() {
            TargetObservation::Missing { components } => assert_eq!(components.len(), 1),
            other => panic!("{other:?}"),
        }
        let problem = probe.observe(root, &rel("app/.env/x")).unwrap_err();
        assert_eq!(problem.at, "app/.env");
        assert!(probe.root(root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_refused_at_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("deps")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("deps"), root.join("node_modules")).unwrap();
        let probe = HostExclusionProbe;
        for (path, at) in [("linked/deps", "linked"), ("node_modules", "node_modules")] {
            let problem = probe.observe(root, &rel(path)).unwrap_err();
            assert_eq!(problem.at, at);
            assert!(problem.reason.contains("symbolic link"), "{problem:?}");
        }
    }
}
