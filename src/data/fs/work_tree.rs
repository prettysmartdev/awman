//! Read files of a work tree that an agent may be changing at this moment.
//!
//! Each directory on the way to a file is opened relative to the one before
//! it, without following links, and kept open. So a directory that is swapped
//! for a link, before or during the read, never leads out of the work tree.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Component, Path};

/// What a path of the work tree was when it was opened.
pub enum WorkTreeEntry {
    File {
        file: File,
        /// `None` where the platform has no executable bit.
        executable: Option<bool>,
    },
    /// A symbolic link, with its target as Git stores it.
    Link(Vec<u8>),
    Directory {
        empty: bool,
    },
    /// Nothing that Git could track: gone, behind a link, a FIFO or a device.
    Absent,
}

/// What a Git index records about a regular file. Times are the lower 32 bits
/// of the seconds, and the nanoseconds.
#[derive(PartialEq, Eq)]
pub struct FileStat {
    pub size: u64,
    /// `None` where the platform has no executable bit.
    pub executable: Option<bool>,
    pub modified: (u32, u32),
    /// `None` where Git records none of it.
    pub inode: Option<InodeStat>,
}

#[derive(PartialEq, Eq)]
pub struct InodeStat {
    pub changed: (u32, u32),
    pub number: u64,
    pub uid: u32,
    pub gid: u32,
}

pub struct WorkTree(platform::Root);

impl WorkTree {
    pub fn open(root: &Path) -> io::Result<Self> {
        platform::root(root).map(Self)
    }

    pub fn entry(&self, relative: &Path) -> io::Result<WorkTreeEntry> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::entry(&self.0, parents, name)
    }

    /// The data of a regular file, without opening it where that is possible.
    /// `None` for everything that [`Self::entry`] calls something else.
    pub fn stat_file(&self, relative: &Path) -> io::Result<Option<FileStat>> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::stat_file(&self.0, parents, name)
    }

    /// Whether nothing at all is at a path that [`Self::entry`] calls absent:
    /// no link on the way to it, and no FIFO or device.
    pub fn is_missing(&self, relative: &Path) -> io::Result<bool> {
        let mut path = std::path::PathBuf::new();
        for part in relative.components() {
            path.push(part);
            match self.entry(&path)? {
                WorkTreeEntry::Directory { .. } => {}
                WorkTreeEntry::Absent => return platform::is_missing(&self.0, &path),
                WorkTreeEntry::File { .. } | WorkTreeEntry::Link(_) => return Ok(false),
            }
        }
        Ok(false)
    }
}

fn names(relative: &Path) -> io::Result<Vec<&OsStr>> {
    relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        })
        .collect()
}

#[cfg(unix)]
mod platform {
    use super::{FileStat, InodeStat, WorkTreeEntry};
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};
    use nix::errno::Errno;
    use nix::fcntl::{openat, readlinkat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, Mode, SFlag};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    pub(super) type Root = OwnedFd;

    pub(super) fn root(root: &Path) -> io::Result<Root> {
        context_root(root, false)
    }

    pub(super) fn entry(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
    ) -> io::Result<WorkTreeEntry> {
        match open(root, parents, name) {
            Err(error) if is_absent(&error) => Ok(WorkTreeEntry::Absent),
            result => result,
        }
    }

    fn is_absent(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error().map(Errno::from_raw),
            Some(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP)
        )
    }

    pub(super) fn stat_file(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
    ) -> io::Result<Option<FileStat>> {
        let stat = || -> io::Result<_> {
            let mut dir = None;
            for parent in parents {
                dir = Some(open_dir_at(dir.as_ref().unwrap_or(root), parent)?);
            }
            let dir = dir.as_ref().unwrap_or(root);
            Ok(fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?)
        };
        let stat = match stat() {
            Err(error) if is_absent(&error) => return Ok(None),
            result => result?,
        };
        if SFlag::from_bits_truncate(stat.st_mode & SFlag::S_IFMT.bits()) != SFlag::S_IFREG {
            return Ok(None);
        }
        Ok(Some(FileStat {
            size: stat.st_size as u64,
            executable: Some(stat.st_mode & 0o100 != 0),
            modified: (stat.st_mtime as u32, stat.st_mtime_nsec as u32),
            inode: Some(InodeStat {
                changed: (stat.st_ctime as u32, stat.st_ctime_nsec as u32),
                number: stat.st_ino,
                uid: stat.st_uid,
                gid: stat.st_gid,
            }),
        }))
    }

    /// Each parent has just been a directory.
    pub(super) fn is_missing(root: &Root, path: &Path) -> io::Result<bool> {
        let mut dir = root.try_clone()?;
        let parents = path.parent().unwrap_or(Path::new(""));
        for parent in parents {
            dir = match open_dir_at(&dir, parent) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
                result => result?,
            };
        }
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Err(Errno::ENOENT) => Ok(true),
            Err(error) => Err(error.into()),
            Ok(_) => Ok(false),
        }
    }

    fn open(root: &Root, parents: &[&OsStr], name: &OsStr) -> io::Result<WorkTreeEntry> {
        let mut dir = root.try_clone()?;
        for parent in parents {
            dir = open_dir_at(&dir, parent)?;
        }
        // Looked at first, because only opening a FIFO or device has effects.
        let kind = fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?.st_mode;
        match SFlag::from_bits_truncate(kind & SFlag::S_IFMT.bits()) {
            SFlag::S_IFDIR => {
                let mut listing = nix::dir::Dir::from_fd(open_dir_at(&dir, name)?)?;
                for entry in listing.iter() {
                    if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                        return Ok(WorkTreeEntry::Directory { empty: false });
                    }
                }
                return Ok(WorkTreeEntry::Directory { empty: true });
            }
            SFlag::S_IFLNK => {
                return match readlinkat(&dir, name) {
                    Ok(target) => Ok(WorkTreeEntry::Link(target.into_vec())),
                    // No longer a link.
                    Err(Errno::EINVAL) => Ok(WorkTreeEntry::Absent),
                    Err(error) => Err(error.into()),
                };
            }
            SFlag::S_IFREG => {}
            _ => return Ok(WorkTreeEntry::Absent),
        }
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let file = File::from(openat(&dir, name, flags, Mode::empty())?);
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(WorkTreeEntry::Absent);
        }
        let executable = Some(metadata.permissions().mode() & 0o100 != 0);
        Ok(WorkTreeEntry::File { file, executable })
    }
}

#[cfg(windows)]
mod platform {
    use super::{FileStat, WorkTreeEntry};
    use crate::data::fs::git_metadata::pinned;
    use std::ffi::OsStr;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(super) type Root = PathBuf;

    pub(super) fn root(root: &Path) -> io::Result<Root> {
        Ok(root.into())
    }

    pub(super) fn entry(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
    ) -> io::Result<WorkTreeEntry> {
        // A pinned directory can't be replaced until its handle is closed.
        let mut held = vec![pinned(root)?];
        let mut path = root.clone();
        for part in parents.iter().chain([&name]) {
            if part.to_string_lossy().contains(':') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            path.push(part);
        }
        let depth = parents.len();
        for parent in path
            .ancestors()
            .take(depth + 1)
            .skip(1)
            .collect::<Vec<_>>()
            .iter()
            .rev()
        {
            match pinned(parent) {
                Ok(dir) if dir.metadata()?.is_dir() => held.push(dir),
                Ok(_) => return Ok(WorkTreeEntry::Absent),
                Err(error) if is_absent_or_link(&error) => return Ok(WorkTreeEntry::Absent),
                Err(error) => return Err(error),
            }
        }
        match pinned(&path) {
            Ok(file) if file.metadata()?.is_dir() => Ok(WorkTreeEntry::Directory {
                empty: std::fs::read_dir(&path)?.next().is_none(),
            }),
            Ok(file) => Ok(WorkTreeEntry::File {
                file,
                executable: None,
            }),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                let target = std::fs::read_link(&path)?;
                let target = target.to_string_lossy().replace('\\', "/");
                Ok(WorkTreeEntry::Link(target.into_bytes()))
            }
            Err(error) if is_absent_or_link(&error) => Ok(WorkTreeEntry::Absent),
            Err(error) => Err(error),
        }
    }

    /// The file has to be opened here, like everything that must be no link.
    pub(super) fn stat_file(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
    ) -> io::Result<Option<FileStat>> {
        let WorkTreeEntry::File { file, executable } = entry(root, parents, name)? else {
            return Ok(None);
        };
        let metadata = file.metadata()?;
        let modified = metadata.modified()?;
        let modified = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Some(FileStat {
            size: metadata.len(),
            executable,
            modified: (modified.as_secs() as u32, modified.subsec_nanos()),
            inode: None,
        }))
    }

    /// Each parent has just been a directory, and there are no special files.
    pub(super) fn is_missing(_: &Root, _: &Path) -> io::Result<bool> {
        Ok(true)
    }

    fn is_absent_or_link(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
        )
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::WorkTreeEntry;
    use std::{ffi::OsStr, io, path::Path};

    pub(super) type Root = ();

    pub(super) fn root(_: &Path) -> io::Result<Root> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn entry(_: &Root, _: &[&OsStr], _: &OsStr) -> io::Result<WorkTreeEntry> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn is_missing(_: &Root, _: &Path) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
