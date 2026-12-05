//! No-follow regular-file traversal shared by outputs and context.
use crate::data::context::{ContextFileMeta, ContextRelPath};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Bounded rereads of a host-owned file that changed while it was read. Host
/// agents rewrite their configuration continuously, often by atomic rename.
pub(crate) const HOST_READ_ATTEMPTS: usize = 5;

/// Who can write a tree being read (design.md "Host settings delivery").
#[derive(Debug, Clone)]
pub(crate) enum TreeTrust {
    /// HOME, the skill library and other host-owned trees: no container can
    /// write them. Entries must belong to the host user; files are opened
    /// directly (nothing is created beside them) and a file that changes
    /// while it is read is reread up to [`HOST_READ_ATTEMPTS`] times.
    HostOwned,
    /// Repositories, project setup folders and profile run trees a
    /// container may write. Ownership may be the guest's; non-Linux opens pin
    /// each inode in `staging`, an awman-owned directory, and a change while
    /// reading refuses at once.
    GuestWritable { staging: PathBuf },
}

impl TreeTrust {
    #[cfg(unix)]
    fn attempts(&self) -> usize {
        match self {
            TreeTrust::HostOwned => HOST_READ_ATTEMPTS,
            TreeTrust::GuestWritable { .. } => 1,
        }
    }
}

/// A selected regular file read as one stable, singly linked snapshot.
#[cfg(unix)]
pub(crate) struct StableFile {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mode: u32,
}

/// Why [`read_stable_at`] refused an entry. Displayed after the entry's path:
/// the reason and how to fix it (security.md "Host settings delivery").
#[cfg(unix)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum StableReadError {
    #[error(
        "is a symlink or special file. awman never follows or copies links or special \
         files: replace it with a regular file (for example, copy the link target in place) \
         or remove it, then retry"
    )]
    LinkOrSpecial,
    #[error(
        "is a hard link. awman never copies hard links: replace it with a regular copy or \
         remove it, then retry"
    )]
    HardLink,
    #[error(
        "is not owned by the current user, so awman refuses to copy it: make it yours \
         (`chown`) or remove it, then retry"
    )]
    ForeignOwner,
    /// Larger than the caller's remaining budget.
    #[error("is {0} bytes, more than awman copies")]
    TooLarge(u64),
    /// A host-owned file that changed on every bounded reread.
    #[error("kept changing while awman read it. Retry once the program writing it is idle")]
    KeptChanging,
    /// A guest-writable file that changed during its single read.
    #[error("changed while awman read it, so awman refused the copy")]
    Changed,
    /// A guest-writable file on another volume than its awman-owned pin
    /// staging directory (`linkat` cannot cross filesystems).
    #[error(
        "is on a different volume from awman's data home. On this platform awman reads files \
         a container can write by pinning them in the data home, which must share their \
         volume: move the repository to the data home's volume, or install the skill in the \
         global skill library, then retry"
    )]
    OtherVolume,
    #[error("cannot be read: {0}")]
    Io(std::io::Error),
}

/// Read `name` in a held directory as a stable, singly linked regular file
/// of at most `max_bytes`. Only a change of identity (device and inode) or of
/// size, times or link count while reading is retried, and only as often as
/// the tree's trust allows; every other refusal returns at once.
#[cfg(unix)]
pub(crate) fn read_stable_at(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    trust: &TreeTrust,
    max_bytes: u64,
) -> Result<StableFile, StableReadError> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{fstatat, SFlag};
    use std::os::unix::fs::MetadataExt;
    for _ in 0..trust.attempts() {
        let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| StableReadError::Io(e.into()))?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(StableReadError::LinkOrSpecial);
        }
        let mut file = match platform::open_trusted_at(dir, name, trust) {
            Ok(file) => file,
            // Replaced between stat and open (by a link, a special file or a
            // new inode): the next attempt inspects what is there now.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ELOOP) =>
            {
                continue
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                return Err(StableReadError::OtherVolume)
            }
            Err(e) => return Err(StableReadError::Io(e)),
        };
        let before = file.metadata().map_err(StableReadError::Io)?;
        // libc's device/inode integer widths differ across Unix hosts.
        #[allow(clippy::unnecessary_cast)]
        if before.ino() != stat.st_ino as u64 || before.dev() != stat.st_dev as u64 {
            continue;
        }
        if matches!(trust, TreeTrust::HostOwned) && before.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(StableReadError::ForeignOwner);
        }
        if before.nlink() != 1 {
            return Err(StableReadError::HardLink);
        }
        if before.len() > max_bytes {
            return Err(StableReadError::TooLarge(before.len()));
        }
        let mut bytes = Vec::new();
        file.by_ref()
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(StableReadError::Io)?;
        let after = file.metadata().map_err(StableReadError::Io)?;
        let stable = bytes.len() as u64 == before.len()
            && after.len() == before.len()
            && after.nlink() == 1
            && after.mtime() == before.mtime()
            && after.mtime_nsec() == before.mtime_nsec()
            && after.ctime() == before.ctime()
            && after.ctime_nsec() == before.ctime_nsec();
        if stable {
            return Ok(StableFile {
                bytes,
                mode: before.mode(),
            });
        }
    }
    Err(match trust {
        TreeTrust::HostOwned => StableReadError::KeptChanging,
        TreeTrust::GuestWritable { .. } => StableReadError::Changed,
    })
}

pub(crate) struct WalkBudget<'a> {
    cancelled: &'a std::sync::atomic::AtomicBool,
    pub(crate) deadline: std::time::Instant,
    entries: usize,
    max_entries: usize,
}
impl<'a> WalkBudget<'a> {
    pub(crate) fn new(cancelled: &'a std::sync::atomic::AtomicBool) -> Self {
        Self {
            cancelled,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(2),
            entries: 0,
            max_entries: 100_000,
        }
    }
    fn entry(&mut self) -> std::io::Result<()> {
        self.entries += 1;
        if self.entries > self.max_entries
            || self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
            || std::time::Instant::now() > self.deadline
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }
}

pub(crate) fn sha256_hex(
    file: &mut std::fs::File,
    size: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: std::time::Instant,
) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut remaining = size;
    let mut buffer = vec![0u8; 64 * 1024];
    while remaining > 0 {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed)
            || std::time::Instant::now() > deadline
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let limit = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..limit])?;
        if read == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(unix)]
pub(crate) mod platform {
    use std::io;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use nix::fcntl::{open, openat, AtFlags, OFlag};
    #[cfg(target_os = "linux")]
    use nix::sys::stat::fstat;
    use nix::sys::stat::{fstatat, Mode, SFlag};

    fn dir_flags() -> OFlag {
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }

    pub(crate) fn open_dir_at(dir: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<OwnedFd> {
        Ok(openat(dir, name, dir_flags(), Mode::empty())?)
    }

    /// Recheck root ancestors through held descriptors after resolution.
    pub(crate) fn context_root(root: &Path, create: bool) -> io::Result<OwnedFd> {
        use std::path::Component;
        let start = if root.is_absolute() {
            Path::new("/")
        } else {
            Path::new(".")
        };
        let mut dir = open(start, dir_flags(), Mode::empty())?;
        for part in root.components() {
            match part {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => {
                    if create {
                        match nix::sys::stat::mkdirat(&dir, name, Mode::from_bits_truncate(0o700)) {
                            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    dir = open_dir_at(&dir, name)?;
                }
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
        }
        Ok(dir)
    }

    pub(crate) fn open_context(root: &Path, segments: &[&str]) -> io::Result<std::fs::File> {
        let (last, parents) = segments.split_last().ok_or(io::ErrorKind::NotFound)?;
        let mut dir = context_root(root, false)?;
        for segment in parents {
            dir = open_dir_at(&dir, std::ffi::OsStr::new(segment))?;
        }
        open_file_at(
            &dir,
            std::ffi::OsStr::new(last),
            root.parent().ok_or(io::ErrorKind::NotFound)?,
        )
    }

    pub(crate) fn walk_context(
        root: &Path,
        budget: &mut super::WalkBudget<'_>,
        visitor: &mut impl FnMut(&Path, std::fs::File) -> io::Result<()>,
    ) -> io::Result<()> {
        let dir = match context_root(root, false) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        walk_dir(
            dir,
            PathBuf::new(),
            budget,
            visitor,
            root.parent().ok_or(io::ErrorKind::NotFound)?,
        )
    }

    /// Linux O_PATH pins the inode without invoking a device's open handler.
    /// Reopening the pinned regular inode through procfs cannot follow a name
    /// exchanged by the agent. O_NOFOLLOW on the initial handle rejects links.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_file_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        _staging: &Path,
    ) -> io::Result<std::fs::File> {
        let pinned = openat(
            dir,
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        reopen_regular(pinned)
    }

    #[cfg(target_os = "linux")]
    fn reopen_regular(pinned: OwnedFd) -> io::Result<std::fs::File> {
        let stat = fstat(&pinned)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(io::ErrorKind::NotFound.into());
        }
        std::fs::File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open_file_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        staging: &Path,
    ) -> io::Result<std::fs::File> {
        open_linked_regular_at(dir, name, staging)
    }

    /// Open a regular file in a host-owned tree: one no container can write.
    /// Nothing can exchange the name for a device, so no pin is needed and
    /// nothing is created beside the tree. `O_NONBLOCK` keeps a FIFO left by
    /// the host from blocking; the opened inode must be a regular file.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open_host_file_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
    ) -> io::Result<std::fs::File> {
        let file = std::fs::File::from(openat(
            dir,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?);
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(file)
    }

    /// Linux pins every open through `O_PATH`, which never creates entries.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_host_file_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
    ) -> io::Result<std::fs::File> {
        open_file_at(dir, name, Path::new("/"))
    }

    /// The directory `relative` names beneath a trusted base, every component
    /// opened with no-follow. The base is already resolved; nothing below it
    /// is canonicalized or followed.
    pub(crate) fn open_host_dir(
        base: &crate::data::fs::path_guard::TrustedBase,
        relative: &Path,
    ) -> io::Result<OwnedFd> {
        let mut dir = context_root(base, false)?;
        for part in relative.components() {
            match part {
                std::path::Component::Normal(name) => dir = open_dir_at(&dir, name)?,
                std::path::Component::CurDir => {}
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
        }
        Ok(dir)
    }

    /// Open `name` in a held directory as the tree's trust class requires:
    /// directly in a host-owned tree, pinned in an awman-owned staging
    /// directory in a guest-writable one.
    pub(crate) fn open_trusted_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        trust: &super::TreeTrust,
    ) -> io::Result<std::fs::File> {
        match trust {
            super::TreeTrust::HostOwned => open_host_file_at(dir, name),
            super::TreeTrust::GuestWritable { staging } => open_file_at(dir, name, staging),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open_linked_regular_at(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        staging: &Path,
    ) -> io::Result<std::fs::File> {
        // Pin the named inode in a private, unmounted sibling directory on
        // the same filesystem. linkat does not open a device or follow links.
        // The agent cannot exchange the private name between stat and open.
        let lease = tempfile::Builder::new()
            .prefix(".output-read-")
            .tempdir_in(staging)?;
        let pinned_dir = open(lease.path(), dir_flags(), Mode::empty())?;
        nix::unistd::linkat(dir, name, &pinned_dir, "file", AtFlags::empty())?;
        let stat = fstatat(&pinned_dir, "file", AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(std::fs::File::from(openat(
            &pinned_dir,
            "file",
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?))
    }

    pub(crate) fn open_beneath(root: &Path, segments: &[&str]) -> io::Result<std::fs::File> {
        let (last, parents) = segments.split_last().ok_or(io::ErrorKind::NotFound)?;
        let mut dir = open(root, dir_flags(), Mode::empty())?;
        for segment in parents {
            dir = open_dir_at(&dir, std::ffi::OsStr::new(segment))?;
        }
        open_file_at(
            &dir,
            std::ffi::OsStr::new(last),
            root.parent().ok_or(io::ErrorKind::NotFound)?,
        )
    }

    pub(crate) fn walk(
        root: &Path,
        budget: &mut super::WalkBudget<'_>,
        visitor: &mut impl FnMut(&Path, std::fs::File) -> io::Result<()>,
    ) -> io::Result<()> {
        let root_path_staging = root.parent().ok_or(io::ErrorKind::NotFound)?;
        let root = match open(root, dir_flags(), Mode::empty()) {
            Ok(fd) => fd,
            Err(
                nix::errno::Errno::ENOENT | nix::errno::Errno::ENOTDIR | nix::errno::Errno::ELOOP,
            ) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        walk_dir(root, PathBuf::new(), budget, visitor, root_path_staging)
    }

    fn walk_dir(
        dir: OwnedFd,
        prefix: PathBuf,
        budget: &mut super::WalkBudget<'_>,
        visitor: &mut impl FnMut(&Path, std::fs::File) -> io::Result<()>,
        staging: &Path,
    ) -> io::Result<()> {
        let entries = nix::dir::Dir::from_fd(nix::unistd::dup(&dir)?)?.into_iter();
        let mut stack = vec![(dir, entries, prefix)];
        while let Some((dir, entries, prefix)) = stack.last_mut() {
            let Some(entry) = entries.next() else {
                stack.pop();
                continue;
            };
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            budget.entry()?;
            let name = std::ffi::OsStr::from_bytes(name);
            let relative = prefix.join(name);
            let stat = match fstatat(&*dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(nix::errno::Errno::ENOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            if kind == SFlag::S_IFDIR {
                // Never enumerate by pathname: the held descriptor remains
                // confined if the entry is replaced with an outside link.
                match open_dir_at(dir, name) {
                    Ok(child) => {
                        let entries =
                            nix::dir::Dir::from_fd(nix::unistd::dup(&child)?)?.into_iter();
                        stack.push((child, entries, relative));
                    }
                    Err(error)
                        if matches!(
                            error.raw_os_error(),
                            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                        ) => {}
                    Err(error) => return Err(error),
                }
            } else if kind == SFlag::S_IFREG {
                match open_file_at(dir, name, staging) {
                    Ok(file) => visitor(&relative, file)?,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            || matches!(
                                error.raw_os_error(),
                                Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                            ) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

// Platforms without descriptor-relative no-follow traversal (Windows) use the
// canonical-prefix check WI 0137 §3 specifies for "elsewhere".
#[cfg(not(unix))]
pub(crate) mod platform {
    pub(crate) use super::portable::{open_beneath, walk};
    pub(crate) use super::portable::{open_beneath as open_context, walk as walk_context};
}

/// The canonical-prefix fallback (WI 0137 §3) for platforms without
/// `openat(O_NOFOLLOW)`. Pathname-based, so it is checked on both sides of
/// the open:
///
/// - the root is canonicalised once; every component beneath it is looked
///   up with `symlink_metadata` and must be a plain directory (or, last, a
///   plain regular file) — a symlink or junction anywhere is refused;
/// - Windows device names (`NUL`, `COM1`, …) and names Windows would alias
///   by stripping a trailing dot or space are refused before any lookup;
/// - after opening, the name is canonicalised again and must still lie
///   beneath the canonical root, every component is re-checked, and the
///   handle's own metadata must be a regular file agreeing with the name's.
///
/// Compiled on every platform under test so the Unix suite exercises it.
#[cfg(not(unix))]
mod portable {
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    /// `candidate` is strictly beneath `root` (both canonical), compared by
    /// path component so `/out-evil` is not beneath `/out`.
    pub(super) fn is_beneath(root: &Path, candidate: &Path) -> bool {
        candidate != root && candidate.starts_with(root)
    }

    /// A name Windows would open as a device, or alias to another name.
    pub(super) fn is_windows_unsafe_name(name: &OsStr) -> bool {
        let name = name.to_string_lossy();
        if name.ends_with('.') || name.ends_with(' ') {
            return true;
        }
        let stem = name.split('.').next().unwrap_or("").trim_end();
        let upper = stem.to_ascii_uppercase();
        let numbered = |prefix: &str| {
            upper.strip_prefix(prefix).is_some_and(|rest| {
                let mut chars = rest.chars();
                matches!(
                    (chars.next(), chars.next()),
                    (Some('0'..='9' | '¹' | '²' | '³'), None)
                )
            })
        };
        matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || numbered("COM")
            || numbered("LPT")
    }

    fn not_found() -> io::Error {
        io::ErrorKind::NotFound.into()
    }

    /// Join `segments` to `root`, refusing any component that is a link, a
    /// non-directory parent, or a final entry that is not a regular file.
    fn checked_path(root: &Path, segments: &[&OsStr]) -> io::Result<PathBuf> {
        let (_, parents) = segments.split_last().ok_or_else(not_found)?;
        let mut path = root.to_path_buf();
        for (i, segment) in segments.iter().enumerate() {
            if is_windows_unsafe_name(segment) {
                return Err(not_found());
            }
            path.push(segment);
            let kind = fs::symlink_metadata(&path)?.file_type();
            let ok = if i < parents.len() {
                kind.is_dir()
            } else {
                kind.is_file()
            };
            if kind.is_symlink() || !ok {
                return Err(not_found());
            }
        }
        Ok(path)
    }

    fn open_checked(root: &Path, segments: &[&OsStr]) -> io::Result<fs::File> {
        let path = checked_path(root, segments)?;
        let file = fs::File::open(&path)?;
        let resolved = fs::canonicalize(&path)?;
        if !is_beneath(root, &resolved) || checked_path(root, segments)? != path {
            return Err(not_found());
        }
        let handle = file.metadata()?;
        let named = fs::symlink_metadata(&path)?;
        if !handle.is_file()
            || handle.len() != named.len()
            || handle.modified().ok() != named.modified().ok()
        {
            return Err(not_found());
        }
        Ok(file)
    }

    /// The root itself must be a real directory, not a link to one.
    fn canonical_root(root: &Path) -> io::Result<Option<PathBuf>> {
        match fs::symlink_metadata(root) {
            Ok(meta) if meta.is_dir() => fs::canonicalize(root).map(Some),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn open_beneath(root: &Path, segments: &[&str]) -> io::Result<fs::File> {
        let root = canonical_root(root)?.ok_or_else(not_found)?;
        let segments: Vec<&OsStr> = segments.iter().map(OsStr::new).collect();
        open_checked(&root, &segments)
    }

    pub(crate) fn walk(
        root: &Path,
        budget: &mut super::WalkBudget<'_>,
        visitor: &mut impl FnMut(&Path, fs::File) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(root) = canonical_root(root)? else {
            return Ok(());
        };
        let mut stack: Vec<Vec<std::ffi::OsString>> = vec![Vec::new()];
        while let Some(prefix) = stack.pop() {
            let mut dir = root.clone();
            dir.extend(&prefix);
            let resolved = fs::canonicalize(&dir)?;
            if resolved != root && !is_beneath(&root, &resolved) {
                continue;
            }
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                budget.entry()?;
                let kind = match fs::symlink_metadata(entry.path()) {
                    Ok(meta) => meta.file_type(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let mut segments = prefix.clone();
                segments.push(entry.file_name());
                if kind.is_symlink() || is_windows_unsafe_name(&entry.file_name()) {
                    continue;
                }
                if kind.is_dir() {
                    stack.push(segments);
                } else if kind.is_file() {
                    let names: Vec<&OsStr> = segments.iter().map(|s| s.as_os_str()).collect();
                    match open_checked(&root, &names) {
                        Ok(file) => {
                            // `/`-separated on every platform, as the listing
                            // and `validate_output_path` expect.
                            let relative = PathBuf::from(segments.join(OsStr::new("/")));
                            visitor(&relative, file)?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(())
    }
}

pub struct SafeTree {
    root: PathBuf,
}
#[derive(Debug, Clone, Copy)]
pub struct TreeBudget {
    pub max_entries: usize,
    pub max_hash_bytes: u64,
    pub deadline: std::time::Duration,
}
impl Default for TreeBudget {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_hash_bytes: 256 << 20,
            deadline: std::time::Duration::from_secs(2),
        }
    }
}
#[derive(Debug, thiserror::Error)]
pub enum SafeTreeError {
    #[error("not found")]
    NotFound,
    #[error("too large")]
    TooLarge { size_bytes: u64 },
    #[error("listing could not complete")]
    Incomplete,
    #[error("path component is not a directory")]
    NotADirectory,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
pub struct TreeListing {
    pub files: Vec<ContextFileMeta>,
    pub skipped: bool,
}
pub struct OpenedFile {
    pub file: std::fs::File,
    pub size_bytes: u64,
    pub modified: Option<std::time::SystemTime>,
}
impl SafeTree {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn list(
        &self,
        limits: TreeBudget,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<ContextFileMeta>, SafeTreeError> {
        Ok(self.list_report(limits, cancelled)?.files)
    }
    pub fn list_report(
        &self,
        limits: TreeBudget,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<TreeListing, SafeTreeError> {
        self.scan(limits, cancelled, true)
    }
    /// Sizes and types only: mutation caps must not hash an oversized target.
    pub(crate) fn inventory(&self) -> Result<Vec<ContextFileMeta>, SafeTreeError> {
        let listing = self.scan(
            TreeBudget::default(),
            &std::sync::atomic::AtomicBool::new(false),
            false,
        )?;
        if listing.skipped {
            return Err(SafeTreeError::Incomplete);
        }
        Ok(listing.files)
    }
    fn scan(
        &self,
        limits: TreeBudget,
        cancelled: &std::sync::atomic::AtomicBool,
        hash: bool,
    ) -> Result<TreeListing, SafeTreeError> {
        let mut skipped = false;
        let mut budget = WalkBudget::new(cancelled);
        budget.max_entries = limits.max_entries;
        budget.deadline = std::time::Instant::now() + limits.deadline;
        let deadline = budget.deadline;
        let mut hash_left = limits.max_hash_bytes;
        let mut files = Vec::new();
        platform::walk_context(&self.root, &mut budget, &mut |path, mut file| {
            let Some(path) = path.to_str().and_then(|p| ContextRelPath::parse(p).ok()) else {
                skipped = true;
                return Ok(());
            };
            let before = file.metadata()?;
            if hash && before.len() > hash_left {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let sha256 = if hash {
                hash_left -= before.len();
                sha256_hex(&mut file, before.len(), cancelled, deadline)?
            } else {
                String::new()
            };
            let after = file.metadata()?;
            if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            files.push(ContextFileMeta {
                path: path.as_str().to_owned(),
                size_bytes: before.len(),
                sha256,
                modified_at: before.modified().ok().map(Into::into),
            });
            Ok(())
        })
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                SafeTreeError::Incomplete
            } else {
                SafeTreeError::Io(e)
            }
        })?;
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SafeTreeError::Incomplete);
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(TreeListing { files, skipped })
    }
    pub fn open(&self, path: &ContextRelPath) -> Result<OpenedFile, SafeTreeError> {
        let segments: Vec<_> = path.segments().collect();
        let file =
            platform::open_context(&self.root, &segments).map_err(|_| SafeTreeError::NotFound)?;
        let meta = file.metadata().map_err(|_| SafeTreeError::NotFound)?;
        if !meta.is_file() {
            return Err(SafeTreeError::NotFound);
        }
        Ok(OpenedFile {
            file,
            size_bytes: meta.len(),
            modified: meta.modified().ok(),
        })
    }
    pub fn read(
        &self,
        path: &ContextRelPath,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, ContextFileMeta), SafeTreeError> {
        use sha2::{Digest, Sha256};
        let mut opened = self.open(path)?;
        if opened.size_bytes > max_bytes {
            return Err(SafeTreeError::TooLarge {
                size_bytes: opened.size_bytes,
            });
        }
        let mut bytes = Vec::new();
        opened
            .file
            .by_ref()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(SafeTreeError::TooLarge {
                size_bytes: bytes.len() as u64,
            });
        }
        let after = opened.file.metadata()?;
        if after.len() != opened.size_bytes
            || after.modified().ok() != opened.modified
            || bytes.len() as u64 != after.len()
        {
            return Err(SafeTreeError::NotFound);
        }
        let sha256 = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok((
            bytes,
            ContextFileMeta {
                path: path.as_str().to_owned(),
                size_bytes: after.len(),
                sha256,
                modified_at: opened.modified.map(Into::into),
            },
        ))
    }
    pub(crate) fn replace_atomic(
        &self,
        path: &ContextRelPath,
        staged: &Path,
    ) -> Result<(), SafeTreeError> {
        mutation::replace(&self.root, path, staged)
    }
    pub(crate) fn remove(&self, path: &ContextRelPath) -> Result<(), SafeTreeError> {
        mutation::remove(&self.root, path)
    }
    pub(crate) fn ensure_root(&self) -> Result<(), SafeTreeError> {
        #[cfg(unix)]
        {
            platform::context_root(&self.root, true)?;
        }
        if !cfg!(unix) {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
        }
        Ok(())
    }
}

#[cfg(unix)]
mod mutation {
    use super::*;
    use nix::fcntl::{open, openat, renameat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, mkdirat, Mode, SFlag};
    use nix::unistd::{unlinkat, UnlinkatFlags};
    use std::os::fd::OwnedFd;
    fn flags() -> OFlag {
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }
    fn parent(
        root: &Path,
        path: &ContextRelPath,
        create: bool,
    ) -> Result<(OwnedFd, String), SafeTreeError> {
        let mut names: Vec<_> = path.segments().collect();
        let last = names.pop().ok_or(SafeTreeError::NotFound)?.to_owned();
        let mut dir = platform::context_root(root, false)?;
        for name in names {
            if create {
                match mkdirat(&dir, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                    Err(e) => return Err(map(e)),
                }
            }
            dir = openat(&dir, name, flags(), Mode::empty()).map_err(map)?;
        }
        // A final link/non-regular inode must not be adopted or deleted.
        match fstatat(&dir, last.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat)
                if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG =>
            {
                return Err(SafeTreeError::NotADirectory)
            }
            Ok(_) | Err(nix::errno::Errno::ENOENT) => {}
            Err(e) => return Err(map(e)),
        }
        Ok((dir, last))
    }
    fn map(e: nix::errno::Errno) -> SafeTreeError {
        match e {
            nix::errno::Errno::ENOENT => SafeTreeError::NotFound,
            nix::errno::Errno::ENOTDIR | nix::errno::Errno::ELOOP => SafeTreeError::NotADirectory,
            e => SafeTreeError::Io(e.into()),
        }
    }
    pub(super) fn replace(
        root: &Path,
        path: &ContextRelPath,
        staged: &Path,
    ) -> Result<(), SafeTreeError> {
        let (dir, name) = parent(root, path, true)?;
        let staging = open(
            staged.parent().ok_or(SafeTreeError::NotFound)?,
            flags(),
            Mode::empty(),
        )
        .map_err(map)?;
        renameat(
            &staging,
            staged.file_name().ok_or(SafeTreeError::NotFound)?,
            &dir,
            name.as_str(),
        )
        .map_err(map)?;
        std::fs::File::from(dir).sync_all()?;
        Ok(())
    }
    pub(super) fn remove(root: &Path, path: &ContextRelPath) -> Result<(), SafeTreeError> {
        let (dir, name) = parent(root, path, false)?;
        unlinkat(&dir, name.as_str(), UnlinkatFlags::NoRemoveDir).map_err(map)?;
        std::fs::File::from(dir).sync_all()?;
        Ok(())
    }
}
#[cfg(not(unix))]
mod mutation {
    use super::*;
    // A pathname precheck cannot fence parent replacement on Windows. Until
    // handle-relative mutations are implemented, refuse every context write.
    pub(super) fn replace(_: &Path, _: &ContextRelPath, _: &Path) -> Result<(), SafeTreeError> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into())
    }
    pub(super) fn remove(_: &Path, _: &ContextRelPath) -> Result<(), SafeTreeError> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into())
    }
}

#[cfg(all(test, windows))]
mod context_mutation_tests {
    use super::*;
    #[test]
    fn windows_mutations_fail_closed_before_any_path_lookup() {
        let path = ContextRelPath::parse("sub/note").unwrap();
        for error in [
            mutation::replace(
                Path::new("missing-root"),
                &path,
                Path::new("missing-staged"),
            )
            .unwrap_err(),
            mutation::remove(Path::new("missing-root"), &path).unwrap_err(),
        ] {
            assert!(
                matches!(error, SafeTreeError::Io(e) if e.kind() == std::io::ErrorKind::Unsupported)
            );
        }
    }
}
