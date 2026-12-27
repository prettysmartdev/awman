//! Pin directory handles against replacement while copying inert metadata.
//! CreateFile sharing and OPEN_REPARSE_POINT semantics:
//! https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::DELETE;

use super::{is_lock_name, lock_name, MetadataPublishError};

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x0000_0400;
const SHARE_READ: u32 = 1;

fn context(operation: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}", path.display()),
    )
}

type Publisher = fn(&File, &std::ffi::OsStr) -> io::Result<()>;
static PUBLISHER: std::sync::OnceLock<Publisher> = std::sync::OnceLock::new();

pub(super) fn install_publisher(publisher: Publisher) {
    let _ = PUBLISHER.set(publisher);
}

pub(in crate::data::fs) fn pinned(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        // No write/delete sharing: the checked object cannot become a junction,
        // be renamed, or be replaced while a descendant is opened by pathname.
        .share_mode(SHARE_READ)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| context("pin metadata", path, e))?;
    if file.metadata()?.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Git metadata traverses a reparse point",
        ));
    }
    Ok(file)
}

fn parents(path: &Path, create: bool) -> io::Result<(PathBuf, Vec<File>)> {
    let path = std::path::absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing metadata parent"))?;
    let mut current = PathBuf::new();
    let mut handles = Vec::new();
    for component in parent.components() {
        match component {
            Component::Prefix(prefix) => {
                if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                    return Err(io::Error::other("Git metadata must be on a local disk"));
                }
                current.push(prefix.as_os_str());
                continue;
            }
            Component::RootDir => current.push(component.as_os_str()),
            Component::Normal(name) => {
                if name.to_string_lossy().contains(':') {
                    return Err(io::Error::other("metadata stream path refused"));
                }
                current.push(name);
            }
            _ => return Err(io::Error::other("non-normal metadata path")),
        }
        let handle = match pinned(&current) {
            Ok(handle) => handle,
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(context("create metadata ancestor", &current, e)),
                }
                pinned(&current)?
            }
            Err(e) => return Err(e),
        };
        if !handle.metadata()?.is_dir() {
            return Err(io::Error::other("metadata ancestor is not a directory"));
        }
        handles.push(handle);
    }
    if path
        .file_name()
        .is_none_or(|name| name.to_string_lossy().contains(':'))
    {
        return Err(io::Error::other("invalid metadata filename"));
    }
    Ok((path, handles))
}

/// Read a regular file without following a reparse point; `None` if absent.
pub(super) fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let (path, _parents) = match parents(path, false) {
        Ok(found) => found,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    read_pinned(&path)
}

fn read_pinned(path: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut file = match pinned(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Git metadata is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    let (path, _parents) = match parents(path, false) {
        Ok(found) => found,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    match pinned(&path) {
        Ok(existing) if !existing.metadata()?.is_file() => {
            return Err(io::Error::other("Git metadata is not a regular file"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(context("remove metadata", &path, e)),
        _ => Ok(()),
    }
}

/// An exclusively created `<name>.lock` owned by this process. Its handle
/// shares only reading, so no other process can write, rename or delete it
/// while it is held; the native publisher renames this handle over the
/// destination (replacing the directory entry, never writing the old file).
pub(super) struct Lock {
    /// `.git` or the like and every directory above it, see [`pinned`].
    parents: Vec<File>,
    destination: PathBuf,
    lock_path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl Lock {
    pub(super) fn acquire(destination: &Path) -> Result<Self, MetadataPublishError> {
        let original = destination;
        if PUBLISHER.get().is_none() {
            return Err(MetadataPublishError::io(
                original,
                io::Error::other("native Windows metadata publisher is not installed"),
            ));
        }
        let (destination, parents) =
            parents(destination, true).map_err(|e| MetadataPublishError::io(original, e))?;
        match pinned(&destination) {
            Ok(existing) => {
                let is_file = existing
                    .metadata()
                    .map_err(|e| MetadataPublishError::io(original, e))?
                    .is_file();
                if !is_file {
                    return Err(MetadataPublishError::Unsafe {
                        path: original.into(),
                        reason: "destination is not a regular file",
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                return Err(MetadataPublishError::Unsafe {
                    path: original.into(),
                    reason: "destination is a reparse point",
                })
            }
            Err(e) => return Err(MetadataPublishError::io(original, e)),
        }
        let name = destination
            .file_name()
            .ok_or_else(|| MetadataPublishError::io(original, io::Error::other("no filename")))?;
        let lock_path = destination.with_file_name(lock_name(name));
        // CREATE_NEW: an existing lock (or reparse point) is never reused.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(SHARE_READ)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(MetadataPublishError::Locked(lock_path))
            }
            Err(e) => return Err(MetadataPublishError::io(&lock_path, e)),
        };
        Ok(Self {
            parents,
            destination,
            lock_path,
            file: Some(file),
            committed: false,
        })
    }

    /// Close the directories. While they are open, Windows refuses a rename by
    /// path into them, as it opens the target's directory for writing.
    ///
    /// The open lock file still keeps them in place: Windows doesn't rename a
    /// directory with an open file below it, nor turn one that is not empty
    /// into a junction. The publication renames the file by its handle.
    pub(super) fn release_directories(&mut self) {
        self.parents.clear();
    }

    pub(super) fn current(&self) -> io::Result<Option<Vec<u8>>> {
        read_pinned(&self.destination)
    }

    pub(super) fn write_all_from(&mut self, input: &mut dyn std::io::Read) -> io::Result<()> {
        let file = self.file.as_mut().expect("open lock");
        io::copy(input, file).map_err(|e| context("copy metadata bytes", &self.lock_path, e))?;
        file.sync_all()
            .map_err(|e| context("sync metadata", &self.lock_path, e))
    }

    /// Replace what was written so far.
    pub(super) fn rewrite(
        &mut self,
        bytes: &[u8],
        modified: std::time::SystemTime,
    ) -> io::Result<()> {
        use std::io::{Seek, Write};
        let file = self.file.as_mut().expect("open lock");
        file.rewind()
            .and_then(|()| file.write_all(bytes))
            .and_then(|()| file.set_len(bytes.len() as u64))
            .and_then(|()| file.set_modified(modified))
            .and_then(|()| file.sync_all())
            .map_err(|e| context("replace metadata bytes", &self.lock_path, e))
    }

    pub(super) fn commit(mut self) -> Result<(), MetadataPublishError> {
        let publish = PUBLISHER.get().ok_or_else(|| {
            MetadataPublishError::io(
                &self.destination,
                io::Error::other("native Windows metadata publisher is not installed"),
            )
        })?;
        let name = self.destination.file_name().expect("checked filename");
        publish(self.file.as_ref().expect("open lock"), name)
            .map_err(|e| MetadataPublishError::io(&self.destination, e))?;
        // The handle now names the destination; the lock name is gone.
        self.committed = true;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // The name is removed by path, so hold the directories again, if they
        // were released, before the file is closed.
        let _parents =
            (!self.committed && self.parents.is_empty()).then(|| parents(&self.destination, false));
        // Close the non-delete-sharing handle before removing its name.
        self.file.take();
        if !self.committed {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

pub(super) fn copy(source: &Path, destination: &Path) -> io::Result<()> {
    if PUBLISHER.get().is_none() {
        return Err(io::Error::other(
            "native Windows metadata publisher is not installed",
        ));
    }
    let (source, _source_parents) = parents(source, false)?;
    let (destination, _destination_parents) = parents(destination, true)?;
    let mut input = pinned(&source)?;
    let metadata = input.metadata()?;
    if metadata.is_dir() {
        match fs::create_dir(&destination) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(context("create metadata directory", &destination, e)),
        }
        let output = pinned(&destination)?;
        if !output.metadata()?.is_dir() {
            return Err(io::Error::other("metadata destination is not a directory"));
        }
        for entry in fs::read_dir(&source).map_err(|e| context("list metadata", &source, e))? {
            let entry = entry?;
            // Another writer's lock is never metadata to copy.
            if is_lock_name(&entry.file_name()) {
                continue;
            }
            copy(&entry.path(), &destination.join(entry.file_name()))?;
        }
    } else if metadata.is_file() {
        // Replace the directory entry through `<name>.lock` rather than
        // truncating an existing file: even a concurrently substituted hard
        // link cannot modify another file, and Git's lock is honoured.
        super::GitMetadataCopy::prepare_from(&mut input, &destination, None)?.commit()?;
    } else {
        return Err(io::Error::other("unsafe Git metadata"));
    }
    Ok(())
}
