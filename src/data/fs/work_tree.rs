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

/// What a Git index records about a regular file. Times are the lower 32 bits
/// of the seconds, and the nanoseconds.
#[derive(Clone, PartialEq, Eq)]
pub struct FileStat {
    pub size: u64,
    /// `None` where the platform has no executable bit.
    pub executable: Option<bool>,
    pub modified: (u32, u32),
    /// `None` where Git records none of it.
    pub inode: Option<InodeStat>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct InodeStat {
    /// Also a new hard link or other permissions change this.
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

    /// Put a regular file also at `to` in `other`, which has nothing there: as a
    /// hard link, which changes a time of the file, or as a copy where that is
    /// not possible.
    pub fn put_file(&self, relative: &Path, other: &Self, to: &Path) -> io::Result<()> {
        // A link to a link would be made as well.
        if self.stat_file(relative)?.is_none() {
            return Err(io::ErrorKind::NotFound.into());
        }
        match self.between(relative, other, to, platform::hard_link) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                self.copy_file(relative, other, to)
            }
            result => result,
        }
    }

    /// As [`Self::put_file`], and always a copy, with the permissions and the
    /// time of the last change. An unfinished one is removed.
    pub fn copy_file(&self, relative: &Path, other: &Self, to: &Path) -> io::Result<()> {
        let WorkTreeEntry::File { mut file, .. } = self.entry(relative)? else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let mut copy = other.create_file(to)?;
        let mut fill = || {
            io::copy(&mut file, &mut copy)?;
            let metadata = file.metadata()?;
            copy.set_modified(metadata.modified()?)?;
            copy.set_permissions(metadata.permissions())
        };
        let result = fill();
        drop(copy);
        if result.is_err() {
            let _ = other.remove_file(to);
        }
        result
    }

    /// Move a file or a link to `other`, on the same file system.
    pub fn move_file(&self, relative: &Path, other: &Self, to: &Path) -> io::Result<()> {
        self.between(relative, other, to, platform::rename)
    }

    fn between(
        &self,
        relative: &Path,
        other: &Self,
        to: &Path,
        what: fn(platform::At<'_>, platform::At<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        let (from, to) = (names(relative)?, names(to)?);
        let (name, parents) = from.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let (to, above) = to.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        what((&self.0, parents, name), (&other.0, above, to))
    }

    /// Create a file where nothing is, only for this user.
    pub fn create_file(&self, relative: &Path) -> io::Result<File> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::create_file((&self.0, parents, name))
    }

    /// The names in a directory, or in the root for an empty path.
    pub fn names(&self, relative: &Path) -> io::Result<Vec<OsString>> {
        self.list(relative, usize::MAX)?
            .ok_or_else(|| io::ErrorKind::NotADirectory.into())
    }

    /// Whether a FIFO, a socket or a device is there.
    pub fn is_special(&self, relative: &Path) -> io::Result<bool> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::is_special((&self.0, parents, name))
    }

    /// Whether a file has another hard link, where the platform tells.
    pub fn has_other_link(&self, relative: &Path) -> io::Result<bool> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::has_other_link((&self.0, parents, name))
    }

    /// The permissions of a directory, where the platform has such.
    pub fn directory_mode(&self, relative: &Path) -> io::Result<Option<u32>> {
        platform::directory_mode(&self.0, &names(relative)?)
    }

    pub fn set_directory_mode(&self, relative: &Path, mode: u32) -> io::Result<()> {
        platform::set_directory_mode(&self.0, &names(relative)?, mode)
    }

    /// Create a link to `target`, as Git stores it.
    pub fn put_link(&self, target: &[u8], relative: &Path) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::put_link(&self.0, parents, name, target)
    }

    /// Create a directory and those above it, unless they are there.
    pub fn create_directories(&self, relative: &Path) -> io::Result<()> {
        let names = names(relative)?;
        for end in 1..=names.len() {
            match platform::create_dir(&self.0, &names[..end - 1], names[end - 1]) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn remove_file(&self, relative: &Path) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::remove(&self.0, parents, name, false)
    }

    /// Remove an empty directory.
    pub fn remove_directory(&self, relative: &Path) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::remove(&self.0, parents, name, true)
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
            _ => Err(io::ErrorKind::InvalidInput.into()),
        })
        .collect()
}

fn too_many() -> io::Error {
    io::Error::other("too many files in one directory")
}

#[cfg(unix)]
mod platform {
    use super::{FileStat, InodeStat, WorkTreeEntry};
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};
    use nix::errno::Errno;
    use nix::fcntl::{openat, readlinkat, renameat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, mkdirat, Mode, SFlag};
    use nix::unistd::{linkat, symlinkat, unlinkat, UnlinkatFlags};
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    pub(super) type Root = OwnedFd;

    pub(super) fn root(root: &Path) -> io::Result<Root> {
        context_root(root, false)
    }

    fn directory(root: &Root, parents: &[&OsStr]) -> io::Result<OwnedFd> {
        let mut dir = root.try_clone()?;
        for parent in parents {
            dir = open_dir_at(&dir, parent)?;
        }
        Ok(dir)
    }

    /// A name in a directory below a root.
    pub(super) type At<'a> = (&'a Root, &'a [&'a OsStr], &'a OsStr);

    pub(super) fn hard_link(from: At<'_>, to: At<'_>) -> io::Result<()> {
        let (dir, other) = (directory(from.0, from.1)?, directory(to.0, to.1)?);
        Ok(linkat(&dir, from.2, &other, to.2, AtFlags::empty())?)
    }

    pub(super) fn rename(from: At<'_>, to: At<'_>) -> io::Result<()> {
        let (dir, other) = (directory(from.0, from.1)?, directory(to.0, to.1)?);
        Ok(renameat(&dir, from.2, &other, to.2)?)
    }

    pub(super) fn create_file((root, parents, name): At<'_>) -> io::Result<File> {
        let dir = directory(root, parents)?;
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
        let flags = flags | OFlag::O_NOFOLLOW;
        let mode = Mode::from_bits_truncate(0o600);
        Ok(File::from(openat(&dir, name, flags, mode)?))
    }

    pub(super) fn is_special((root, parents, name): At<'_>) -> io::Result<bool> {
        let stat = directory(root, parents)
            .and_then(|dir| Ok(fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?));
        let mode = match stat {
            Err(error) if is_absent_or_link(&error) => return Ok(false),
            stat => stat?.st_mode,
        };
        let kind = SFlag::from_bits_truncate(mode & SFlag::S_IFMT.bits());
        Ok(![SFlag::S_IFREG, SFlag::S_IFLNK, SFlag::S_IFDIR].contains(&kind))
    }

    pub(super) fn has_other_link((root, parents, name): At<'_>) -> io::Result<bool> {
        let dir = directory(root, parents)?;
        Ok(fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?.st_nlink > 1)
    }

    pub(super) fn directory_mode(root: &Root, path: &[&OsStr]) -> io::Result<Option<u32>> {
        let metadata = File::from(directory(root, path)?).metadata()?;
        Ok(Some(metadata.permissions().mode() & 0o7777))
    }

    pub(super) fn set_directory_mode(root: &Root, path: &[&OsStr], mode: u32) -> io::Result<()> {
        let permissions = std::fs::Permissions::from_mode(mode);
        File::from(directory(root, path)?).set_permissions(permissions)
    }

    pub(super) fn put_link(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        target: &[u8],
    ) -> io::Result<()> {
        let dir = directory(root, parents)?;
        Ok(symlinkat(OsStr::from_bytes(target), &dir, name)?)
    }

    pub(super) fn create_dir(root: &Root, parents: &[&OsStr], name: &OsStr) -> io::Result<()> {
        let dir = directory(root, parents)?;
        Ok(mkdirat(&dir, name, Mode::from_bits_truncate(0o777))?)
    }

    pub(super) fn remove(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        directory: bool,
    ) -> io::Result<()> {
        let flag = match directory {
            true => UnlinkatFlags::RemoveDir,
            false => UnlinkatFlags::NoRemoveDir,
        };
        Ok(unlinkat(&self::directory(root, parents)?, name, flag)?)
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
        let dir = match names {
            // A new description, as the position in a listing is shared otherwise.
            [] => open_dir_at(root, OsStr::new(".")),
            _ => directory(root, names),
        };
        let dir = match dir {
            Err(error) if is_absent_or_link(&error) => return Ok(None),
            result => result?,
        };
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
            Err(error) if is_absent_or_link(&error) => return Ok(None),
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
        let dir = directory(root, parents)?;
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
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(super) type Root = PathBuf;

    /// The full path, while the directories above it can't be replaced.
    fn held(root: &Root, parents: &[&OsStr], name: &OsStr) -> io::Result<(PathBuf, Vec<File>)> {
        let mut handles = Vec::new();
        let mut path = root.clone();
        for part in parents.iter().chain([&name]) {
            if part.to_string_lossy().contains(':') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            handles.push(pinned(&path)?);
            path.push(part);
        }
        Ok((path, handles))
    }

    /// A name in a directory below a root.
    pub(super) type At<'a> = (&'a Root, &'a [&'a OsStr], &'a OsStr);

    pub(super) fn hard_link(from: At<'_>, to: At<'_>) -> io::Result<()> {
        let (from, _from) = held(from.0, from.1, from.2)?;
        let (to, _to) = held(to.0, to.1, to.2)?;
        std::fs::hard_link(from, to)
    }

    pub(super) fn rename(from: At<'_>, to: At<'_>) -> io::Result<()> {
        let (from, _from) = held(from.0, from.1, from.2)?;
        let (to, _to) = held(to.0, to.1, to.2)?;
        std::fs::rename(from, to)
    }

    pub(super) fn create_file((root, parents, name): At<'_>) -> io::Result<File> {
        let (path, _handles) = held(root, parents, name)?;
        File::create_new(path)
    }

    pub(super) fn is_special(_: At<'_>) -> io::Result<bool> {
        Ok(false)
    }

    pub(super) fn has_other_link(_: At<'_>) -> io::Result<bool> {
        Ok(false)
    }

    pub(super) fn directory_mode(_: &Root, _: &[&OsStr]) -> io::Result<Option<u32>> {
        Ok(None)
    }

    pub(super) fn set_directory_mode(_: &Root, _: &[&OsStr], _: u32) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn put_link(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        target: &[u8],
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        std::os::windows::fs::symlink_file(&*String::from_utf8_lossy(target), path)
    }

    pub(super) fn create_dir(root: &Root, parents: &[&OsStr], name: &OsStr) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        std::fs::create_dir(path)
    }

    pub(super) fn remove(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        directory: bool,
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        match directory {
            true => std::fs::remove_dir(path),
            false => std::fs::remove_file(path),
        }
    }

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
    pub(super) fn is_missing(_: &Root, _: &Path) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn list(_: &Root, _: &[&OsStr], _: usize) -> io::Result<Option<Vec<OsString>>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A directory can become a link at any time.
    #[test]
    fn nothing_is_changed_through_a_link() {
        let sandbox = tempfile::tempdir().unwrap();
        let path = |name: &str| sandbox.path().join(name);
        for name in ["root", "outside", "outside/empty"] {
            std::fs::create_dir(path(name)).unwrap();
        }
        std::fs::write(path("outside/f"), "f").unwrap();
        std::fs::write(path("root/new"), "new").unwrap();
        let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
        link(path("outside"), path("root/d")).unwrap();
        link(path("outside/f"), path("root/l")).unwrap();
        link(path("outside/new"), path("root/dangling")).unwrap();
        let root = WorkTree::open(&path("root").canonicalize().unwrap()).unwrap();
        let at = Path::new;
        assert!(root.remove_file(at("d/f")).is_err());
        assert!(root.move_file(at("d/f"), &root, at("moved")).is_err());
        assert!(root.remove_directory(at("d/empty")).is_err());
        assert!(root.names(at("d")).is_err());
        assert!(root.set_directory_mode(at("d"), 0o700).is_err());
        assert!(root.put_link(b"new", at("d/new")).is_err());
        assert!(root.create_directories(at("d/new")).is_err());
        for from in ["d/f", "l"] {
            assert!(root.put_file(at(from), &root, at("kept")).is_err());
            assert!(root.copy_file(at(from), &root, at("kept")).is_err());
        }
        for to in ["d/new", "l", "dangling"] {
            assert!(root.create_file(at(to)).is_err());
            assert!(root.put_file(at("new"), &root, at(to)).is_err());
            assert!(root.copy_file(at("new"), &root, at(to)).is_err());
        }
        let mut left = WorkTree::open(&path("outside").canonicalize().unwrap())
            .and_then(|outside| outside.names(at("")))
            .unwrap();
        left.sort();
        assert_eq!(left, ["empty", "f"]);
        assert_eq!(std::fs::read(path("outside/f")).unwrap(), b"f");
        // The links are still there, and nothing else.
        assert_eq!(root.names(at("")).unwrap().len(), 4);
    }

    #[test]
    fn a_copy_has_the_permissions_and_the_time_of_the_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let path = |name: &str| sandbox.path().join(name);
        std::fs::write(path("new"), "new").unwrap();
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path("new"), executable).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::new(1000, 5);
        let file = File::options().write(true).open(path("new")).unwrap();
        file.set_modified(old).unwrap();
        let root = WorkTree::open(&sandbox.path().canonicalize().unwrap()).unwrap();
        let (new, copy) = (Path::new("new"), Path::new("copy"));
        root.copy_file(new, &root, copy).unwrap();
        let metadata = std::fs::metadata(path("copy")).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
        assert_eq!(metadata.modified().unwrap(), old);
        assert!(!root.has_other_link(copy).unwrap());
        let there = root.put_file(new, &root, copy).unwrap_err();
        assert_eq!(there.kind(), io::ErrorKind::AlreadyExists);
    }

    use std::path::PathBuf;

    use std::os::unix::fs::PermissionsExt;
}
