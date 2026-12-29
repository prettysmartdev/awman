//! No-follow regular-file traversal shared by outputs and context.
use crate::data::context::{ContextFileMeta, ContextRelPath};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Bounded rereads of a host-owned file that changed while it was read. Host
/// agents rewrite their configuration continuously, often by atomic rename.
pub(crate) const HOST_READ_ATTEMPTS: usize = 5;

/// Names a private copy of host settings never holds, at any depth. Anything
/// that inspects the same tree must skip them too.
pub(crate) const HOST_COPY_SKIPPED_NAMES: &[&str] = &["node_modules", ".git"];

pub(crate) fn host_copy_skips(name: &std::ffi::OsStr) -> bool {
    HOST_COPY_SKIPPED_NAMES.iter().any(|skip| name == *skip)
}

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
pub enum StableReadError {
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

/// One attempt to open a snapshot, shared by buffered reads, validation
/// and streaming. A replaced name yields None so only the trust policy
/// decides whether another attempt is allowed.
#[cfg(unix)]
fn open_snapshot(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    trust: &TreeTrust,
    max_bytes: u64,
) -> Result<Option<(std::fs::File, std::fs::Metadata)>, StableReadError> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{fstatat, SFlag};
    use std::os::unix::fs::MetadataExt;
    let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|e| StableReadError::Io(e.into()))?;
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Err(StableReadError::LinkOrSpecial);
    }
    let file = match platform::open_trusted_at(dir, name, trust) {
        Ok(file) => file,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None)
        }
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            return Err(StableReadError::OtherVolume)
        }
        Err(e) => return Err(StableReadError::Io(e)),
    };
    let before = file.metadata().map_err(StableReadError::Io)?;
    // libc's device/inode integer widths differ across Unix hosts.
    #[allow(clippy::unnecessary_cast)]
    let named = (stat.st_ino as u64, stat.st_dev as u64);
    let opened = stream::Observed {
        ino: before.ino(),
        dev: before.dev(),
        uid: before.uid(),
        nlink: before.nlink(),
        len: before.len(),
    };
    if !stream::admit(
        opened,
        named,
        trust,
        nix::unistd::geteuid().as_raw(),
        max_bytes,
    )? {
        return Ok(None);
    }
    Ok(Some((file, before)))
}

#[cfg(unix)]
fn unchanged(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    after.len() == before.len()
        && after.nlink() == 1
        && after.mtime() == before.mtime()
        && after.mtime_nsec() == before.mtime_nsec()
        && after.ctime() == before.ctime()
        && after.ctime_nsec() == before.ctime_nsec()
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
    read_stable_at_with(dir, name, trust, max_bytes, || {})
}

#[cfg(unix)]
fn read_stable_at_with(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    trust: &TreeTrust,
    max_bytes: u64,
    mut after_read: impl FnMut(),
) -> Result<StableFile, StableReadError> {
    use std::os::unix::fs::MetadataExt;
    for _ in 0..trust.attempts() {
        let Some((mut file, before)) = open_snapshot(dir, name, trust, max_bytes)? else {
            continue;
        };
        let mut bytes = Vec::new();
        file.by_ref()
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(StableReadError::Io)?;
        after_read();
        let after = file.metadata().map_err(StableReadError::Io)?;
        let stable = bytes.len() as u64 == before.len() && unchanged(&before, &after);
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

// ---------------------------------------------------------------------------
#[cfg(all(test, unix))]
#[test]
fn aw_manifest_concurrent_edit_is_not_retried() {
    use awman_test_support::{TestCase, TestSandbox};
    let s = TestSandbox::for_test(TestCase::component(
        "data::fs::safe_tree::aw_manifest_concurrent_edit_is_not_retried",
    ));
    let path = s.work().join("aw.toml");
    std::fs::write(&path, "original").unwrap();
    let dir = platform::context_root(&s.work(), false).unwrap();
    let trust = TreeTrust::GuestWritable {
        staging: s.awman_home(),
    };
    let read = read_stable_at_with(&dir, "aw.toml".as_ref(), &trust, 1024, || {
        std::fs::write(&path, "changed during snapshot").unwrap()
    });
    assert!(matches!(read, Err(StableReadError::Changed)));
    s.finish();
}

// Streaming stable copy (design.md "Host settings delivery" → "Budget failure,
// inventory and streaming"). Host-settings seeds copy unchanged host files
// into private staging through a fixed buffer, so an approved large file never
// needs an equally large allocation. Files that are parsed or transformed keep
// using `read_stable_at` and its own explicit in-memory limit.
// ---------------------------------------------------------------------------

/// Fixed working buffer of the streaming copy. Never grows with the file.
#[cfg(unix)]
pub(crate) const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// One stable, singly linked regular file transferred by
/// [`copy_stable_at`] or validated by [`check_stable_at`].
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StableCopy {
    /// Logical bytes transferred (the source's `st_size`).
    pub(crate) bytes: u64,
    /// The source's `st_mode` at the accepted attempt.
    pub(crate) mode: u32,
}

/// Why [`copy_stable_at`] or [`check_stable_at`] produced no copy. In every
/// case nothing this call created remains at the destination.
#[cfg(unix)]
#[derive(Debug, thiserror::Error)]
pub enum StableCopyError {
    /// The source refused or kept changing (same reasons as the reader).
    #[error(transparent)]
    Source(#[from] StableReadError),
    /// Writing the private destination failed (disk full, I/O).
    #[error("cannot be written: {0}")]
    Write(std::io::Error),
    /// The caller's cancellation flag was set.
    #[error("was cancelled")]
    Cancelled,
}

/// Stream `name` in a held directory to the new private file `dest`
/// (`create_new`, mode 0600, or 0700 when the source is executable).
///
/// Per attempt: no-follow `fstatat` regular-file check → `open_trusted_at` →
/// identity (device and inode) → owner (host-owned trees) → link count 1 →
/// `len <= max_bytes` (else `Source(TooLarge(len))`, nothing created) → copy
/// in [`STREAM_BUFFER_BYTES`] chunks, never more than `len` bytes plus a
/// one-byte growth probe → size, link count, mtime and ctime unchanged and
/// exactly `len` bytes in `dest`. An unstable attempt removes `dest` and is
/// retried as often as the tree's trust allows; exhaustion is `KeptChanging`
/// (host-owned) or `Changed` (guest-writable). Any error removes `dest`; a
/// `dest` that already existed is refused and left untouched. `cancelled` is
/// checked before every chunk and again before an attempt is accepted. All
/// arithmetic is checked. Not fsynced: staging is private and discarded on
/// failure.
#[cfg(unix)]
pub(crate) fn copy_stable_at(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    trust: &TreeTrust,
    max_bytes: u64,
    dest: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<StableCopy, StableCopyError> {
    stream::transfer(
        dir,
        name,
        trust,
        max_bytes,
        &mut stream::PrivateFile::new(dest),
        cancelled,
    )
}

/// The stable-file checks of [`copy_stable_at`] with nothing written: every
/// byte is read through the same bounded loop and discarded, so validation
/// applies the same identity, ownership, link-count, size and timestamp
/// checks and retries as a copy, in bounded memory.
#[cfg(unix)]
pub(crate) fn check_stable_at(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    trust: &TreeTrust,
    max_bytes: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<StableCopy, StableCopyError> {
    stream::transfer(
        dir,
        name,
        trust,
        max_bytes,
        &mut stream::Discard::default(),
        cancelled,
    )
}

#[cfg(unix)]
mod stream {
    use super::{StableCopy, StableCopyError, StableReadError, TreeTrust, STREAM_BUFFER_BYTES};
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Where an attempt's bytes go. Each attempt `open`s it afresh; an
    /// unstable or failed attempt is `discard`ed before anything else.
    pub(super) trait Dest {
        fn open(&mut self, executable: bool) -> io::Result<&mut dyn Write>;
        /// Bytes that actually reached the destination, read back from it.
        fn written_len(&mut self) -> io::Result<u64>;
        /// Remove whatever this attempt created. Idempotent.
        fn discard(&mut self) -> io::Result<()>;
        /// Keep the accepted attempt.
        fn accept(&mut self);
        #[cfg(test)]
        fn after_stream(&mut self, _attempt: usize) {}
    }

    /// A new private file at a path in awman-owned staging.
    pub(super) struct PrivateFile {
        pub(super) path: PathBuf,
        pub(super) file: Option<std::fs::File>,
        pub(super) created: bool,
        #[cfg(test)]
        pub(super) after_stream: Option<Box<dyn FnMut(usize)>>,
    }

    impl PrivateFile {
        pub(super) fn new(path: &Path) -> Self {
            Self {
                path: path.to_path_buf(),
                file: None,
                created: false,
                #[cfg(test)]
                after_stream: None,
            }
        }
    }

    impl Dest for PrivateFile {
        #[cfg(test)]
        fn after_stream(&mut self, attempt: usize) {
            if let Some(hook) = self.after_stream.as_mut() {
                hook(attempt);
            }
        }
        fn open(&mut self, executable: bool) -> io::Result<&mut dyn Write> {
            use std::os::unix::fs::OpenOptionsExt;
            // `create_new` (O_EXCL) never follows or reuses an existing name.
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if executable { 0o700 } else { 0o600 })
                .open(&self.path)?;
            self.created = true;
            Ok(self.file.insert(file))
        }
        fn written_len(&mut self) -> io::Result<u64> {
            match &mut self.file {
                Some(file) => {
                    file.flush()?;
                    Ok(file.metadata()?.len())
                }
                None => Err(io::ErrorKind::NotFound.into()),
            }
        }
        fn discard(&mut self) -> io::Result<()> {
            self.file = None;
            if !self.created {
                return Ok(());
            }
            self.created = false;
            match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
        fn accept(&mut self) {
            self.file = None;
            self.created = false;
        }
    }

    impl Drop for PrivateFile {
        /// Last line of defence: an attempt that did not finish never leaves
        /// a file behind, even when unwinding.
        fn drop(&mut self) {
            if self.created {
                let _ = self.discard();
            }
        }
    }

    /// Validation only: bytes are counted and dropped.
    #[derive(Default)]
    pub(super) struct Discard {
        sink: Counting,
    }

    #[derive(Default)]
    struct Counting {
        bytes: u64,
    }

    impl Write for Counting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes = self
                .bytes
                .checked_add(buf.len() as u64)
                .ok_or_else(overflow)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Dest for Discard {
        fn open(&mut self, _executable: bool) -> io::Result<&mut dyn Write> {
            self.sink = Counting::default();
            Ok(&mut self.sink)
        }
        fn written_len(&mut self) -> io::Result<u64> {
            Ok(self.sink.bytes)
        }
        fn discard(&mut self) -> io::Result<()> {
            self.sink = Counting::default();
            Ok(())
        }
        fn accept(&mut self) {}
    }

    pub(super) fn overflow() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "byte count overflow")
    }

    /// How one bounded chunk loop ended without an error.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Streamed {
        /// Exactly `len` bytes copied and the source ended there.
        Exact,
        /// The source ended after this many bytes, before `len`: it shrank.
        Short(u64),
        /// More than `len` bytes were available: it grew. Exactly `len` bytes
        /// were written; the probe byte was not.
        Grew,
    }

    #[derive(Debug)]
    pub(super) enum StreamError {
        Read(io::Error),
        Write(io::Error),
        Cancelled,
    }

    /// Copy at most `len` bytes from `src` to `dst` through `buf`, then probe
    /// one byte for growth. Every read asks for at most `buf.len()` bytes, so
    /// working memory is `buf` whatever `len` is. A reader that claims more
    /// bytes than it was asked for is refused rather than trusted.
    pub(super) fn stream_exact(
        src: &mut dyn Read,
        dst: &mut dyn Write,
        len: u64,
        buf: &mut [u8; STREAM_BUFFER_BYTES],
        cancelled: &AtomicBool,
    ) -> Result<Streamed, StreamError> {
        let mut copied: u64 = 0;
        while copied < len {
            if cancelled.load(Ordering::Relaxed) {
                return Err(StreamError::Cancelled);
            }
            let remaining = len
                .checked_sub(copied)
                .ok_or_else(|| StreamError::Read(overflow()))?;
            // `min` with the buffer length keeps the cast lossless.
            let want = remaining.min(buf.len() as u64) as usize;
            let got = match src.read(&mut buf[..want]) {
                Ok(0) => return Ok(Streamed::Short(copied)),
                Ok(n) if n > want => {
                    return Err(StreamError::Read(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "reader returned more bytes than requested",
                    )))
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(StreamError::Read(e)),
            };
            dst.write_all(&buf[..got]).map_err(StreamError::Write)?;
            copied = copied
                .checked_add(got as u64)
                .ok_or_else(|| StreamError::Read(overflow()))?;
        }
        loop {
            match src.read(&mut buf[..1]) {
                Ok(0) => return Ok(Streamed::Exact),
                Ok(_) => return Ok(Streamed::Grew),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(StreamError::Read(e)),
            }
        }
    }

    /// What the opened handle reports, as plain values so the owner rule is
    /// testable without a second user.
    #[derive(Debug, Clone, Copy)]
    pub(super) struct Observed {
        pub(super) ino: u64,
        pub(super) dev: u64,
        pub(super) uid: u32,
        pub(super) nlink: u64,
        pub(super) len: u64,
    }

    /// The pre-transfer checks of one attempt, in the reader's order.
    /// `Ok(false)`: the name was replaced between stat and open; retry.
    pub(super) fn admit(
        opened: Observed,
        named: (u64, u64),
        trust: &TreeTrust,
        euid: u32,
        max_bytes: u64,
    ) -> Result<bool, StableReadError> {
        if (opened.ino, opened.dev) != named {
            return Ok(false);
        }
        if matches!(trust, TreeTrust::HostOwned) && opened.uid != euid {
            return Err(StableReadError::ForeignOwner);
        }
        if opened.nlink != 1 {
            return Err(StableReadError::HardLink);
        }
        if opened.len > max_bytes {
            return Err(StableReadError::TooLarge(opened.len));
        }
        Ok(true)
    }

    /// One stable transfer into `dest`, shared by copy and validation.
    pub(super) fn transfer<D: Dest>(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        trust: &TreeTrust,
        max_bytes: u64,
        dest: &mut D,
        cancelled: &AtomicBool,
    ) -> Result<StableCopy, StableCopyError> {
        match attempts(dir, name, trust, max_bytes, dest, cancelled) {
            Ok(copy) => {
                dest.accept();
                Ok(copy)
            }
            // A failed removal is reported in place of a cancellation, since
            // the caller must not believe nothing was left behind.
            Err(error) => match (dest.discard(), error) {
                (Err(e), StableCopyError::Cancelled) => Err(StableCopyError::Write(e)),
                (_, error) => Err(error),
            },
        }
    }

    fn attempts<D: Dest>(
        dir: &impl std::os::fd::AsFd,
        name: &std::ffi::OsStr,
        trust: &TreeTrust,
        max_bytes: u64,
        dest: &mut D,
        cancelled: &AtomicBool,
    ) -> Result<StableCopy, StableCopyError> {
        use std::os::unix::fs::MetadataExt;
        // Heap-allocated once per call; never resized.
        let mut buf: Box<[u8; STREAM_BUFFER_BYTES]> = vec![0u8; STREAM_BUFFER_BYTES]
            .into_boxed_slice()
            .try_into()
            .map_err(|_| StableCopyError::Write(io::ErrorKind::OutOfMemory.into()))?;
        for attempt in 0..trust.attempts() {
            #[cfg(not(test))]
            let _ = attempt;
            if cancelled.load(Ordering::Relaxed) {
                return Err(StableCopyError::Cancelled);
            }
            let Some((mut file, before)) = super::open_snapshot(dir, name, trust, max_bytes)?
            else {
                continue;
            };
            let len = before.len();
            let writer = dest
                .open(before.mode() & 0o111 != 0)
                .map_err(StableCopyError::Write)?;
            let streamed = match stream_exact(&mut file, writer, len, &mut buf, cancelled) {
                Ok(streamed) => streamed,
                Err(StreamError::Cancelled) => return Err(StableCopyError::Cancelled),
                Err(StreamError::Write(e)) => return Err(StableCopyError::Write(e)),
                Err(StreamError::Read(e)) => return Err(StableReadError::Io(e).into()),
            };
            #[cfg(test)]
            dest.after_stream(attempt);
            if cancelled.load(Ordering::Relaxed) {
                return Err(StableCopyError::Cancelled);
            }
            let written = dest.written_len().map_err(StableCopyError::Write)?;
            let after = file.metadata().map_err(StableReadError::Io)?;
            let stable = streamed == Streamed::Exact && super::unchanged(&before, &after);
            if stable {
                if written != len {
                    // The source held still but the copy does not hold what
                    // was written: a storage fault, not a source change.
                    return Err(StableCopyError::Write(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!("{written} of {len} bytes reached the copy"),
                    )));
                }
                return Ok(StableCopy {
                    bytes: len,
                    mode: before.mode(),
                });
            }
            // Bytes from an unstable attempt never stay in the copy.
            dest.discard().map_err(StableCopyError::Write)?;
        }
        Err(match trust {
            TreeTrust::HostOwned => StableReadError::KeptChanging,
            TreeTrust::GuestWritable { .. } => StableReadError::Changed,
        }
        .into())
    }
}

// ---------------------------------------------------------------------------
// Metadata-only walk for size diagnostics (design.md "Budget failure,
// inventory and streaming"). Never opens a file, never follows a link, and
// asks the caller's selection before an entry is examined, so an excluded
// entry is neither stat'ed nor opened.
// ---------------------------------------------------------------------------

/// What a caller wants done with one entry, decided from its tree-relative
/// path BEFORE the entry is stat'ed or opened.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Visit {
    /// Not examined at all: no stat, no open, not counted, not reported.
    Skip,
    /// An ancestor of selected entries: a directory here is descended (and
    /// counts toward the walk's entry bound) but is not itself reported; a
    /// non-directory here is not part of the selection and is not reported.
    Enter,
    /// Selected: reported, and a directory is descended (its children are
    /// asked in turn).
    Include,
}

/// What a reported entry is. Nothing is ever followed.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetaKind {
    /// A regular file; `bytes` is its logical size (`st_size`).
    File,
    /// A directory that was opened (no-follow) for descent.
    Directory,
    /// A symlink, special file, or an entry that could not be examined or
    /// opened (vanished, replaced, unreadable). Also reported for a directory
    /// whose listing failed part-way, after the entries read before the
    /// failure, and for an `Enter` directory that could not be opened or
    /// listed (its selected content is unknown).
    Other,
}

/// One reported entry.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetaEntry<'a> {
    /// Relative to the walked directory.
    pub(crate) relative: &'a Path,
    pub(crate) kind: MetaKind,
    /// `st_size` for files, else 0. Logical size: a sparse file counts its
    /// full length; allocated or compressed size is never used.
    pub(crate) bytes: u64,
    /// Number of path components in `relative` (top-level entries are 1).
    pub(crate) depth: usize,
}

/// Bounds on one walk's work.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetaWalkLimits {
    /// Entries examined (stat'ed), selected or ancestor. `Skip`ped entries
    /// are not counted.
    pub(crate) max_entries: usize,
    /// Deepest entry examined; directories at this depth are not descended.
    pub(crate) max_depth: usize,
    pub(crate) deadline: std::time::Instant,
}

/// Why a walk did not complete. Entries reported before the stop are valid
/// lower bounds; nothing after it was examined (`Depth`: only the subtrees
/// below the depth bound were left out).
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetaWalkStop {
    /// Another entry remained after `max_entries` were examined.
    Entries,
    /// A directory at `max_depth` had selected or ancestor content. The rest
    /// of the tree was walked.
    Depth,
    /// The deadline passed.
    Deadline,
    /// The caller's cancellation flag was set.
    Cancelled,
}

/// Descriptor-relative, no-follow, metadata-only walk of a held directory.
/// `select` is asked first; a `Skip` entry is never stat'ed or opened.
/// Directories are opened with `O_NOFOLLOW|O_DIRECTORY` relative to the held
/// parent and must be the inode that was stat'ed; links and special files
/// are reported as `Other` and never followed. No file is opened. Returns
/// `Ok(None)` when complete, or why it stopped. The only error is failure to
/// list the held directory itself; trouble below it is reported as `Other`
/// (the inventory is diagnostic; the copy remains the authority).
#[cfg(unix)]
pub(crate) fn walk_metadata_at(
    dir: &std::os::fd::OwnedFd,
    select: &dyn Fn(&Path) -> Visit,
    limits: &MetaWalkLimits,
    cancelled: &std::sync::atomic::AtomicBool,
    visit: &mut dyn FnMut(MetaEntry<'_>),
) -> std::io::Result<Option<MetaWalkStop>> {
    meta_walk::walk(dir, select, limits, cancelled, visit)
}

#[cfg(unix)]
mod meta_walk {
    use super::{MetaEntry, MetaKind, MetaWalkLimits, MetaWalkStop, Visit};
    use nix::fcntl::{openat, AtFlags, OFlag};
    use nix::sys::stat::{fstat, fstatat, FileStat, Mode, SFlag};
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Level {
        entries: nix::dir::OwningIter,
        // Keeps the directory's own descriptor for `*at` calls.
        fd: OwnedFd,
        prefix: PathBuf,
        depth: usize,
    }

    fn listing(fd: &OwnedFd) -> nix::Result<nix::dir::OwningIter> {
        Ok(nix::dir::Dir::from_fd(nix::unistd::dup(fd)?)?.into_iter())
    }

    fn same_inode(a: &FileStat, b: &FileStat) -> bool {
        a.st_ino == b.st_ino && a.st_dev == b.st_dev
    }

    /// Open a child directory no-follow and confirm it is the stat'ed inode.
    fn open_child(parent: &OwnedFd, name: &std::ffi::OsStr, stat: &FileStat) -> Option<OwnedFd> {
        let fd = openat(
            parent,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let opened = fstat(&fd).ok()?;
        same_inode(&opened, stat).then_some(fd)
    }

    /// Whether a directory at the depth bound holds anything the selection
    /// would examine, without stat'ing any of it.
    fn has_selected_child(
        fd: &OwnedFd,
        prefix: &Path,
        select: &dyn Fn(&Path) -> Visit,
        limits: &MetaWalkLimits,
        cancelled: &AtomicBool,
    ) -> Result<bool, MetaWalkStop> {
        let Ok(entries) = listing(fd) else {
            // Unknown: report the bound rather than claim completeness.
            return Ok(true);
        };
        for entry in entries {
            if cancelled.load(Ordering::Relaxed) {
                return Err(MetaWalkStop::Cancelled);
            }
            if std::time::Instant::now() > limits.deadline {
                return Err(MetaWalkStop::Deadline);
            }
            let Ok(entry) = entry else { return Ok(true) };
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if select(&prefix.join(std::ffi::OsStr::from_bytes(name))) != Visit::Skip {
                return Ok(true);
            }
        }
        // Selection may itself have observed a cancellation on the last entry.
        if cancelled.load(Ordering::Relaxed) {
            return Err(MetaWalkStop::Cancelled);
        }
        if std::time::Instant::now() > limits.deadline {
            return Err(MetaWalkStop::Deadline);
        }
        Ok(false)
    }

    pub(super) fn walk(
        root: &OwnedFd,
        select: &dyn Fn(&Path) -> Visit,
        limits: &MetaWalkLimits,
        cancelled: &AtomicBool,
        visit: &mut dyn FnMut(MetaEntry<'_>),
    ) -> std::io::Result<Option<MetaWalkStop>> {
        let mut examined: usize = 0;
        let mut depth_bound_hit = false;
        let mut stack = vec![Level {
            entries: listing(root)?,
            fd: nix::unistd::dup(root)?,
            prefix: PathBuf::new(),
            depth: 0,
        }];
        while let Some(level) = stack.last_mut() {
            let entry = match level.entries.next() {
                None => {
                    stack.pop();
                    continue;
                }
                Some(Ok(entry)) => entry,
                Some(Err(_)) => {
                    // Listing failed part-way: say so for this directory and
                    // move on. The root's own failure is the caller's error.
                    let Some(level) = stack.pop() else { break };
                    if level.depth == 0 {
                        return Err(std::io::Error::other("listing the directory failed"));
                    }
                    visit(MetaEntry {
                        relative: &level.prefix,
                        kind: MetaKind::Other,
                        bytes: 0,
                        depth: level.depth,
                    });
                    continue;
                }
            };
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if cancelled.load(Ordering::Relaxed) {
                return Ok(Some(MetaWalkStop::Cancelled));
            }
            if std::time::Instant::now() > limits.deadline {
                return Ok(Some(MetaWalkStop::Deadline));
            }
            let name = std::ffi::OsStr::from_bytes(name).to_os_string();
            let relative = level.prefix.join(&name);
            let depth = level.depth + 1;
            let choice = select(&relative);
            if choice == Visit::Skip {
                continue;
            }
            if examined >= limits.max_entries {
                return Ok(Some(MetaWalkStop::Entries));
            }
            examined += 1;
            let stat = match fstatat(&level.fd, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                // Vanished between listing and stat: nothing to count.
                Err(nix::errno::Errno::ENOENT) => continue,
                Err(_) => {
                    if choice == Visit::Include {
                        visit(MetaEntry {
                            relative: &relative,
                            kind: MetaKind::Other,
                            bytes: 0,
                            depth,
                        });
                    }
                    continue;
                }
            };
            let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            if kind == SFlag::S_IFREG {
                if choice == Visit::Include {
                    visit(MetaEntry {
                        relative: &relative,
                        kind: MetaKind::File,
                        // st_size is never negative for a regular file.
                        bytes: u64::try_from(stat.st_size).unwrap_or(0),
                        depth,
                    });
                }
                continue;
            }
            if kind != SFlag::S_IFDIR {
                if choice == Visit::Include {
                    visit(MetaEntry {
                        relative: &relative,
                        kind: MetaKind::Other,
                        bytes: 0,
                        depth,
                    });
                }
                continue;
            }
            // A directory that cannot be opened or listed is reported as `Other`
            // even when it is only an ancestor, so a caller can tell the
            // inventory missed selected content beneath it.
            let Some(child) = open_child(&level.fd, &name, &stat) else {
                visit(MetaEntry {
                    relative: &relative,
                    kind: MetaKind::Other,
                    bytes: 0,
                    depth,
                });
                continue;
            };
            if choice == Visit::Include {
                visit(MetaEntry {
                    relative: &relative,
                    kind: MetaKind::Directory,
                    bytes: 0,
                    depth,
                });
            }
            if depth >= limits.max_depth {
                match has_selected_child(&child, &relative, select, limits, cancelled) {
                    Ok(true) => depth_bound_hit = true,
                    Ok(false) => {}
                    Err(stop) => return Ok(Some(stop)),
                }
                continue;
            }
            match listing(&child) {
                Ok(entries) => stack.push(Level {
                    entries,
                    fd: child,
                    prefix: relative,
                    depth,
                }),
                Err(_) => visit(MetaEntry {
                    relative: &relative,
                    kind: MetaKind::Other,
                    bytes: 0,
                    depth,
                }),
            }
        }
        Ok(depth_bound_hit.then_some(MetaWalkStop::Depth))
    }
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

/// The streaming stable copy (design.md "Budget failure, inventory and
/// streaming"): bounded working memory, stable-file checks, retries, and
/// nothing left behind on any failure.
#[cfg(all(test, unix))]
mod stream_tests {
    use super::stream::{self, Dest, StreamError, Streamed};
    use super::*;
    use std::io::{self, Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Fixture {
        _sandbox: awman_test_support::TestSandbox,
        src: PathBuf,
        out: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let sandbox = awman_test_support::TestSandbox::new();
            let src = sandbox.tmp().join("src");
            let out = sandbox.tmp().join("out");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            Self {
                _sandbox: sandbox,
                src,
                out,
            }
        }
        fn dir(&self) -> OwnedFd {
            platform::context_root(&self.src, false).unwrap()
        }
        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.src.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        }
        fn dest(&self, name: &str) -> PathBuf {
            self.out.join(name)
        }
        fn copy(&self, name: &str, max: u64, dest: &Path) -> Result<StableCopy, StableCopyError> {
            copy_stable_at(
                &self.dir(),
                std::ffi::OsStr::new(name),
                &TreeTrust::HostOwned,
                max,
                dest,
                &AtomicBool::new(false),
            )
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Serves `len` bytes without holding them, recording every read size.
    struct Instrumented {
        len: u64,
        served: u64,
        reads: usize,
        largest_request: usize,
    }
    impl Read for Instrumented {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.largest_request = self.largest_request.max(buf.len());
            let n = (self.len - self.served).min(buf.len() as u64) as usize;
            self.served += n as u64;
            Ok(n)
        }
    }

    #[derive(Default)]
    struct Recording {
        total: u64,
        largest_write: usize,
    }
    impl Write for Recording {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.largest_write = self.largest_write.max(buf.len());
            self.total += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn buffer() -> Box<[u8; STREAM_BUFFER_BYTES]> {
        vec![0u8; STREAM_BUFFER_BYTES]
            .into_boxed_slice()
            .try_into()
            .unwrap()
    }

    #[test]
    fn every_read_and_write_is_bounded_by_the_fixed_buffer_whatever_the_length() {
        for len in [
            0,
            1,
            STREAM_BUFFER_BYTES as u64 - 1,
            STREAM_BUFFER_BYTES as u64,
            STREAM_BUFFER_BYTES as u64 * 3 + 17,
            // 1 GiB: far beyond the buffer, served without being held.
            1 << 30,
        ] {
            let mut src = Instrumented {
                len,
                served: 0,
                reads: 0,
                largest_request: 0,
            };
            let mut dst = Recording::default();
            let outcome = stream::stream_exact(
                &mut src,
                &mut dst,
                len,
                &mut buffer(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(outcome, Streamed::Exact, "len {len}");
            assert_eq!(dst.total, len);
            assert!(src.largest_request <= STREAM_BUFFER_BYTES, "len {len}");
            assert!(dst.largest_write <= STREAM_BUFFER_BYTES, "len {len}");
            // Chunked, not one read: ceil(len / buffer) reads plus the probe.
            let chunks = len.div_ceil(STREAM_BUFFER_BYTES as u64) as usize;
            assert_eq!(src.reads, chunks + 1, "len {len}");
        }
        assert_eq!(STREAM_BUFFER_BYTES, 64 * 1024);
    }

    #[test]
    fn growth_and_shrinkage_are_detected_without_copying_extra_bytes() {
        let len = STREAM_BUFFER_BYTES as u64 + 9;
        let mut longer = io::Cursor::new(pattern(len as usize + 5));
        let mut dst = Recording::default();
        let outcome = stream::stream_exact(
            &mut longer,
            &mut dst,
            len,
            &mut buffer(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome, Streamed::Grew);
        assert_eq!(dst.total, len, "the growth probe byte is never written");

        let mut shorter = io::Cursor::new(pattern(len as usize - 3));
        let outcome = stream::stream_exact(
            &mut shorter,
            &mut Recording::default(),
            len,
            &mut buffer(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome, Streamed::Short(len - 3));
    }

    #[test]
    fn a_reader_claiming_more_than_requested_is_refused_not_trusted() {
        struct Liar;
        impl Read for Liar {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                Ok(buf.len() + 1)
            }
        }
        let outcome = stream::stream_exact(
            &mut Liar,
            &mut Recording::default(),
            u64::MAX,
            &mut buffer(),
            &AtomicBool::new(false),
        );
        assert!(
            matches!(outcome, Err(StreamError::Read(e)) if e.kind() == io::ErrorKind::InvalidData)
        );
    }

    #[test]
    fn cancellation_and_write_failure_stop_the_chunk_loop() {
        let cancelled = AtomicBool::new(false);
        struct CancelAfterFirst<'a>(&'a AtomicBool);
        impl Read for CancelAfterFirst<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.store(true, Ordering::Relaxed);
                Ok(buf.len())
            }
        }
        let mut dst = Recording::default();
        let outcome = stream::stream_exact(
            &mut CancelAfterFirst(&cancelled),
            &mut dst,
            STREAM_BUFFER_BYTES as u64 * 4,
            &mut buffer(),
            &cancelled,
        );
        assert!(matches!(outcome, Err(StreamError::Cancelled)));
        assert_eq!(
            dst.total, STREAM_BUFFER_BYTES as u64,
            "stopped after one chunk"
        );

        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let outcome = stream::stream_exact(
            &mut io::Cursor::new(pattern(10)),
            &mut Full,
            10,
            &mut buffer(),
            &AtomicBool::new(false),
        );
        assert!(
            matches!(outcome, Err(StreamError::Write(e)) if e.raw_os_error() == Some(libc::ENOSPC))
        );
    }

    #[test]
    fn exact_zero_and_sparse_files_copy_their_logical_bytes_privately() {
        let f = Fixture::new();
        let sizes = [
            0,
            1,
            STREAM_BUFFER_BYTES,
            STREAM_BUFFER_BYTES + 1,
            STREAM_BUFFER_BYTES * 5 + 3,
        ];
        for size in sizes {
            let name = format!("f{size}");
            let bytes = pattern(size);
            f.write(&name, &bytes);
            let dest = f.dest(&name);
            let copy = f.copy(&name, size as u64, &dest).unwrap();
            assert_eq!(copy.bytes, size as u64);
            assert_eq!(std::fs::read(&dest).unwrap(), bytes);
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Sparse: a hole of several buffers, counted at its logical length.
        let sparse = f.src.join("sparse");
        let file = std::fs::File::create(&sparse).unwrap();
        file.set_len(3 * 1024 * 1024).unwrap();
        drop(file);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&sparse)
            .unwrap();
        file.write_all(b"end").unwrap();
        drop(file);
        let logical = 3 * 1024 * 1024 + 3;
        let dest = f.dest("sparse");
        assert_eq!(f.copy("sparse", logical, &dest).unwrap().bytes, logical);
        let copied = std::fs::read(&dest).unwrap();
        assert_eq!(copied.len() as u64, logical);
        assert!(copied[..3 * 1024 * 1024].iter().all(|b| *b == 0));
        assert_eq!(&copied[3 * 1024 * 1024..], b"end");
        // Executable sources stay executable for the owner only.
        let script = f.write("run.sh", b"#!/bin/sh\n");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dest = f.dest("run.sh");
        f.copy("run.sh", 100, &dest).unwrap();
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn a_file_over_the_limit_creates_nothing_and_one_at_the_limit_copies() {
        let f = Fixture::new();
        f.write("big", &pattern(1000));
        let dest = f.dest("big");
        assert!(matches!(
            f.copy("big", 999, &dest),
            Err(StableCopyError::Source(StableReadError::TooLarge(1000)))
        ));
        assert!(!dest.exists());
        assert_eq!(f.copy("big", 1000, &dest).unwrap().bytes, 1000);
    }

    #[test]
    fn links_special_files_and_directories_are_refused_and_create_nothing() {
        let f = Fixture::new();
        let target = f.write("target", b"secret");
        std::os::unix::fs::symlink(&target, f.src.join("link")).unwrap();
        std::fs::hard_link(&target, f.src.join("hard")).unwrap();
        nix::unistd::mkfifo(&f.src.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::fs::create_dir(f.src.join("sub")).unwrap();
        for (name, hard) in [
            ("link", false),
            ("fifo", false),
            ("sub", false),
            ("hard", true),
        ] {
            let dest = f.dest(name);
            let error = f.copy(name, 1 << 20, &dest).unwrap_err();
            if hard {
                assert!(matches!(
                    error,
                    StableCopyError::Source(StableReadError::HardLink)
                ));
            } else {
                assert!(
                    matches!(
                        error,
                        StableCopyError::Source(StableReadError::LinkOrSpecial)
                    ),
                    "{name}: {error}"
                );
            }
            assert!(!dest.exists(), "{name}");
        }
        // Validation applies the same refusals.
        let error = check_stable_at(
            &f.dir(),
            std::ffi::OsStr::new("link"),
            &TreeTrust::HostOwned,
            1 << 20,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            StableCopyError::Source(StableReadError::LinkOrSpecial)
        ));
    }

    #[test]
    fn the_pre_transfer_checks_refuse_foreign_owners_hard_links_and_oversize() {
        let observed = stream::Observed {
            ino: 7,
            dev: 1,
            uid: 1000,
            nlink: 1,
            len: 10,
        };
        let guest = TreeTrust::GuestWritable {
            staging: PathBuf::from("/nonexistent"),
        };
        assert!(stream::admit(observed, (7, 1), &TreeTrust::HostOwned, 1000, 10).unwrap());
        assert!(matches!(
            stream::admit(observed, (7, 1), &TreeTrust::HostOwned, 1001, 10),
            Err(StableReadError::ForeignOwner)
        ));
        // A guest-writable tree may belong to the guest's user.
        assert!(stream::admit(observed, (7, 1), &guest, 1001, 10).unwrap());
        // Replaced between stat and open: retried, not refused.
        assert!(!stream::admit(observed, (8, 1), &TreeTrust::HostOwned, 1000, 10).unwrap());
        let linked = stream::Observed {
            nlink: 2,
            ..observed
        };
        assert!(matches!(
            stream::admit(linked, (7, 1), &TreeTrust::HostOwned, 1000, 10),
            Err(StableReadError::HardLink)
        ));
        assert!(matches!(
            stream::admit(observed, (7, 1), &TreeTrust::HostOwned, 1000, 9),
            Err(StableReadError::TooLarge(10))
        ));
    }

    #[test]
    fn an_existing_destination_is_refused_and_left_untouched() {
        let f = Fixture::new();
        f.write("a", b"new");
        let dest = f.dest("a");
        std::fs::write(&dest, b"keep").unwrap();
        assert!(matches!(
            f.copy("a", 100, &dest),
            Err(StableCopyError::Write(e)) if e.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
    }

    fn copy_with_hook(
        fixture: &Fixture,
        name: &str,
        trust: &TreeTrust,
        max_bytes: u64,
        path: &Path,
        cancelled: &AtomicBool,
        hook: impl FnMut(usize) + 'static,
    ) -> Result<StableCopy, StableCopyError> {
        let mut dest = stream::PrivateFile::new(path);
        dest.after_stream = Some(Box::new(hook));
        stream::transfer(
            &fixture.dir(),
            name.as_ref(),
            trust,
            max_bytes,
            &mut dest,
            cancelled,
        )
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    #[test]
    fn a_host_file_that_keeps_changing_is_retried_then_refused_with_nothing_left() {
        let f = Fixture::new();
        let src = f.write("busy", &pattern(STREAM_BUFFER_BYTES + 1));
        let dest = f.dest("busy");
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = attempts.clone();
        let hook_src = src.clone();
        let result = copy_with_hook(
            &f,
            "busy",
            &TreeTrust::HostOwned,
            1 << 20,
            &dest,
            &AtomicBool::new(false),
            move |_| {
                seen.set(seen.get() + 1);
                append(&hook_src, b"more");
            },
        );
        assert!(matches!(
            result,
            Err(StableCopyError::Source(StableReadError::KeptChanging))
        ));
        assert_eq!(attempts.get(), HOST_READ_ATTEMPTS);
        assert!(!dest.exists());
    }

    #[test]
    fn a_guest_writable_file_that_changes_is_refused_after_one_attempt() {
        let f = Fixture::new();
        let src = f.write("busy", b"abc");
        let dest = f.dest("busy");
        let trust = TreeTrust::GuestWritable {
            staging: f.out.clone(),
        };
        let result = copy_with_hook(
            &f,
            "busy",
            &trust,
            100,
            &dest,
            &AtomicBool::new(false),
            move |_| append(&src, b"d"),
        );
        assert!(matches!(
            result,
            Err(StableCopyError::Source(StableReadError::Changed))
        ));
        assert!(!dest.exists());
    }

    #[test]
    fn a_change_then_quiet_retries_and_keeps_only_the_stable_attempt() {
        // Growth on the first attempt.
        let f = Fixture::new();
        let src = f.write("grow", b"first");
        let dest = f.dest("grow");
        let hook_src = src.clone();
        let copy = copy_with_hook(
            &f,
            "grow",
            &TreeTrust::HostOwned,
            100,
            &dest,
            &AtomicBool::new(false),
            move |attempt| {
                if attempt == 0 {
                    append(&hook_src, b"+second");
                }
            },
        )
        .unwrap();
        assert_eq!(copy.bytes, 12);
        assert_eq!(std::fs::read(&dest).unwrap(), b"first+second");

        // Atomic replacement by rename on the first attempt: the open handle
        // sees its inode unlinked (link count 0) and the retry reads the new
        // inode; no byte of the first attempt survives.
        let replacement = f.src.join("replacement");
        let src = f.write("swap", &pattern(STREAM_BUFFER_BYTES * 2));
        let dest = f.dest("swap");
        let hook_src = src.clone();
        let copy = copy_with_hook(
            &f,
            "swap",
            &TreeTrust::HostOwned,
            1 << 20,
            &dest,
            &AtomicBool::new(false),
            move |attempt| {
                if attempt == 0 {
                    std::fs::write(&replacement, b"replaced").unwrap();
                    std::fs::rename(&replacement, &hook_src).unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(copy.bytes, 8);
        assert_eq!(std::fs::read(&dest).unwrap(), b"replaced");
    }

    #[test]
    fn cancellation_before_or_during_a_copy_leaves_nothing() {
        let f = Fixture::new();
        f.write("a", &pattern(STREAM_BUFFER_BYTES * 2));
        let dest = f.dest("a");
        let cancelled = AtomicBool::new(true);
        let result = copy_stable_at(
            &f.dir(),
            std::ffi::OsStr::new("a"),
            &TreeTrust::HostOwned,
            1 << 20,
            &dest,
            &cancelled,
        );
        assert!(matches!(result, Err(StableCopyError::Cancelled)));
        assert!(!dest.exists());

        // Cancelled once the bytes are in the destination but before the
        // attempt is accepted: the written file is removed.
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let set = flag.clone();
        let observed_dest = dest.clone();
        let result = copy_with_hook(
            &f,
            "a",
            &TreeTrust::HostOwned,
            1 << 20,
            &dest,
            &flag,
            move |_| {
                assert!(observed_dest.exists(), "bytes were written");
                set.store(true, Ordering::Relaxed);
            },
        );
        assert!(matches!(result, Err(StableCopyError::Cancelled)));
        assert!(!dest.exists());
    }

    /// The real private destination with a disk that fills after `left` bytes.
    struct FillsUp {
        inner: stream::PrivateFile,
        left: u64,
    }
    impl Write for FillsUp {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = (buf.len() as u64).min(self.left) as usize;
            let file = self.inner.file.as_mut().expect("opened");
            let n = file.write(&buf[..n])?;
            self.left -= n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Dest for FillsUp {
        fn open(&mut self, executable: bool) -> io::Result<&mut dyn Write> {
            self.inner.open(executable)?;
            Ok(self)
        }
        fn written_len(&mut self) -> io::Result<u64> {
            self.inner.written_len()
        }
        fn discard(&mut self) -> io::Result<()> {
            self.inner.discard()
        }
        fn accept(&mut self) {
            self.inner.accept()
        }
    }

    #[test]
    fn a_disk_write_failure_part_way_removes_the_partial_copy() {
        let f = Fixture::new();
        f.write("a", &pattern(STREAM_BUFFER_BYTES * 3));
        let dest = f.dest("a");
        let mut sink = FillsUp {
            inner: stream::PrivateFile::new(&dest),
            left: STREAM_BUFFER_BYTES as u64 + 10,
        };
        let observed_dest = dest.clone();
        let result = stream::transfer(
            &f.dir(),
            std::ffi::OsStr::new("a"),
            &TreeTrust::HostOwned,
            1 << 20,
            &mut sink,
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result,
            Err(StableCopyError::Write(e)) if e.raw_os_error() == Some(libc::ENOSPC)
        ));
        assert!(!observed_dest.exists(), "partial bytes never remain");
    }

    #[test]
    fn validation_reads_through_the_same_checks_and_writes_nothing() {
        let f = Fixture::new();
        f.write("a", &pattern(STREAM_BUFFER_BYTES + 5));
        let check = |max| {
            check_stable_at(
                &f.dir(),
                std::ffi::OsStr::new("a"),
                &TreeTrust::HostOwned,
                max,
                &AtomicBool::new(false),
            )
        };
        assert_eq!(
            check(1 << 20).unwrap().bytes,
            STREAM_BUFFER_BYTES as u64 + 5
        );
        assert!(matches!(
            check(10),
            Err(StableCopyError::Source(StableReadError::TooLarge(_)))
        ));
        assert_eq!(std::fs::read_dir(&f.out).unwrap().count(), 0);
    }
}

/// The metadata-only walk behind size diagnostics.
#[cfg(all(test, unix))]
mod meta_walk_tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;

    struct Tree {
        _sandbox: awman_test_support::TestSandbox,
        root: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let sandbox = awman_test_support::TestSandbox::new();
            let root = sandbox.tmp().join("root");
            std::fs::create_dir_all(&root).unwrap();
            Self {
                _sandbox: sandbox,
                root,
            }
        }
        fn file(&self, rel: &str, len: usize) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![b'x'; len]).unwrap();
        }
        fn dir(&self, rel: &str) {
            std::fs::create_dir_all(self.root.join(rel)).unwrap();
        }
    }

    fn limits() -> MetaWalkLimits {
        MetaWalkLimits {
            max_entries: 10_000,
            max_depth: 64,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
        }
    }

    type Seen = Vec<(String, MetaKind, u64, usize)>;

    fn walk_with(
        tree: &Tree,
        select: &dyn Fn(&Path) -> Visit,
        limits: &MetaWalkLimits,
        cancelled: &AtomicBool,
    ) -> (Option<MetaWalkStop>, Seen) {
        let dir = platform::context_root(&tree.root, false).unwrap();
        let mut seen = Vec::new();
        let stop = walk_metadata_at(&dir, select, limits, cancelled, &mut |e| {
            seen.push((
                e.relative.to_string_lossy().into_owned(),
                e.kind,
                e.bytes,
                e.depth,
            ))
        })
        .unwrap();
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        (stop, seen)
    }

    fn all(_: &Path) -> Visit {
        Visit::Include
    }

    #[test]
    fn reports_logical_sizes_kinds_and_depths_and_completes() {
        let tree = Tree::new();
        tree.file("a.json", 5);
        tree.file("cache/big", 300);
        tree.dir("empty");
        let sparse = std::fs::File::create(tree.root.join("sparse")).unwrap();
        sparse.set_len(10 * 1024 * 1024).unwrap();
        let (stop, seen) = walk_with(&tree, &all, &limits(), &AtomicBool::new(false));
        assert_eq!(stop, None);
        assert_eq!(
            seen,
            vec![
                ("a.json".into(), MetaKind::File, 5, 1),
                ("cache".into(), MetaKind::Directory, 0, 1),
                ("cache/big".into(), MetaKind::File, 300, 2),
                ("empty".into(), MetaKind::Directory, 0, 1),
                ("sparse".into(), MetaKind::File, 10 * 1024 * 1024, 1),
            ]
        );
    }

    #[test]
    fn links_and_special_files_are_reported_as_other_and_never_opened() {
        let tree = Tree::new();
        tree.file("real", 4);
        std::os::unix::fs::symlink(tree.root.join("real"), tree.root.join("link")).unwrap();
        std::os::unix::fs::symlink("/", tree.root.join("to-root")).unwrap();
        // Opening a FIFO for reading would block this test: it is only stat'ed.
        nix::unistd::mkfifo(&tree.root.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (stop, seen) = walk_with(&tree, &all, &limits(), &AtomicBool::new(false));
        assert_eq!(stop, None);
        assert_eq!(
            seen,
            vec![
                ("fifo".into(), MetaKind::Other, 0, 1),
                ("link".into(), MetaKind::Other, 0, 1),
                ("real".into(), MetaKind::File, 4, 1),
                ("to-root".into(), MetaKind::Other, 0, 1),
            ]
        );
    }

    #[test]
    fn file_contents_are_never_read() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new();
        tree.file("locked", 77);
        let path = tree.root.join("locked");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (_, seen) = walk_with(&tree, &all, &limits(), &AtomicBool::new(false));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(seen, vec![("locked".into(), MetaKind::File, 77, 1)]);
    }

    #[test]
    fn skipped_entries_are_decided_before_examination_and_never_descended() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new();
        tree.file("keep/a", 1);
        tree.file("skipped/deep/b", 1000);
        // A link loop and an unreadable directory under the excluded path
        // would be reported or fail if examined.
        std::os::unix::fs::symlink("loop", tree.root.join("skipped-loop")).unwrap();
        tree.dir("skipped/locked");
        let locked = tree.root.join("skipped/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let asked = RefCell::new(Vec::new());
        let select = |p: &Path| {
            asked.borrow_mut().push(p.to_string_lossy().into_owned());
            if p.starts_with("skipped") || p == Path::new("skipped-loop") {
                Visit::Skip
            } else {
                Visit::Include
            }
        };
        let mut tight = limits();
        tight.max_entries = 2; // keep + keep/a: skipped entries are not counted.
        let (stop, seen) = walk_with(&tree, &select, &tight, &AtomicBool::new(false));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(stop, None);
        assert_eq!(
            seen,
            vec![
                ("keep".into(), MetaKind::Directory, 0, 1),
                ("keep/a".into(), MetaKind::File, 1, 2),
            ]
        );
        let asked = asked.into_inner();
        assert!(
            asked.iter().all(|p| !p.starts_with("skipped/")),
            "{asked:?}"
        );
    }

    #[test]
    fn enter_descends_an_ancestor_without_reporting_it() {
        let tree = Tree::new();
        tree.file("plugins/cache/x", 50);
        tree.file("plugins/config.json", 7);
        tree.file("plugins-file", 3);
        let select = |p: &Path| {
            if p == Path::new("plugins") || p == Path::new("plugins-file") {
                Visit::Enter
            } else if p.starts_with("plugins/cache") {
                Visit::Skip
            } else {
                Visit::Include
            }
        };
        let (stop, seen) = walk_with(&tree, &select, &limits(), &AtomicBool::new(false));
        assert_eq!(stop, None);
        assert_eq!(
            seen,
            vec![("plugins/config.json".into(), MetaKind::File, 7, 2)]
        );
    }

    #[test]
    fn the_entry_bound_stops_with_lower_bounds_and_an_exact_fit_completes() {
        let tree = Tree::new();
        for i in 0..6 {
            tree.file(&format!("f{i}"), 10);
        }
        let mut bound = limits();
        bound.max_entries = 6;
        let (stop, seen) = walk_with(&tree, &all, &bound, &AtomicBool::new(false));
        assert_eq!((stop, seen.len()), (None, 6));
        bound.max_entries = 4;
        let (stop, seen) = walk_with(&tree, &all, &bound, &AtomicBool::new(false));
        assert_eq!((stop, seen.len()), (Some(MetaWalkStop::Entries), 4));
    }

    #[test]
    fn the_depth_bound_stops_descent_but_walks_the_rest() {
        let tree = Tree::new();
        tree.file("a/b/c/deep", 9);
        tree.file("top", 1);
        tree.dir("x/y/empty");
        let mut bound = limits();
        bound.max_depth = 2;
        let (stop, seen) = walk_with(&tree, &all, &bound, &AtomicBool::new(false));
        assert_eq!(stop, Some(MetaWalkStop::Depth));
        let names: Vec<_> = seen.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, vec!["a", "a/b", "top", "x", "x/y"]);

        // A directory at the bound with nothing selected below it is complete.
        let tree = Tree::new();
        tree.dir("x/y");
        tree.file("x/y/excluded", 1);
        let select = |p: &Path| {
            if p.starts_with("x/y/") {
                Visit::Skip
            } else {
                Visit::Include
            }
        };
        let (stop, _) = walk_with(&tree, &select, &bound, &AtomicBool::new(false));
        assert_eq!(stop, None);
    }

    #[test]
    fn deadline_and_cancellation_stop_before_examining_more() {
        let tree = Tree::new();
        tree.file("a", 1);
        let mut past = limits();
        past.deadline = std::time::Instant::now() - std::time::Duration::from_millis(1);
        let (stop, seen) = walk_with(&tree, &all, &past, &AtomicBool::new(false));
        assert_eq!((stop, seen.len()), (Some(MetaWalkStop::Deadline), 0));
        let (stop, seen) = walk_with(&tree, &all, &limits(), &AtomicBool::new(true));
        assert_eq!((stop, seen.len()), (Some(MetaWalkStop::Cancelled), 0));
    }

    #[test]
    fn cancellation_during_a_depth_probe_stops_even_when_all_children_are_skipped() {
        let tree = Tree::new();
        tree.file("at-bound/skipped-a", 1);
        tree.file("at-bound/skipped-b", 1);
        let cancelled = AtomicBool::new(false);
        let select = |path: &Path| {
            if path.components().count() > 1 {
                cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                Visit::Skip
            } else {
                Visit::Include
            }
        };
        let bound = MetaWalkLimits {
            max_depth: 1,
            ..limits()
        };
        let (stop, seen) = walk_with(&tree, &select, &bound, &cancelled);
        assert_eq!(stop, Some(MetaWalkStop::Cancelled));
        assert_eq!(seen, vec![("at-bound".into(), MetaKind::Directory, 0, 1)]);
    }
}
