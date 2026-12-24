//! Incomplete worktree teardowns: what is left and how to recognise it.
//!
//! Removing a worktree has two results: Git's registration and the
//! directory. When Git drops the registration but the directory cannot be
//! deleted, nothing else remembers the directory. A [`TeardownRecord`] keeps
//! its identity, so `awman clean` can finish the removal the user already
//! authorised, and only while the leftover is exactly what was recorded.
//!
//! Records live at `<data home>/worktree-teardowns/<path digest>.json` and
//! are owner-only. A record grants nothing by itself: the node identity and
//! the [`TreeSnapshot`] fingerprint must both still match.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::data::cleanup::NodeIdentity;
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::data_paths::data_home;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::{
    create_private_dir, read_private_json, remove_private_file, write_private_json_atomic,
};

/// Directory under the data home that holds the records.
pub const WORKTREE_TEARDOWNS_DIR: &str = "worktree-teardowns";

pub const TEARDOWN_SCHEMA: u32 = 1;

/// Deepest nesting a snapshot describes.
const MAX_DEPTH: usize = 200;

/// A directory an authorised teardown unregistered but could not delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeardownRecord {
    pub schema_version: u32,
    /// The repository the worktree was registered in.
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    /// Identity of the directory. `None` where the platform has none.
    pub node: Option<NodeIdentity>,
    /// [`TreeSnapshot::fingerprint`] of what was left. `None` when it could
    /// not be read; such a leftover is never treated as reviewed.
    pub leftover: Option<String>,
    /// Why it could not be deleted.
    pub reason: String,
    pub recorded_at: awman_time::DateTime<awman_time::Utc>,
}

/// Owner-only store of [`TeardownRecord`]s.
#[derive(Debug, Clone)]
pub struct TeardownStore {
    root: PathBuf,
}

impl TeardownStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_home(env)?.join(WORKTREE_TEARDOWNS_DIR),
        })
    }

    fn record_path(&self, worktree: &Path) -> PathBuf {
        let digest = sha256_hex(worktree.as_os_str().as_encoded_bytes());
        self.root.join(format!("{}.json", &digest[..32]))
    }

    /// The record for `worktree`. One for another path or schema is an
    /// error, never "no record".
    pub fn load(&self, worktree: &Path) -> Result<Option<TeardownRecord>, DataError> {
        let path = self.record_path(worktree);
        let record = read_private_json::<TeardownRecord>(&path)?;
        match &record {
            Some(r) if r.schema_version != TEARDOWN_SCHEMA || r.worktree_path != worktree => {
                Err(DataError::Other(format!(
                    "teardown record {} does not describe {}",
                    path.display(),
                    worktree.display()
                )))
            }
            _ => Ok(record),
        }
    }

    pub fn save(&self, record: &TeardownRecord) -> Result<(), DataError> {
        create_private_dir(&self.root)?;
        write_private_json_atomic(&self.record_path(&record.worktree_path), record, || Ok(()))
    }

    /// Forget the record. Absent is success.
    pub fn remove(&self, worktree: &Path) -> Result<(), DataError> {
        remove_private_file(&self.record_path(worktree))
    }
}

/// What one entry of a tree was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeEntryKind {
    Directory,
    File,
    Link,
    Special,
}

/// One entry. A directory's size and time are not kept: deleting a child
/// changes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeEntry {
    pub kind: TreeEntryKind,
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
}

/// The metadata of every entry beneath a directory, read without following
/// links. File contents are not read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeSnapshot {
    pub entries: BTreeMap<PathBuf, TreeEntry>,
}

impl TreeSnapshot {
    /// Describe everything beneath `dir`, which must be a real directory.
    pub fn read(
        dir: &Path,
        check: &mut dyn FnMut() -> Result<(), DataError>,
    ) -> Result<Self, DataError> {
        let meta = std::fs::symlink_metadata(dir).map_err(|e| DataError::io(dir, e))?;
        if !meta.is_dir() {
            return Err(DataError::InvalidPath {
                path: dir.to_path_buf(),
                reason: "is not a directory".into(),
            });
        }
        let mut snapshot = Self::default();
        snapshot.walk(dir, Path::new(""), 0, check)?;
        Ok(snapshot)
    }

    fn walk(
        &mut self,
        root: &Path,
        relative: &Path,
        depth: usize,
        check: &mut dyn FnMut() -> Result<(), DataError>,
    ) -> Result<(), DataError> {
        let dir = root.join(relative);
        if depth > MAX_DEPTH {
            return Err(DataError::InvalidPath {
                path: dir,
                reason: "is nested too deeply to inspect".into(),
            });
        }
        for entry in std::fs::read_dir(&dir).map_err(|e| DataError::io(&dir, e))? {
            check()?;
            let entry = entry.map_err(|e| DataError::io(&dir, e))?;
            let child = relative.join(entry.file_name());
            // `DirEntry::metadata` does not follow a link.
            let meta = entry
                .metadata()
                .map_err(|e| DataError::io(root.join(&child), e))?;
            let kind = if meta.file_type().is_symlink() {
                TreeEntryKind::Link
            } else if meta.is_dir() {
                TreeEntryKind::Directory
            } else if meta.is_file() {
                TreeEntryKind::File
            } else {
                TreeEntryKind::Special
            };
            let directory = kind == TreeEntryKind::Directory;
            self.entries.insert(
                child.clone(),
                TreeEntry {
                    kind,
                    len: if directory { 0 } else { meta.len() },
                    modified: if directory {
                        None
                    } else {
                        meta.modified().ok()
                    },
                },
            );
            if directory {
                self.walk(root, &child, depth + 1, check)?;
            }
        }
        Ok(())
    }

    /// Entries that are not directories: everything that can hold content.
    pub fn contents(&self) -> impl Iterator<Item = (&PathBuf, &TreeEntry)> {
        self.entries
            .iter()
            .filter(|(_, e)| e.kind != TreeEntryKind::Directory)
    }

    /// Whether every content entry here was already in `earlier`, unchanged.
    pub fn is_remainder_of(&self, earlier: &TreeSnapshot) -> bool {
        self.contents()
            .all(|(path, entry)| earlier.entries.get(path) == Some(entry))
    }

    /// A digest that changes when any entry appears, vanishes, or changes
    /// kind, size or modification time.
    pub fn fingerprint(&self) -> String {
        let mut text = Vec::new();
        for (path, entry) in &self.entries {
            let modified = entry
                .modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            text.extend_from_slice(path.as_os_str().as_encoded_bytes());
            text.extend_from_slice(
                format!("\0{:?}\0{}\0{modified}\0", entry.kind, entry.len).as_bytes(),
            );
        }
        sha256_hex(&text)
    }
}

/// Give the owner read, write and search permission on every directory of
/// the tree at `root/relative`, so that its entries can be deleted (a Go
/// module cache, for one, is read-only). Only directories are changed, no
/// link is followed, and nothing on another filesystem is touched. Best
/// effort: what cannot be changed is reported by the removal that follows.
pub fn make_directories_removable(root: &Path, relative: &Path, node: Option<NodeIdentity>) {
    #[cfg(unix)]
    imp::unlock(root, relative, node);
    #[cfg(not(unix))]
    let _ = (root, relative, node);
}

#[cfg(unix)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStringExt;
    use std::path::Path;

    use nix::errno::Errno;
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{fchmod, fchmodat, fstat, fstatat, FchmodatFlags, Mode, SFlag};

    use crate::data::cleanup::NodeIdentity;
    use crate::data::fs::safe_tree::platform::{context_root, open_dir_at};

    pub(super) fn unlock(root: &Path, relative: &Path, node: Option<NodeIdentity>) {
        let Ok(mut dir) = context_root(root, false) else {
            return;
        };
        let mut names: Vec<&OsStr> = relative.iter().collect();
        let Some(leaf) = names.pop() else { return };
        for name in names {
            match open_dir_at(&dir, name) {
                Ok(next) => dir = next,
                Err(_) => return,
            }
        }
        let Ok(stat) = fstatat(&dir, leaf, AtFlags::AT_SYMLINK_NOFOLLOW) else {
            return;
        };
        #[allow(clippy::unnecessary_cast)]
        let same =
            node.is_some_and(|n| (n.device, n.inode) == (stat.st_dev as u64, stat.st_ino as u64));
        if same {
            open_directories(&dir, leaf, stat.st_dev, 0);
        }
    }

    fn open_directories(parent: &OwnedFd, name: &OsStr, device: nix::libc::dev_t, depth: usize) {
        if depth > super::MAX_DEPTH {
            return;
        }
        let dir = match open_dir_at(parent, name) {
            Ok(dir) => dir,
            // Not readable: only then is the mode changed by name, and a
            // link at that name is not followed.
            Err(e) if e.raw_os_error() == Some(Errno::EACCES as i32) => {
                if fchmodat(parent, name, Mode::S_IRWXU, FchmodatFlags::NoFollowSymlink).is_err() {
                    return;
                }
                match open_dir_at(parent, name) {
                    Ok(dir) => dir,
                    Err(_) => return,
                }
            }
            Err(_) => return,
        };
        let Ok(stat) = fstat(&dir) else { return };
        if stat.st_dev != device {
            return;
        }
        let mode = Mode::from_bits_truncate(stat.st_mode);
        if !mode.contains(Mode::S_IRWXU) && fchmod(&dir, mode | Mode::S_IRWXU).is_err() {
            return;
        }
        let Ok(copy) = nix::unistd::dup(&dir) else {
            return;
        };
        let Ok(entries) = nix::dir::Dir::from_fd(copy) else {
            return;
        };
        let children: Vec<OsString> = entries
            .into_iter()
            .flatten()
            .map(|e| OsString::from_vec(e.file_name().to_bytes().to_vec()))
            .filter(|n| n != "." && n != "..")
            .collect();
        for child in children {
            let is_dir =
                fstatat(&dir, child.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW).is_ok_and(|s| {
                    SFlag::from_bits_truncate(s.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
                });
            if is_dir {
                open_directories(&dir, &child, device, depth + 1);
            }
        }
    }
}
