//! Confined, no-follow inspection and removal of a reviewed path.
//!
//! The one filesystem deletion primitive `awman clean` uses. It acts on a
//! [`ResourceIdentity::ConfinedPath`]: an owned root, a plain relative path
//! beneath it, and the node identities seen at review time. Removal walks
//! from the root through held directory descriptors without following any
//! link, rechecks the root's and the candidate's identity at the mutation
//! boundary, and removes the tree through descriptors only. It therefore
//!
//! - never follows a symlink out of the owned root, at the candidate or on
//!   the way to it;
//! - never removes a replacement: a different node at the reviewed path is
//!   reported as [`ConfinedRemoval::Changed`];
//! - reports a vanished candidate as [`ConfinedRemoval::AlreadyAbsent`];
//! - never crosses into another filesystem mounted inside the tree.
//!
//! Callers hold the category's producer lock around [`remove`]; this module
//! takes no lock of its own.

use std::path::Path;

use crate::data::cleanup::plan::{ByteEstimate, NodeIdentity, ResourceIdentity};
use crate::data::error::DataError;

/// Deepest directory nesting removal or measurement will descend. One
/// descriptor is held per level.
pub const MAX_DEPTH: usize = 200;

/// What [`inspect`] saw at a confined path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedNode {
    /// Identity of the owned root, to be rechecked at removal.
    pub root_node: Option<NodeIdentity>,
    /// Identity of the candidate itself.
    pub node: Option<NodeIdentity>,
    /// Allocated bytes beneath the candidate, each hard-linked file once.
    pub bytes: u64,
    /// Files and directories counted.
    pub entries: u64,
}

impl ConfinedNode {
    /// The size as a plan estimate. Allocation is measured, but blocks
    /// shared outside the tree (hard links, clones) may not be freed.
    pub fn estimate(&self) -> ByteEstimate {
        ByteEstimate::estimated(self.bytes)
    }
}

/// The result of [`remove`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfinedRemoval {
    Removed {
        entries: u64,
    },
    /// Nothing is at the reviewed path any more. Not a deletion.
    AlreadyAbsent,
    /// What is there is not what was reviewed; nothing was removed.
    Changed {
        reason: String,
    },
}

/// Measure the node at `root/relative` without following links.
///
/// `Ok(None)` when it does not exist. A symlink or special file at the
/// candidate, or a link on the way to it, is an error: such a path is never
/// a candidate. `check` is called between entries so a walk can be
/// cancelled or bounded; its error aborts the walk.
pub fn inspect(
    root: &Path,
    relative: &Path,
    check: &mut dyn FnMut() -> Result<(), DataError>,
) -> Result<Option<ConfinedNode>, DataError> {
    // Validates the shape (absolute root, plain relative path).
    ResourceIdentity::confined_path(root, relative, None, None)?;
    imp::inspect(root, relative, check)
}

/// Remove exactly the reviewed node named by `identity`.
///
/// `identity` must be a [`ResourceIdentity::ConfinedPath`]. Where the
/// platform has stable node identities the reviewed `node` is required, and
/// a missing one is reported as `Changed` rather than trusted.
pub fn remove(
    identity: &ResourceIdentity,
    check: &mut dyn FnMut() -> Result<(), DataError>,
) -> Result<ConfinedRemoval, DataError> {
    let ResourceIdentity::ConfinedPath {
        root,
        relative,
        root_node,
        node,
    } = identity
    else {
        return Err(DataError::Other(
            "confined removal needs a confined path identity".into(),
        ));
    };
    ResourceIdentity::confined_path(root, relative, None, None)?;
    imp::remove(root, relative, *root_node, *node, check)
}

#[cfg(unix)]
mod imp {
    use std::collections::HashSet;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;

    use nix::errno::Errno;
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{fstat, fstatat, FileStat, SFlag};
    use nix::unistd::{unlinkat, UnlinkatFlags};

    use super::{ConfinedNode, ConfinedRemoval, MAX_DEPTH};
    use crate::data::cleanup::plan::{NodeIdentity, NodeKind};
    use crate::data::error::DataError;
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};

    type Check<'a> = &'a mut dyn FnMut() -> Result<(), DataError>;

    fn kind(stat: &FileStat) -> SFlag {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
    }

    #[allow(clippy::unnecessary_cast)]
    fn node(stat: &FileStat) -> Option<NodeIdentity> {
        let kind = match kind(stat) {
            SFlag::S_IFDIR => NodeKind::Directory,
            SFlag::S_IFREG => NodeKind::File,
            _ => return None,
        };
        Some(NodeIdentity {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            kind,
        })
    }

    fn io_error(path: &Path, error: impl Into<io::Error>) -> DataError {
        DataError::io(path, error.into())
    }

    fn stat_at(dir: &OwnedFd, name: &OsStr) -> Result<Option<FileStat>, Errno> {
        match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Where the walk from the owned root to the candidate's parent ended.
    enum Parent {
        Open {
            dir: OwnedFd,
            leaf: OsString,
            root: FileStat,
        },
        Absent,
        /// A link or non-directory is on the way.
        Blocked(String),
    }

    fn open_parent(root: &Path, relative: &Path) -> Result<Parent, DataError> {
        let mut dir = match context_root(root, false) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Parent::Absent),
            Err(e) => return Err(io_error(root, e)),
        };
        let root_stat = fstat(&dir).map_err(|e| io_error(root, e))?;
        let mut names: Vec<&OsStr> = relative.iter().collect();
        let leaf = names.pop().expect("validated non-empty").to_os_string();
        for name in names {
            dir = match open_dir_at(&dir, name) {
                Ok(next) => next,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Parent::Absent),
                Err(e)
                    if matches!(
                        e.raw_os_error().map(Errno::from_raw),
                        Some(Errno::ELOOP | Errno::ENOTDIR | Errno::EMLINK)
                    ) =>
                {
                    return Ok(Parent::Blocked(format!(
                        "{} is a link or not a directory",
                        Path::new(name).display()
                    )))
                }
                Err(e) => return Err(io_error(&root.join(relative), e)),
            };
        }
        Ok(Parent::Open {
            dir,
            leaf,
            root: root_stat,
        })
    }

    fn children(dir: &OwnedFd) -> Result<Vec<OsString>, Errno> {
        let mut names = Vec::new();
        for entry in nix::dir::Dir::from_fd(nix::unistd::dup(dir)?)?.into_iter() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        }
        Ok(names)
    }

    pub(super) fn inspect(
        root: &Path,
        relative: &Path,
        check: Check<'_>,
    ) -> Result<Option<ConfinedNode>, DataError> {
        let path = root.join(relative);
        let (dir, leaf, root_stat) = match open_parent(root, relative)? {
            Parent::Open { dir, leaf, root } => (dir, leaf, root),
            Parent::Absent => return Ok(None),
            Parent::Blocked(reason) => {
                return Err(DataError::InvalidPath { path, reason });
            }
        };
        let Some(stat) = stat_at(&dir, &leaf).map_err(|e| io_error(&path, e))? else {
            return Ok(None);
        };
        let Some(identity) = node(&stat) else {
            return Err(DataError::InvalidPath {
                path,
                reason: "is a link or special file, not an owned file or directory".into(),
            });
        };
        let mut measured = ConfinedNode {
            root_node: node(&root_stat),
            node: Some(identity),
            bytes: 0,
            entries: 0,
        };
        let mut seen = HashSet::new();
        measure(&dir, &leaf, &stat, 0, &mut measured, &mut seen, check)
            .map_err(|e| e.into_data(&path))?;
        Ok(Some(measured))
    }

    /// A failure inside a descriptor walk: the caller's own check, or the OS.
    enum WalkError {
        Check(DataError),
        Os(Errno),
        Other(String),
    }

    impl WalkError {
        fn into_data(self, path: &Path) -> DataError {
            match self {
                Self::Check(e) => e,
                Self::Os(e) => io_error(path, e),
                Self::Other(reason) => DataError::InvalidPath {
                    path: path.to_path_buf(),
                    reason,
                },
            }
        }
    }

    impl From<Errno> for WalkError {
        fn from(e: Errno) -> Self {
            Self::Os(e)
        }
    }

    #[allow(clippy::unnecessary_cast)]
    fn measure(
        parent: &OwnedFd,
        name: &OsStr,
        stat: &FileStat,
        depth: usize,
        out: &mut ConfinedNode,
        seen: &mut HashSet<(u64, u64)>,
        check: Check<'_>,
    ) -> Result<(), WalkError> {
        check().map_err(WalkError::Check)?;
        out.entries += 1;
        let allocated = (stat.st_blocks as u64).saturating_mul(512);
        if kind(stat) != SFlag::S_IFDIR {
            // A file with several links is counted once.
            if stat.st_nlink as u64 <= 1 || seen.insert((stat.st_dev as u64, stat.st_ino as u64)) {
                out.bytes = out.bytes.saturating_add(allocated);
            }
            return Ok(());
        }
        out.bytes = out.bytes.saturating_add(allocated);
        if depth >= MAX_DEPTH {
            return Err(WalkError::Other("is nested too deeply to inspect".into()));
        }
        let dir = open_dir_at(parent, name).map_err(|e| {
            WalkError::Os(e.raw_os_error().map(Errno::from_raw).unwrap_or(Errno::EIO))
        })?;
        for child in children(&dir)? {
            let Some(child_stat) = stat_at(&dir, &child)? else {
                continue;
            };
            // Another filesystem mounted inside the tree is not ours to size.
            // Only directories are compared: a union filesystem may report
            // a different device for a file than for its directory.
            if kind(&child_stat) == SFlag::S_IFDIR && child_stat.st_dev != stat.st_dev {
                continue;
            }
            measure(&dir, &child, &child_stat, depth + 1, out, seen, check)?;
        }
        Ok(())
    }

    pub(super) fn remove(
        root: &Path,
        relative: &Path,
        root_node: Option<NodeIdentity>,
        expected: Option<NodeIdentity>,
        check: Check<'_>,
    ) -> Result<ConfinedRemoval, DataError> {
        let path = root.join(relative);
        let changed = |reason: &str| {
            Ok(ConfinedRemoval::Changed {
                reason: reason.to_string(),
            })
        };
        let Some(expected) = expected else {
            return changed("no reviewed identity was recorded for this path");
        };
        let (dir, leaf, root_stat) = match open_parent(root, relative)? {
            Parent::Open { dir, leaf, root } => (dir, leaf, root),
            Parent::Absent => return Ok(ConfinedRemoval::AlreadyAbsent),
            Parent::Blocked(reason) => return Ok(ConfinedRemoval::Changed { reason }),
        };
        if root_node.is_some() && root_node != node(&root_stat) {
            return changed("the owned root was replaced since it was reviewed");
        }
        let Some(stat) = stat_at(&dir, &leaf).map_err(|e| io_error(&path, e))? else {
            return Ok(ConfinedRemoval::AlreadyAbsent);
        };
        if node(&stat) != Some(expected) {
            return changed("the path now names a different file, directory or link");
        }
        check()?;
        let mut entries = 0;
        match expected.kind {
            NodeKind::File => match unlinkat(&dir, leaf.as_os_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) => entries = 1,
                Err(Errno::ENOENT) => return Ok(ConfinedRemoval::AlreadyAbsent),
                Err(e) => return Err(io_error(&path, e)),
            },
            NodeKind::Directory => {
                match remove_tree(&dir, &leaf, Some(expected), 0, &mut entries, check) {
                    Ok(()) => {}
                    Err(WalkError::Other(reason)) if entries == 0 => {
                        return Ok(ConfinedRemoval::Changed { reason })
                    }
                    Err(e) => return Err(e.into_data(&path)),
                }
            }
        }
        Ok(ConfinedRemoval::Removed { entries })
    }

    /// Remove `<parent>/<name>` and everything beneath it through
    /// descriptors. `expected`, when given, is compared against the opened
    /// directory itself, closing the window between the stat and the open.
    #[allow(clippy::unnecessary_cast)]
    fn remove_tree(
        parent: &OwnedFd,
        name: &OsStr,
        expected: Option<NodeIdentity>,
        depth: usize,
        entries: &mut u64,
        check: Check<'_>,
    ) -> Result<(), WalkError> {
        if depth > MAX_DEPTH {
            return Err(WalkError::Other("is nested too deeply to remove".into()));
        }
        let dir = match open_dir_at(parent, name) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(WalkError::Os(
                    e.raw_os_error().map(Errno::from_raw).unwrap_or(Errno::EIO),
                ))
            }
        };
        let stat = fstat(&dir)?;
        if expected.is_some() && node(&stat) != expected {
            return Err(WalkError::Other(
                "the path now names a different directory".into(),
            ));
        }
        for child in children(&dir)? {
            check().map_err(WalkError::Check)?;
            let Some(child_stat) = stat_at(&dir, &child)? else {
                continue;
            };
            if kind(&child_stat) == SFlag::S_IFDIR {
                if child_stat.st_dev != stat.st_dev {
                    return Err(WalkError::Other(format!(
                        "contains a mounted filesystem at {}",
                        Path::new(OsStr::from_bytes(child.as_bytes())).display()
                    )));
                }
                remove_tree(&dir, &child, None, depth + 1, entries, check)?;
            } else {
                // A link is unlinked, never followed.
                match unlinkat(&dir, child.as_os_str(), UnlinkatFlags::NoRemoveDir) {
                    Ok(()) => *entries += 1,
                    Err(Errno::ENOENT) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        match unlinkat(parent, name, UnlinkatFlags::RemoveDir) {
            Ok(()) => *entries += 1,
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod imp {
    //! Portable fallback. There are no stable node identities here, so the
    //! checks are: no component from the root to the candidate is a link or
    //! reparse point, and the candidate is a plain file or directory.
    //! `std::fs::remove_dir_all` does not follow links inside the tree.
    use std::path::Path;

    use super::{ConfinedNode, ConfinedRemoval};
    use crate::data::cleanup::plan::NodeIdentity;
    use crate::data::error::DataError;

    type Check<'a> = &'a mut dyn FnMut() -> Result<(), DataError>;

    /// `Ok(None)`: absent. `Ok(Some(Err(reason)))`: a link is on the way.
    fn plain_node(
        root: &Path,
        relative: &Path,
    ) -> Result<Option<Result<std::fs::Metadata, String>>, DataError> {
        let mut path = root.to_path_buf();
        let mut meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DataError::io(&path, e)),
        };
        for name in relative.iter() {
            if !meta.is_dir() {
                return Ok(Some(Err(format!(
                    "{} is a link or not a directory",
                    path.display()
                ))));
            }
            path.push(name);
            meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(DataError::io(&path, e)),
            };
        }
        if meta.file_type().is_symlink() || !(meta.is_dir() || meta.is_file()) {
            return Ok(Some(Err("the path is a link or special file".to_string())));
        }
        Ok(Some(Ok(meta)))
    }

    fn size(path: &Path, out: &mut ConfinedNode, check: Check<'_>) -> Result<(), DataError> {
        check()?;
        let meta = std::fs::symlink_metadata(path).map_err(|e| DataError::io(path, e))?;
        out.entries += 1;
        if meta.is_dir() {
            for entry in std::fs::read_dir(path).map_err(|e| DataError::io(path, e))? {
                let entry = entry.map_err(|e| DataError::io(path, e))?;
                size(&entry.path(), out, check)?;
            }
        } else if meta.is_file() {
            out.bytes = out.bytes.saturating_add(meta.len());
        }
        Ok(())
    }

    pub(super) fn inspect(
        root: &Path,
        relative: &Path,
        check: Check<'_>,
    ) -> Result<Option<ConfinedNode>, DataError> {
        let path = root.join(relative);
        match plain_node(root, relative)? {
            None => Ok(None),
            Some(Err(reason)) => Err(DataError::InvalidPath { path, reason }),
            Some(Ok(_)) => {
                let mut node = ConfinedNode {
                    root_node: None,
                    node: None,
                    bytes: 0,
                    entries: 0,
                };
                size(&path, &mut node, check)?;
                Ok(Some(node))
            }
        }
    }

    pub(super) fn remove(
        root: &Path,
        relative: &Path,
        _root_node: Option<NodeIdentity>,
        _expected: Option<NodeIdentity>,
        check: Check<'_>,
    ) -> Result<ConfinedRemoval, DataError> {
        let path = root.join(relative);
        let meta = match plain_node(root, relative)? {
            None => return Ok(ConfinedRemoval::AlreadyAbsent),
            Some(Err(reason)) => return Ok(ConfinedRemoval::Changed { reason }),
            Some(Ok(meta)) => meta,
        };
        check()?;
        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Ok(()) => Ok(ConfinedRemoval::Removed { entries: 1 }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(ConfinedRemoval::AlreadyAbsent)
            }
            Err(e) => Err(DataError::io(&path, e)),
        }
    }
}
