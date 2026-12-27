//! Copy and publish inert Git metadata without following source or
//! destination links.
//!
//! Every regular file this module writes is published the way Git publishes
//! its own metadata: the bytes go into an exclusively created `<name>.lock`
//! beside the destination (`O_CREAT|O_EXCL`, no-follow), are flushed to disk,
//! and the lock is then renamed over `<name>`. Readers therefore see either
//! the previous complete file or the new complete file, never a truncated or
//! partial one, and a concurrent Git writer holding the same lock makes the
//! publication fail cleanly instead of racing it. An existing lock is never
//! removed or waited on. Failures before rename leave the destination untouched;
//! a directory-sync failure after rename is reported separately, with the new
//! complete file already visible.
//!
//! [`GitMetadataCopy::publish`] additionally refuses to replace a destination
//! (for example a live `.git/index`) whose content no longer matches the
//! [`MetadataSnapshot`] recorded when awman took its private copy, so staging
//! performed since that snapshot is reported instead of overwritten.
use std::io::Read;
use std::path::{Path, PathBuf};

/// The content identity of one Git metadata file at snapshot time: absent, or
/// the SHA-256 of its complete bytes (so a stat-only index refresh counts as
/// a change, exactly as Git would publish it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataSnapshot(Option<[u8; 32]>);

impl MetadataSnapshot {
    /// The snapshot of a file that did not exist.
    pub fn absent() -> Self {
        Self(None)
    }
    /// The snapshot of a file holding `bytes`.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        use sha2::{Digest, Sha256};
        Self(Some(Sha256::digest(bytes).into()))
    }
    pub fn is_absent(&self) -> bool {
        self.0.is_none()
    }
    fn of(bytes: Option<&[u8]>) -> Self {
        bytes.map_or_else(Self::absent, Self::of_bytes)
    }
}

/// A failed Git metadata publication. Except for `Durability`, errors happen
/// before replacement and leave the previous destination intact.
#[derive(Debug, thiserror::Error)]
pub enum MetadataPublishError {
    /// Another writer (normally Git) holds `<destination>.lock`. The lock is
    /// left in place; awman never deletes or waits for a foreign lock.
    #[error(
        "Git lock {} already exists (another Git process is writing); nothing was published",
        .0.display()
    )]
    Locked(PathBuf),
    /// The destination changed after awman's private snapshot was taken, so
    /// publishing would overwrite newer staging. Nothing is reset or rebuilt.
    #[error(
        "{} changed since awman's private snapshot; refusing to overwrite newer Git state",
        .0.display()
    )]
    Changed(PathBuf),
    /// The destination or its lock path is a link or a special file.
    #[error("unsafe Git metadata at {}: {reason}", .path.display())]
    Unsafe { path: PathBuf, reason: &'static str },
    /// Reading the source, writing the lock or renaming it failed.
    #[error("publishing Git metadata to {}: {source}", .path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Rename succeeded, but persisting the directory entry failed. The new
    /// complete file is visible; its survival across a crash is unconfirmed.
    #[error("Git metadata at {} was replaced, but syncing its directory failed: {source}", .path.display())]
    Durability {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl MetadataPublishError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl From<MetadataPublishError> for std::io::Error {
    fn from(error: MetadataPublishError) -> Self {
        let kind = match &error {
            MetadataPublishError::Locked(_) => std::io::ErrorKind::AlreadyExists,
            MetadataPublishError::Io { source, .. }
            | MetadataPublishError::Durability { source, .. } => source.kind(),
            _ => std::io::ErrorKind::Other,
        };
        std::io::Error::new(kind, error)
    }
}

/// A publication whose `<name>.lock` is held and already holds the complete,
/// flushed replacement bytes. Dropping it without [`Self::commit`] removes
/// the lock it created and leaves the destination untouched. Holding several
/// of these at once lets a caller verify every destination before renaming
/// any of them.
pub struct PendingMetadataPublication {
    lock: platform::Lock,
}

impl PendingMetadataPublication {
    /// Publish these bytes instead, with this time of the last change. The lock
    /// is held all the time. As many bytes as before need no new space.
    pub fn replace(
        &mut self,
        bytes: &[u8],
        modified: std::time::SystemTime,
    ) -> Result<(), MetadataPublishError> {
        self.lock
            .rewrite(bytes, modified)
            .map_err(|e| MetadataPublishError::io(Path::new("index.lock"), e))
    }
    /// Allow others to rename files into the destination's directory while the
    /// lock is held, as Git does with its own locks. Only Windows prevents it.
    pub fn release_directories(&mut self) {
        #[cfg(windows)]
        self.lock.release_directories();
    }
    /// Rename the lock over the destination (an atomic directory-entry swap).
    pub fn commit(self) -> Result<(), MetadataPublishError> {
        self.lock.commit()
    }
}

pub struct GitMetadataCopy;
impl GitMetadataCopy {
    /// Install the binary's native rename boundary, as for the owner pipe.
    /// Library consumers fail closed when the native provider is absent.
    #[cfg(windows)]
    pub fn install_windows_publisher(
        publisher: fn(&std::fs::File, &std::ffi::OsStr) -> std::io::Result<()>,
    ) {
        windows::install_publisher(publisher);
    }

    /// Copy a file or directory tree of inert metadata. Each regular file is
    /// published through its own `<name>.lock` and rename; lock files found
    /// in a source directory are never copied.
    pub fn copy(source: &Path, destination: &Path) -> std::io::Result<()> {
        copy(source, destination)
    }

    /// Record the identity of `path` (no-follow) for a later [`Self::publish`].
    pub fn snapshot(path: &Path) -> std::io::Result<MetadataSnapshot> {
        Ok(MetadataSnapshot::of(platform::read(path)?.as_deref()))
    }

    /// Make `destination` a private mirror of `source` and return the
    /// snapshot of exactly the bytes mirrored. An absent source removes the
    /// destination, so the mirror never keeps stale content.
    pub fn mirror(source: &Path, destination: &Path) -> std::io::Result<MetadataSnapshot> {
        match platform::read(source)? {
            Some(bytes) => {
                Self::prepare_from(&mut bytes.as_slice(), destination, None)?.commit()?;
                Ok(MetadataSnapshot::of_bytes(&bytes))
            }
            None => {
                platform::remove(destination)?;
                Ok(MetadataSnapshot::absent())
            }
        }
    }

    /// Publish the regular file `source` over `destination`, refusing if
    /// `destination` no longer matches `expected`.
    pub fn publish(
        source: &Path,
        destination: &Path,
        expected: &MetadataSnapshot,
    ) -> Result<(), MetadataPublishError> {
        Self::prepare(source, destination, expected)?.commit()
    }

    /// Acquire `destination`'s lock, verify `expected` under it and write the
    /// complete replacement from `source`, without renaming yet.
    pub fn prepare(
        source: &Path,
        destination: &Path,
        expected: &MetadataSnapshot,
    ) -> Result<PendingMetadataPublication, MetadataPublishError> {
        let bytes = read_source(source)?;
        Self::prepare_from(&mut bytes.as_slice(), destination, Some(expected))
    }

    /// As [`Self::prepare`], streaming the replacement from `input`. A read
    /// failure part-way removes the lock and keeps the previous destination.
    pub fn prepare_from(
        input: &mut dyn Read,
        destination: &Path,
        expected: Option<&MetadataSnapshot>,
    ) -> Result<PendingMetadataPublication, MetadataPublishError> {
        let mut lock = platform::Lock::acquire(destination)?;
        if let Some(expected) = expected {
            // Verified while holding the lock: no Git writer can publish
            // between this check and the rename.
            let current = lock
                .current()
                .map_err(|e| MetadataPublishError::io(destination, e))?;
            if MetadataSnapshot::of(current.as_deref()) != *expected {
                return Err(MetadataPublishError::Changed(destination.into()));
            }
        }
        lock.write_all_from(input)
            .map_err(|e| MetadataPublishError::io(destination, e))?;
        Ok(PendingMetadataPublication { lock })
    }
}

fn read_source(source: &Path) -> Result<Vec<u8>, MetadataPublishError> {
    platform::read(source)
        .map_err(|e| MetadataPublishError::io(source, e))?
        .ok_or_else(|| {
            MetadataPublishError::io(
                source,
                std::io::Error::new(std::io::ErrorKind::NotFound, "missing source"),
            )
        })
}

/// Far above what a real index needs. An agent can make a file of any size.
pub const MAX_FILE_BYTES: u64 = 256 << 20;

fn read_bounded(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    if file.metadata()?.len() > MAX_FILE_BYTES {
        return Err(std::io::Error::other("Git metadata file is too large"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn lock_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    let mut lock = name.to_os_string();
    lock.push(".lock");
    lock
}

fn is_lock_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().ends_with(b".lock")
}

#[cfg(unix)]
mod platform {
    use super::{lock_name, MetadataPublishError};
    use nix::errno::Errno;
    use nix::fcntl::{openat, renameat, OFlag, AT_FDCWD};
    use nix::sys::stat::{fchmod, fstat, fstatat, mkdirat, Mode};
    use nix::unistd::{unlinkat, UnlinkatFlags};
    use std::ffi::{OsStr, OsString};
    use std::io::{Read, Seek, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::{Component, Path, PathBuf};

    pub(super) const DIR_FLAGS: OFlag = OFlag::O_RDONLY
        .union(OFlag::O_DIRECTORY)
        .union(OFlag::O_NOFOLLOW)
        .union(OFlag::O_CLOEXEC);

    /// Open every ancestor of `path` without following links and return the
    /// parent directory handle and the final name.
    pub(super) fn parent(path: &Path, create: bool) -> std::io::Result<(OwnedFd, OsString)> {
        let path = if path.is_absolute() {
            path.into()
        } else {
            std::env::current_dir()?.join(path)
        };
        // These are operating-system aliases on macOS, outside any checkout.
        let path: PathBuf = if let Ok(rest) = path.strip_prefix("/var") {
            std::fs::canonicalize("/var")?.join(rest)
        } else if let Ok(rest) = path.strip_prefix("/tmp") {
            std::fs::canonicalize("/tmp")?.join(rest)
        } else {
            path
        };
        let names: Vec<_> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n),
                _ => None,
            })
            .collect();
        let (name, parents) = names
            .split_last()
            .ok_or_else(|| std::io::Error::other("missing metadata filename"))?;
        let mut fd = openat(AT_FDCWD, Path::new("/"), DIR_FLAGS, Mode::empty())?;
        for name in parents {
            if create {
                match mkdirat(&fd, *name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            fd = openat(&fd, *name, DIR_FLAGS, Mode::empty())?;
        }
        Ok((fd, name.to_os_string()))
    }

    /// Read a regular file relative to `dir` without following a link.
    fn read_at(dir: &OwnedFd, name: &OsStr) -> std::io::Result<Option<Vec<u8>>> {
        let fd = match openat(
            dir,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::ELOOP) => return Err(std::io::Error::other("Git metadata is a link")),
            Err(e) => return Err(e.into()),
        };
        let mut file = std::fs::File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("Git metadata is not a regular file"));
        }
        super::read_bounded(&mut file).map(Some)
    }

    pub(super) fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        let (dir, name) = match parent(path, false) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        read_at(&dir, &name)
    }

    pub(super) fn remove(path: &Path) -> std::io::Result<()> {
        let (dir, name) = match parent(path, false) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        match fstatat(
            &dir,
            name.as_os_str(),
            nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Err(Errno::ENOENT) => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(st) if st.st_mode & libc_s_ifmt() != libc_s_ifreg() => {
                return Err(std::io::Error::other("Git metadata is not a regular file"))
            }
            Ok(_) => {}
        }
        match unlinkat(&dir, name.as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn libc_s_ifmt() -> nix::sys::stat::mode_t {
        nix::sys::stat::SFlag::S_IFMT.bits()
    }
    fn libc_s_ifreg() -> nix::sys::stat::mode_t {
        nix::sys::stat::SFlag::S_IFREG.bits()
    }

    /// An exclusively created `<name>.lock` owned by this process.
    pub(super) struct Lock {
        dir: OwnedFd,
        name: OsString,
        lock: OsString,
        file: Option<std::fs::File>,
        destination: PathBuf,
        committed: bool,
    }

    impl Lock {
        pub(super) fn acquire(destination: &Path) -> Result<Self, MetadataPublishError> {
            let (dir, name) =
                parent(destination, true).map_err(|e| MetadataPublishError::io(destination, e))?;
            Self::acquire_at(dir, name, destination)
        }

        // Tree copies retain the checked destination directory instead of
        // rediscovering it by pathname for each descendant.
        pub(super) fn acquire_at(
            dir: OwnedFd,
            name: OsString,
            destination: &Path,
        ) -> Result<Self, MetadataPublishError> {
            let lock = lock_name(&name);
            let lock_path = destination.with_file_name(&lock);
            // Refuse a link or special file before creating anything.
            let existing_mode = match fstatat(
                &dir,
                name.as_os_str(),
                nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(st) if st.st_mode & libc_s_ifmt() == libc_s_ifreg() => Some(st.st_mode & 0o777),
                Ok(_) => {
                    return Err(MetadataPublishError::Unsafe {
                        path: destination.into(),
                        reason: "destination is a link or not a regular file",
                    })
                }
                Err(Errno::ENOENT) => None,
                Err(e) => return Err(MetadataPublishError::io(destination, e.into())),
            };
            // Git's lockfile protocol: O_CREAT|O_EXCL never follows or reuses
            // an existing name, including a dangling symlink.
            let fd = match openat(
                &dir,
                lock.as_os_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => fd,
                Err(Errno::EEXIST) => return Err(MetadataPublishError::Locked(lock_path)),
                Err(e) => return Err(MetadataPublishError::io(&lock_path, e.into())),
            };
            let file = std::fs::File::from(fd);
            let created = Self {
                dir,
                name,
                lock,
                file: Some(file),
                destination: destination.into(),
                committed: false,
            };
            if let Some(mode) = existing_mode {
                // Keep the replaced file's permissions (umask-independent).
                // `Mode` takes the platform's `mode_t` (u16 on macOS).
                fchmod(
                    created.file.as_ref().expect("open lock"),
                    Mode::from_bits_truncate(mode),
                )
                .map_err(|e| MetadataPublishError::io(&lock_path, e.into()))?;
            }
            Ok(created)
        }

        pub(super) fn current(&self) -> std::io::Result<Option<Vec<u8>>> {
            read_at(&self.dir, &self.name)
        }

        pub(super) fn write_all_from(&mut self, input: &mut dyn Read) -> std::io::Result<()> {
            let file = self.file.as_mut().expect("open lock");
            std::io::copy(input, file)?;
            file.flush()?;
            file.sync_all()
        }

        /// Replace what was written so far.
        pub(super) fn rewrite(
            &mut self,
            bytes: &[u8],
            modified: std::time::SystemTime,
        ) -> std::io::Result<()> {
            let file = self.file.as_mut().expect("open lock");
            file.rewind()?;
            file.write_all(bytes)?;
            file.set_len(bytes.len() as u64)?;
            file.set_modified(modified)?;
            file.sync_all()
        }

        /// The lock name still refers to the file this process created.
        fn still_ours(&self) -> bool {
            let Some(file) = &self.file else {
                return false;
            };
            let (Ok(ours), Ok(named)) = (
                fstat(file.as_fd()),
                fstatat(
                    &self.dir,
                    self.lock.as_os_str(),
                    nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
                ),
            ) else {
                return false;
            };
            ours.st_dev == named.st_dev && ours.st_ino == named.st_ino
        }

        pub(super) fn commit(mut self) -> Result<(), MetadataPublishError> {
            if !self.still_ours() {
                return Err(MetadataPublishError::Unsafe {
                    path: self.destination.with_file_name(&self.lock),
                    reason: "lock was replaced before publication",
                });
            }
            renameat(
                &self.dir,
                self.lock.as_os_str(),
                &self.dir,
                self.name.as_os_str(),
            )
            .map_err(|e| MetadataPublishError::io(&self.destination, e.into()))?;
            self.committed = true;
            // Persist the directory entry; the swap itself already happened.
            nix::unistd::fsync(&self.dir).map_err(|source| MetadataPublishError::Durability {
                path: self.destination.clone(),
                source: source.into(),
            })?;
            Ok(())
        }
    }

    impl Drop for Lock {
        fn drop(&mut self) {
            if !self.committed && self.still_ours() {
                let _ = unlinkat(&self.dir, self.lock.as_os_str(), UnlinkatFlags::NoRemoveDir);
            }
            self.file.take();
        }
    }
}

#[cfg(unix)]
fn copy(source: &Path, destination: &Path) -> std::io::Result<()> {
    use nix::fcntl::{openat, OFlag};
    use nix::sys::stat::{mkdirat, Mode};
    use std::os::fd::{AsFd, OwnedFd};
    fn tree(
        source_parent: &OwnedFd,
        source_name: &std::ffi::OsStr,
        dest_parent: &OwnedFd,
        dest_name: &std::ffi::OsStr,
        dest_path: &Path,
    ) -> std::io::Result<()> {
        let fd = openat(
            source_parent,
            source_name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let mut input = std::fs::File::from(fd);
        let meta = input.metadata()?;
        if meta.is_dir() {
            match mkdirat(dest_parent, dest_name, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                Err(e) => return Err(e.into()),
            }
            // Fails on a link or non-directory destination.
            let dest = openat(dest_parent, dest_name, platform::DIR_FLAGS, Mode::empty())?;
            let mut listing = nix::dir::Dir::from_fd(nix::unistd::dup(input.as_fd())?)?;
            for entry in listing.iter() {
                let entry = entry?;
                if entry.file_name().to_bytes() == b"." || entry.file_name().to_bytes() == b".." {
                    continue;
                }
                use std::os::unix::ffi::OsStrExt;
                let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
                // Another writer's lock is never metadata to copy (or to
                // rename over that writer's own lock at the destination).
                if is_lock_name(name) {
                    continue;
                }
                tree(
                    &nix::unistd::dup(input.as_fd())?,
                    name,
                    &dest,
                    name,
                    &dest_path.join(name),
                )?;
            }
        } else if meta.is_file() {
            let mut lock = platform::Lock::acquire_at(
                nix::unistd::dup(dest_parent)?,
                dest_name.to_os_string(),
                dest_path,
            )?;
            lock.write_all_from(&mut input)?;
            lock.commit()?;
        } else {
            return Err(std::io::Error::other("unsafe Git metadata"));
        }
        Ok(())
    }
    let (src, src_name) = platform::parent(source, false)?;
    let (dst, dst_name) = platform::parent(destination, true)?;
    tree(&src, &src_name, &dst, &dst_name, destination)
}

#[cfg(windows)]
#[path = "git_metadata/windows.rs"]
mod windows;

#[cfg(windows)]
use windows as platform;
#[cfg(windows)]
pub(super) use windows::pinned;

#[cfg(windows)]
fn copy(source: &Path, destination: &Path) -> std::io::Result<()> {
    windows::copy(source, destination)
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::MetadataPublishError;
    use std::path::Path;
    fn unsupported() -> std::io::Error {
        std::io::Error::other("secure Git metadata copying is unsupported on this platform")
    }
    pub(super) fn read(_: &Path) -> std::io::Result<Option<Vec<u8>>> {
        Err(unsupported())
    }
    pub(super) fn remove(_: &Path) -> std::io::Result<()> {
        Err(unsupported())
    }
    pub(super) struct Lock;
    impl Lock {
        pub(super) fn acquire(destination: &Path) -> Result<Self, MetadataPublishError> {
            Err(MetadataPublishError::io(destination, unsupported()))
        }
        pub(super) fn current(&self) -> std::io::Result<Option<Vec<u8>>> {
            Err(unsupported())
        }
        pub(super) fn rewrite(
            &mut self,
            _: &[u8],
            _: std::time::SystemTime,
        ) -> std::io::Result<()> {
            Err(unsupported())
        }
        pub(super) fn write_all_from(&mut self, _: &mut dyn std::io::Read) -> std::io::Result<()> {
            Err(unsupported())
        }
        pub(super) fn commit(self) -> Result<(), MetadataPublishError> {
            Err(MetadataPublishError::io(Path::new(""), unsupported()))
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn copy(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "secure Git metadata copying is unsupported on this platform",
    ))
}
