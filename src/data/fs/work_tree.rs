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

    /// Keep a regular file at `to`, outside the work tree: with `link` as a hard
    /// link, which changes a time of the file, or as a copy where that is not
    /// possible.
    pub fn keep_file(&self, relative: &Path, to: &Path, link: bool) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        if link && platform::link_out(&self.0, parents, name, to).is_ok() {
            return Ok(());
        }
        let WorkTreeEntry::File { mut file, .. } = self.entry(relative)? else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let mut copy = File::options().write(true).create_new(true).open(to)?;
        io::copy(&mut file, &mut copy)?;
        copy.set_permissions(file.metadata()?.permissions())
    }

    /// Put the file `from`, which is outside the work tree, at a path with
    /// nothing there. Its directory has to be there.
    pub fn put_file(&self, from: &Path, relative: &Path) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        match platform::link_in(&self.0, parents, name, from) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                platform::copy_in(&self.0, parents, name, from)
            }
            result => result,
        }
    }

    /// As [`Self::put_file`], for a link to `target`, as Git stores it.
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

    /// Move a file or a link to `to`, outside the work tree.
    pub fn move_out(&self, relative: &Path, to: &Path) -> io::Result<()> {
        let names = names(relative)?;
        let (name, parents) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        platform::move_out(&self.0, parents, name, to)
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
    use nix::fcntl::{openat, readlinkat, renameat, AtFlags, OFlag, AT_FDCWD};
    use nix::sys::stat::{fstatat, mkdirat, Mode, SFlag};
    use nix::unistd::{linkat, symlinkat, unlinkat, UnlinkatFlags};
    use std::ffi::OsStr;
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

    pub(super) fn link_out(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        to: &Path,
    ) -> io::Result<()> {
        let dir = directory(root, parents)?;
        Ok(linkat(&dir, name, AT_FDCWD, to, AtFlags::empty())?)
    }

    pub(super) fn link_in(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        from: &Path,
    ) -> io::Result<()> {
        let dir = directory(root, parents)?;
        Ok(linkat(AT_FDCWD, from, &dir, name, AtFlags::empty())?)
    }

    pub(super) fn copy_in(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        from: &Path,
    ) -> io::Result<()> {
        let mut from = File::open(from)?;
        let permissions = from.metadata()?.permissions();
        let dir = directory(root, parents)?;
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
        let mut file = File::from(openat(&dir, name, flags, Mode::from_bits_truncate(0o600))?);
        io::copy(&mut from, &mut file)?;
        file.set_permissions(permissions)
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

    pub(super) fn move_out(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        to: &Path,
    ) -> io::Result<()> {
        let dir = directory(root, parents)?;
        Ok(renameat(&dir, name, AT_FDCWD, to)?)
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
    use std::ffi::OsStr;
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

    pub(super) fn link_out(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        to: &Path,
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        std::fs::hard_link(path, to)
    }

    pub(super) fn link_in(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        from: &Path,
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        std::fs::hard_link(from, path)
    }

    pub(super) fn copy_in(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        from: &Path,
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        let mut file = File::options().write(true).create_new(true).open(path)?;
        io::copy(&mut File::open(from)?, &mut file)?;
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

    pub(super) fn move_out(
        root: &Root,
        parents: &[&OsStr],
        name: &OsStr,
        to: &Path,
    ) -> io::Result<()> {
        let (path, _handles) = held(root, parents, name)?;
        std::fs::rename(path, to)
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
        std::fs::write(path("new"), "new").unwrap();
        std::os::unix::fs::symlink(path("outside"), path("root/d")).unwrap();
        let root = WorkTree::open(&path("root").canonicalize().unwrap()).unwrap();
        let relative = Path::new;
        assert!(root.remove_file(relative("d/f")).is_err());
        assert!(root.move_out(relative("d/f"), &path("moved")).is_err());
        assert!(root
            .keep_file(relative("d/f"), &path("kept"), true)
            .is_err());
        assert!(root.remove_directory(relative("d/empty")).is_err());
        assert!(root.put_file(&path("new"), relative("d/new")).is_err());
        assert!(root.put_link(b"new", relative("d/new")).is_err());
        assert!(root.create_directories(relative("d/new")).is_err());
        let mut left: Vec<_> = std::fs::read_dir(path("outside"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["empty", "f"]);
    }

    /// Without a hard link, a file is copied with its permissions.
    #[test]
    fn a_file_is_put_only_where_nothing_is() {
        let sandbox = tempfile::tempdir().unwrap();
        let path = |name: &str| sandbox.path().join(name);
        std::fs::create_dir(path("root")).unwrap();
        std::fs::write(path("root/there"), "there").unwrap();
        std::fs::write(path("new"), "new").unwrap();
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path("new"), executable).unwrap();
        let root = WorkTree::open(&path("root").canonicalize().unwrap()).unwrap();
        let there = root.put_file(&path("new"), Path::new("there"));
        assert_eq!(there.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(path("root/there")).unwrap(), b"there");
        let copy = OsStr::new("copy");
        platform::copy_in(&root.0, &[], copy, &path("new")).unwrap();
        let mode = std::fs::metadata(path("root/copy")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        assert!(platform::copy_in(&root.0, &[], copy, &path("new")).is_err());
    }

    use std::os::unix::fs::PermissionsExt;
}
