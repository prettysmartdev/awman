//! Local work item files (Layer 0): `NNNN-*.md` lookup, safe reads, creation.
//!
//! Reading a work item as *input* is confined to the checkout: an explicit
//! path or a configured directory that resolves outside `git_root` is refused,
//! and the opened file is checked against the path that was validated, so a
//! symlink swapped in between cannot lead outside.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::data::error::DataError;
use crate::data::fs::work_item_draft::MAX_WORK_ITEM_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalWorkItemFile {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug)]
pub enum LocalWorkItemFileError {
    NotFound {
        path: PathBuf,
    },
    OutsideCheckout {
        path: PathBuf,
    },
    NotRegular {
        path: PathBuf,
    },
    TooLarge {
        limit: u64,
    },
    InvalidUtf8 {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for LocalWorkItemFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { path } => write!(f, "work item file not found: {}", path.display()),
            Self::OutsideCheckout { path } => write!(
                f,
                "work item {} is outside the repository checkout; refusing to read it",
                path.display()
            ),
            Self::NotRegular { path } => {
                write!(f, "work item {} is not a regular file", path.display())
            }
            Self::TooLarge { limit } => {
                write!(f, "work item is larger than the {limit}-byte limit")
            }
            Self::InvalidUtf8 { path } => {
                write!(f, "work item {} is not valid UTF-8", path.display())
            }
            Self::Io { path, source } => {
                write!(f, "cannot read work item {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for LocalWorkItemFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_error(path: &Path, source: std::io::Error) -> LocalWorkItemFileError {
    if source.kind() == std::io::ErrorKind::NotFound {
        LocalWorkItemFileError::NotFound {
            path: path.to_path_buf(),
        }
    } else {
        LocalWorkItemFileError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

fn confined(
    git_root: &Path,
    candidate: &Path,
) -> Result<(PathBuf, PathBuf), LocalWorkItemFileError> {
    let root = std::fs::canonicalize(git_root).map_err(|e| io_error(git_root, e))?;
    let canonical = std::fs::canonicalize(candidate).map_err(|e| io_error(candidate, e))?;
    if !canonical.starts_with(&root) {
        return Err(LocalWorkItemFileError::OutsideCheckout {
            path: candidate.to_path_buf(),
        });
    }
    Ok((root, canonical))
}

/// Refuse links in every component, including links pointing back inside the
/// source. On Unix retain an opened directory for every descriptor-relative
/// step, so replacing an ancestor cannot redirect the read.
fn open_confined(
    root: &Path,
    path: &Path,
    directory: bool,
) -> Result<std::fs::File, LocalWorkItemFileError> {
    use crate::data::fs::repo_tree::RepoTree;
    if std::fs::symlink_metadata(root)
        .map_err(|e| io_error(root, e))?
        .file_type()
        .is_symlink()
    {
        return Err(LocalWorkItemFileError::OutsideCheckout { path: path.into() });
    }
    let tree = RepoTree::open(root)
        .map_err(|_| LocalWorkItemFileError::OutsideCheckout { path: path.into() })?;
    let relative = match tree.relative(path) {
        Some(rel) => tree
            .path_of(&rel)
            .strip_prefix(tree.root())
            .expect("tree-relative path")
            .to_path_buf(),
        None if directory && (path == root || path == tree.root()) => PathBuf::new(),
        None => return Err(LocalWorkItemFileError::OutsideCheckout { path: path.into() }),
    };
    #[cfg(unix)]
    {
        use nix::fcntl::{openat, OFlag, AT_FDCWD};
        use nix::sys::stat::Mode;
        let mut current = openat(
            AT_FDCWD,
            tree.root(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_error(root, e.into()))?;
        let parts: Vec<_> = relative.components().collect();
        for (index, part) in parts.iter().enumerate() {
            let is_dir = index + 1 < parts.len() || directory;
            let flags = OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK
                | OFlag::O_CLOEXEC
                | if is_dir {
                    OFlag::O_DIRECTORY
                } else {
                    OFlag::empty()
                };
            current = openat(&current, Path::new(part.as_os_str()), flags, Mode::empty()).map_err(
                |e| match e {
                    nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR => {
                        LocalWorkItemFileError::OutsideCheckout { path: path.into() }
                    }
                    _ => io_error(path, e.into()),
                },
            )?;
        }
        Ok(std::fs::File::from(current))
    }
    #[cfg(not(unix))]
    {
        let mut current = tree.root().to_path_buf();
        for part in relative.components() {
            current.push(part);
            if std::fs::symlink_metadata(&current)
                .map_err(|e| io_error(path, e))?
                .file_type()
                .is_symlink()
            {
                return Err(LocalWorkItemFileError::OutsideCheckout { path: path.into() });
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // CreateFile needs BACKUP_SEMANTICS to open a directory. Keep
            // the final component unfollowed, just like the Unix reader.
            const BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT);
        }
        let file = options.open(&current).map_err(|e| io_error(path, e))?;
        let metadata = file.metadata().map_err(|e| io_error(path, e))?;
        if metadata.file_type().is_symlink() || (directory && !metadata.is_dir()) {
            return Err(LocalWorkItemFileError::OutsideCheckout { path: path.into() });
        }
        Ok(file)
    }
}

/// Every `format!("{number:04}-") + *.md` file directly in `directory`,
/// sorted by path. A missing directory yields none; the directory must lie
/// inside the checkout; other IO errors (including per-entry ones) propagate.
pub fn matching_work_item_files(
    git_root: &Path,
    directory: &Path,
    number: u32,
) -> Result<Vec<PathBuf>, LocalWorkItemFileError> {
    // Ordinary commands retain the existing canonical-containment policy,
    // including in-checkout links. Named workflows use the strict reader below.
    let directory_root = match std::fs::canonicalize(directory) {
        Ok(_) => confined(git_root, directory)?.1,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(directory, e)),
    };
    let prefix = format!("{number:04}-");
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(directory_root).map_err(|e| io_error(directory, e))? {
        let entry = entry.map_err(|e| io_error(directory, e))?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".md"))
        {
            paths.push(directory.join(name));
        }
    }
    paths.sort();
    Ok(paths)
}

/// Read the files observed during lookup, refusing replacement of a listed
/// inode before its bounded no-follow read. The returned contents are frozen.
pub fn read_matching_work_item_files(
    git_root: &Path,
    directory: &Path,
    number: u32,
) -> Result<Vec<LocalWorkItemFile>, LocalWorkItemFileError> {
    listed_work_item_files(git_root, directory, number)?
        .into_iter()
        .map(|(path, identity)| {
            read_local_work_item_checked(git_root, git_root, &path, Some(&identity), true)
        })
        .collect()
}

fn listed_work_item_files(
    git_root: &Path,
    directory: &Path,
    number: u32,
) -> Result<Vec<(PathBuf, std::fs::Metadata)>, LocalWorkItemFileError> {
    // Check lexical confinement before ENOENT: an escaped missing directory
    // is invalid configuration, never evidence that the source is absent.
    let tree = crate::data::fs::repo_tree::RepoTree::open(git_root).map_err(|_| {
        LocalWorkItemFileError::OutsideCheckout {
            path: directory.into(),
        }
    })?;
    if tree.relative(directory).is_none() && directory != git_root {
        return Err(LocalWorkItemFileError::OutsideCheckout {
            path: directory.into(),
        });
    }
    let _directory_guard = match open_confined(git_root, directory, true) {
        Ok(file) => file,
        Err(LocalWorkItemFileError::NotFound { .. }) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let canonical_dir = match std::fs::canonicalize(directory) {
        Ok(_) => confined(git_root, directory)?.1,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(directory, e)),
    };
    let prefix = format!("{number:04}-");
    let mut matches = Vec::new();
    let entries = std::fs::read_dir(&canonical_dir).map_err(|e| io_error(directory, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_error(directory, e))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(&prefix) && name.ends_with(".md") {
            // Keep the configured spelling of the directory in the result.
            let identity = entry.metadata().map_err(|e| io_error(&entry.path(), e))?;
            matches.push((directory.join(name), identity));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let before = _directory_guard
            .metadata()
            .map_err(|e| io_error(directory, e))?;
        let after = open_confined(git_root, directory, true)?
            .metadata()
            .map_err(|e| io_error(directory, e))?;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(LocalWorkItemFileError::OutsideCheckout {
                path: directory.into(),
            });
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(matches)
}

/// Read a local work item. A relative `path` resolves from `working_dir`. The
/// file must be inside the checkout once symlinks are resolved, a regular
/// file, within the size cap and strict UTF-8.
pub fn read_local_work_item(
    git_root: &Path,
    working_dir: &Path,
    path: &Path,
) -> Result<LocalWorkItemFile, LocalWorkItemFileError> {
    read_local_work_item_checked(git_root, working_dir, path, None, false)
}

/// A named-project workflow refuses every symlink in the selected path.
pub fn read_project_work_item(
    git_root: &Path,
    working_dir: &Path,
    path: &Path,
) -> Result<LocalWorkItemFile, LocalWorkItemFileError> {
    read_local_work_item_checked(git_root, working_dir, path, None, true)
}

fn read_local_work_item_checked(
    git_root: &Path,
    working_dir: &Path,
    path: &Path,
    expected: Option<&std::fs::Metadata>,
    refuse_links: bool,
) -> Result<LocalWorkItemFile, LocalWorkItemFileError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_dir.join(path)
    };
    let (_, canonical) = confined(git_root, &joined)?;

    // Windows cannot open directories as ordinary files. Classify them before
    // opening, and still check the opened descriptor below for replacements.
    if !std::fs::metadata(&canonical)
        .map_err(|e| io_error(&joined, e))?
        .is_file()
    {
        return Err(LocalWorkItemFileError::NotRegular { path: joined });
    }

    let file = if refuse_links {
        open_confined(git_root, &joined, false)?
    } else {
        // Preserve ordinary resolution's canonical in-root links, while still
        // refusing replacement of the final canonical component by a link.
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC);
        }
        options.open(&canonical).map_err(|e| io_error(&joined, e))?
    };
    let meta = file.metadata().map_err(|e| io_error(&joined, e))?;
    if !meta.is_file() {
        return Err(LocalWorkItemFileError::NotRegular { path: joined });
    }
    if let Some(expected) = expected {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if expected.ino() != meta.ino() || expected.dev() != meta.dev() {
                return Err(LocalWorkItemFileError::OutsideCheckout { path: joined });
            }
        }
        if expected.file_type().is_symlink()
            || expected.len() != meta.len()
            || expected.modified().ok() != meta.modified().ok()
        {
            return Err(LocalWorkItemFileError::OutsideCheckout { path: joined });
        }
    }
    // Re-check containment after the open: a directory swapped for a symlink
    // meanwhile would resolve elsewhere than the descriptor we hold.
    let (_, again) = confined(git_root, &joined)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::metadata(&again).map_err(|e| io_error(&joined, e))?;
        if again != canonical || now.ino() != meta.ino() || now.dev() != meta.dev() {
            return Err(LocalWorkItemFileError::OutsideCheckout { path: joined });
        }
    }
    if meta.len() > MAX_WORK_ITEM_BYTES {
        return Err(LocalWorkItemFileError::TooLarge {
            limit: MAX_WORK_ITEM_BYTES,
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_WORK_ITEM_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(&joined, e))?;
    if bytes.len() as u64 > MAX_WORK_ITEM_BYTES {
        return Err(LocalWorkItemFileError::TooLarge {
            limit: MAX_WORK_ITEM_BYTES,
        });
    }
    let content = String::from_utf8(bytes).map_err(|_| LocalWorkItemFileError::InvalidUtf8 {
        path: joined.clone(),
    })?;
    Ok(LocalWorkItemFile {
        path: canonical,
        content,
    })
}

/// Read the work item template (`workItems.template`). It comes from repo
/// config and its text can be published to a remote tracker by `new spec`, so
/// it is read like any local work item: confined to the checkout once
/// symlinks are resolved, a regular file (never a FIFO), within the size cap
/// and strict UTF-8.
pub fn read_work_item_template(git_root: &Path, path: &Path) -> Result<String, DataError> {
    read_local_work_item(git_root, git_root, path)
        .map(|file| file.content)
        .map_err(|e| DataError::InvalidPath {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })
}

/// One more than the highest `NNNN-*` number in `directory` (1 when it is
/// missing or empty). Directory errors propagate rather than restarting at 1.
pub fn next_work_item_number(directory: &Path) -> Result<u32, DataError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(1),
        Err(e) => return Err(DataError::io(directory, e)),
    };
    let mut max = 0u32;
    for entry in entries {
        let entry = entry.map_err(|e| DataError::io(directory, e))?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        let bytes = s.as_bytes();
        if bytes.len() >= 5 && bytes[4] == b'-' && bytes[..4].iter().all(u8::is_ascii_digit) {
            if let Ok(n) = s[..4].parse::<u32>() {
                max = max.max(n);
            }
        }
    }
    max.checked_add(1).ok_or_else(|| DataError::InvalidPath {
        path: directory.to_path_buf(),
        reason: "work item numbers are exhausted".into(),
    })
}

/// Create `<directory>/<NNNN>-<slug>.md` (and the directory) with `body`,
/// failing rather than overwriting an existing file. `git_root` is the
/// checkout the directory is configured relative to; creation keeps the
/// configured location even when it is outside it.
pub fn write_new_local_work_item(
    git_root: &Path,
    directory: &Path,
    number: u32,
    slug: &str,
    body: &str,
) -> Result<PathBuf, DataError> {
    use crate::data::fs::repo_tree::{CreateOutcome, RepoTree};
    use std::io::Write;
    if slug.is_empty() || slug.contains(['/', '\\']) || slug == "." || slug == ".." {
        return Err(DataError::InvalidPath {
            path: directory.to_path_buf(),
            reason: format!("invalid work item slug {slug:?}"),
        });
    }
    let path = directory.join(format!("{number:04}-{slug}.md"));
    // Inside the checkout the write is anchored at its root with no-follow,
    // descriptor-relative opens: an ancestor replaced by a link after the
    // caller validated it cannot carry the file elsewhere.
    if let Some((tree, rel)) = RepoTree::open(git_root)
        .ok()
        .and_then(|tree| tree.relative(&path).map(|rel| (tree, rel)))
    {
        return match tree.create_new(&rel, body.as_bytes()) {
            Ok(CreateOutcome::Created) => Ok(path),
            Ok(CreateOutcome::Existing) => Err(DataError::io(
                &path,
                std::io::Error::new(std::io::ErrorKind::AlreadyExists, "file exists"),
            )),
            Err(e) => Err(DataError::InvalidPath {
                path,
                reason: e.to_string(),
            }),
        };
    }
    // A configured location outside the checkout keeps the plain creation.
    std::fs::create_dir_all(directory).map_err(|e| DataError::io(directory, e))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| DataError::io(&path, e))?;
    file.write_all(body.as_bytes())
        .map_err(|e| DataError::io(&path, e))?;
    Ok(path)
}

#[cfg(all(test, unix))]
mod lookup_identity_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    #[test]
    fn replacing_a_listed_file_with_a_regular_file_or_symlink_is_refused() {
        use std::os::unix::fs::symlink;
        let s = TestSandbox::for_test(TestCase::component("data::fs::work_item_files::lookup_identity_tests::replacing_a_listed_file_with_a_regular_file_or_symlink_is_refused"));
        let root = s.work();
        let dir = root.join("items");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("0042-item.md");
        std::fs::write(&path, "# original").unwrap();
        let listed = listed_work_item_files(&root, &dir, 42).unwrap();
        let (_, identity) = &listed[0];
        std::fs::rename(&path, dir.join("original.md")).unwrap();
        std::fs::write(&path, "# replaced").unwrap();
        assert!(read_local_work_item_checked(&root, &root, &path, Some(identity), true).is_err());
        std::fs::remove_file(&path).unwrap();
        symlink(dir.join("original.md"), &path).unwrap();
        assert!(read_local_work_item_checked(&root, &root, &path, Some(identity), true).is_err());
    }
}
