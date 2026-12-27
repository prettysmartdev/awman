//! Read files of a work tree that an agent may be changing at this moment.
//!
//! Each directory on the way to a file is opened relative to the one before
//! it, without following links, and kept open. So a directory that is swapped
//! for a link, before or during the read, never leads out of the work tree.
use std::ffi::{OsStr, OsString};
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

    /// The names in a directory, or `None` if it is none. More than `limit` of
    /// them is an error.
    pub fn list(&self, relative: &Path, limit: usize) -> io::Result<Option<Vec<OsString>>> {
        platform::list(&self.0, &names(relative)?, limit)
    }
}

fn names(relative: &Path) -> io::Result<Vec<&OsStr>> {
    relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
        })
        .collect()
}

fn too_many() -> io::Error {
    io::Error::other("too many files in one directory")
}

#[cfg(unix)]
mod platform {
    use super::WorkTreeEntry;
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};
    use nix::errno::Errno;
    use nix::fcntl::{openat, readlinkat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, Mode, SFlag};
    use std::ffi::{OsStr, OsString};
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
            Err(error) if is_absent_or_link(&error) => Ok(WorkTreeEntry::Absent),
            result => result,
        }
    }

    pub(super) fn list(
        root: &Root,
        names: &[&OsStr],
        limit: usize,
    ) -> io::Result<Option<Vec<OsString>>> {
        let mut dir = root.try_clone()?;
        for name in names {
            dir = match open_dir_at(&dir, name) {
                Err(error) if is_absent_or_link(&error) => return Ok(None),
                result => result?,
            };
        }
        let mut found = Vec::new();
        for entry in nix::dir::Dir::from_fd(dir)?.iter() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            if found.len() == limit {
                return Err(super::too_many());
            }
            found.push(OsString::from_vec(name.to_vec()));
        }
        Ok(Some(found))
    }

    fn is_absent_or_link(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error().map(Errno::from_raw),
            Some(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP)
        )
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
    use super::WorkTreeEntry;
    use crate::data::fs::git_metadata::pinned;
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(super) type Root = PathBuf;

    pub(super) fn root(root: &Path) -> io::Result<Root> {
        Ok(root.into())
    }

    /// The path of `names`, and the handles that keep every directory on the
    /// way to it from being replaced. `None` if one of them is no directory.
    fn hold(root: &Root, names: &[&OsStr]) -> io::Result<Option<(PathBuf, Vec<File>)>> {
        let mut path = root.clone();
        let mut held = vec![pinned(root)?];
        for (at, name) in names.iter().enumerate() {
            if name.to_string_lossy().contains(':') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            path.push(name);
            if at + 1 == names.len() {
                break;
            }
            match pinned(&path) {
                Ok(dir) if dir.metadata()?.is_dir() => held.push(dir),
                Ok(_) => return Ok(None),
                Err(error) if is_absent_or_link(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Ok(Some((path, held)))
    }

    pub(super) fn entry(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
    ) -> io::Result<WorkTreeEntry> {
        let Some((path, _held)) = hold(root, &[parents, &[name]].concat())? else {
            return Ok(WorkTreeEntry::Absent);
        };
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

    pub(super) fn list(
        root: &Root,
        names: &[&OsStr],
        limit: usize,
    ) -> io::Result<Option<Vec<OsString>>> {
        let Some((path, _held)) = hold(root, names)? else {
            return Ok(None);
        };
        let _dir = match pinned(&path) {
            Ok(dir) if dir.metadata()?.is_dir() => dir,
            Ok(_) => return Ok(None),
            Err(error) if is_absent_or_link(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&path)? {
            if found.len() == limit {
                return Err(super::too_many());
            }
            found.push(entry?.file_name());
        }
        Ok(Some(found))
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
    use std::ffi::{OsStr, OsString};
    use std::{io, path::Path};

    pub(super) type Root = ();

    pub(super) fn root(_: &Path) -> io::Result<Root> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn entry(_: &Root, _: &[&OsStr], _: &OsStr) -> io::Result<WorkTreeEntry> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn list(_: &Root, _: &[&OsStr], _: usize) -> io::Result<Option<Vec<OsString>>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
