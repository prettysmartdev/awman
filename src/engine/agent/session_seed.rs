//! One-way seeding of a private session storage directory from the host
//! (`SessionStorageDir::seed_from_home`).
//!
//! opencode-v2 receives a private, per-execution copy of host
//! `~/.config/opencode` so the 2.x process can read the user's configuration
//! without ever writing to the files OpenCode 1.x reads. Rules:
//!
//! - regular files and directories only; unsafe entries fail the launch;
//!   `node_modules` and `.git` are excluded;
//! - nothing is ever copied back;
//! - a missing host directory starts the private directory empty;
//! - at most [`SEED_MAX_ENTRIES`] entries and [`SEED_MAX_BYTES`] bytes. A
//!   partial copy could drop a `deny` rule, so exceeding a cap fails the
//!   launch instead of truncating;
//! - files are private (`0600`, or `0700` for executable helpers), directories
//!   `0700` (Unix).

use std::path::{Component, Path};

use crate::engine::error::EngineError;

type FileTransform<'a> = dyn Fn(&Path, Vec<u8>) -> Result<Vec<u8>, EngineError> + 'a;

/// Most entries (files plus directories) one seed may copy.
pub const SEED_MAX_ENTRIES: usize = 5_000;
/// Most file bytes one seed may copy.
pub const SEED_MAX_BYTES: u64 = 32 * 1024 * 1024;

#[cfg(unix)]
const SKIPPED_NAMES: &[&str] = &["node_modules", ".git"];

/// Copy `<host_home>/<relative>` into `dest` (which must already exist).
pub fn seed_from_home(
    host_home: Option<&Path>,
    relative: &str,
    dest: &Path,
) -> Result<(), EngineError> {
    seed_with_data_home(
        host_home,
        None,
        relative,
        dest,
        SEED_MAX_ENTRIES,
        SEED_MAX_BYTES,
    )
}

#[cfg(all(test, unix))]
pub(crate) fn seed_with_caps(
    host_home: Option<&Path>,
    relative: &str,
    dest: &Path,
    max_entries: usize,
    max_bytes: u64,
) -> Result<(), EngineError> {
    seed_with_data_home(host_home, None, relative, dest, max_entries, max_bytes)
}

pub(crate) fn seed_with_data_home(
    host_home: Option<&Path>,
    data_home: Option<&Path>,
    relative: &str,
    dest: &Path,
    max_entries: usize,
    max_bytes: u64,
) -> Result<(), EngineError> {
    seed_selected_with_data_home(
        host_home,
        data_home,
        relative,
        dest,
        max_entries,
        max_bytes,
        &|_| true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn seed_selected_with_data_home(
    host_home: Option<&Path>,
    data_home: Option<&Path>,
    relative: &str,
    dest: &Path,
    max_entries: usize,
    max_bytes: u64,
    include: &dyn Fn(&Path) -> bool,
) -> Result<(), EngineError> {
    let rel = Path::new(relative);
    if relative.is_empty()
        || !rel
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || crate::data::config::agent_definition::is_deny_listed_host_dir(relative)
    {
        return Err(EngineError::Config(format!(
            "invalid session storage seed path: {relative}"
        )));
    }
    let Some(home) = host_home else {
        return Ok(());
    };
    let source = home.join(rel);
    // Validate the same real-location boundary as settings mounts, including
    // relocated protected aliases and the session's actual awman data home.
    if crate::engine::overlay::seed_overlaps_protected_root(&source, home, data_home) {
        return Err(EngineError::Config(format!(
            "unsafe session seed: {} overlaps a protected directory",
            source.display()
        )));
    }
    let source_dir = match open_seed_root(home, rel) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(EngineError::io(&source, e)),
    };
    #[cfg(unix)]
    {
        let mut budget = Budget {
            entries: 0,
            bytes: 0,
            max_entries,
            max_bytes,
            root: format!("~/{relative}"),
            trust: TreeTrust::HostOwned,
        };
        copy_selected_dir(
            source_dir,
            &source,
            dest,
            &mut budget,
            Path::new(""),
            include,
            &|_, bytes| Ok(bytes),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (source_dir, dest, max_entries, max_bytes, include);
        Err(EngineError::Config(
            "secure session config copying is unavailable on this platform".into(),
        ))
    }
}

#[cfg(unix)]
struct Budget {
    entries: usize,
    bytes: u64,
    max_entries: usize,
    max_bytes: u64,
    root: String,
    trust: TreeTrust,
}

/// Who can write the tree being copied (design.md "Host settings delivery").
#[cfg(unix)]
#[derive(Debug, Clone)]
enum TreeTrust {
    /// HOME seeds and profile imports: no container can write these trees.
    /// Entries must be owned by the host user; files are opened directly
    /// (nothing is created beside them) and rereads tolerate host rewrites.
    HostOwned,
    /// Profile run trees a container wrote. Ownership may be the guest's;
    /// non-Linux opens pin each inode in `staging`, an awman-owned sibling.
    GuestWritable { staging: std::path::PathBuf },
}

#[cfg(unix)]
impl Budget {
    /// Count one directory entry.
    fn take(&mut self, bytes: u64) -> Result<(), EngineError> {
        self.entries += 1;
        self.check(bytes)?;
        self.bytes = self.bytes.saturating_add(bytes);
        Ok(())
    }

    /// Refuse once the counted entries, plus `pending` more bytes, exceed a
    /// cap. A partial copy could drop a restrictive rule.
    fn check(&self, pending: u64) -> Result<(), EngineError> {
        if self.entries > self.max_entries {
            return Err(EngineError::Config(format!(
                "{} has more than {} entries; awman copies it into the session and refuses a \
                 partial copy. Remove unneeded files from it and retry",
                self.root, self.max_entries
            )));
        }
        if self.bytes.saturating_add(pending) > self.max_bytes {
            return Err(EngineError::Config(format!(
                "{} is larger than {} MiB; awman copies it into the session and refuses a \
                 partial copy. Remove unneeded files from it and retry",
                self.root,
                self.max_bytes / (1024 * 1024)
            )));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn open_seed_root(home: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
    use nix::fcntl::{openat, OFlag};
    use nix::sys::stat::Mode;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    // Canonicalize HOME only. Never canonicalize/follow a seed component.
    let home = std::fs::canonicalize(home)?;
    let mut dir = crate::data::fs::safe_tree::platform::context_root(&home, false)?;
    for part in relative.components() {
        dir = openat(&dir, Path::new(part.as_os_str()), flags, Mode::empty())?;
    }
    Ok(std::fs::File::from(dir))
}

#[cfg(not(unix))]
fn open_seed_root(home: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
    std::fs::symlink_metadata(home.join(relative))?;
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "secure session config copying is unavailable on this platform",
    ))
}

#[cfg(all(test, unix))]
fn copy_dir(
    dir: std::fs::File,
    source: &Path,
    dest: &Path,
    budget: &mut Budget,
) -> Result<(), EngineError> {
    copy_selected_dir(
        dir,
        source,
        dest,
        budget,
        Path::new(""),
        &|_| true,
        &|_, bytes| Ok(bytes),
    )
}

/// Profile import and HOME seeding: a host-owned source tree. Selection runs
/// before opening an excluded entry (credential sockets too).
#[cfg(unix)]
pub fn copy_profile_tree(
    source: &Path,
    dest: &Path,
    include: &dyn Fn(&Path) -> bool,
    transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    // A trusted base: resolve system aliases before the no-follow walk.
    let source = std::fs::canonicalize(source).map_err(|e| EngineError::io(source, e))?;
    copy_tree(&source, dest, include, transform, TreeTrust::HostOwned)
}

/// Profile run-tree export: the container wrote this tree, so it may be owned
/// by the guest user. It keeps no-follow traversal, regular-file checks,
/// descriptor pinning and the same byte and entry limits.
#[cfg(unix)]
pub fn copy_run_tree(
    source: &Path,
    dest: &Path,
    include: &dyn Fn(&Path) -> bool,
    transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    let staging = source.parent().unwrap_or(source).to_path_buf();
    copy_tree(
        source,
        dest,
        include,
        transform,
        TreeTrust::GuestWritable { staging },
    )
}

#[cfg(unix)]
fn copy_tree(
    source: &Path,
    dest: &Path,
    include: &dyn Fn(&Path) -> bool,
    transform: &FileTransform<'_>,
    trust: TreeTrust,
) -> Result<(), EngineError> {
    let dir = crate::data::fs::safe_tree::platform::context_root(source, false)
        .map(std::fs::File::from)
        .map_err(|e| EngineError::io(source, e))?;
    let mut budget = Budget {
        entries: 0,
        bytes: 0,
        max_entries: 50_000,
        max_bytes: 2 * 1024 * 1024 * 1024,
        root: "profile state".into(),
        trust,
    };
    copy_selected_dir(
        dir,
        source,
        dest,
        &mut budget,
        Path::new(""),
        include,
        transform,
    )
}
#[cfg(not(unix))]
pub fn copy_profile_tree(
    _source: &Path,
    _dest: &Path,
    _include: &dyn Fn(&Path) -> bool,
    _transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    Err(EngineError::Config(
        "secure profile copying unavailable on this platform".into(),
    ))
}
#[cfg(not(unix))]
pub fn copy_run_tree(
    _source: &Path,
    _dest: &Path,
    _include: &dyn Fn(&Path) -> bool,
    _transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    Err(EngineError::Config(
        "secure profile copying unavailable on this platform".into(),
    ))
}

#[cfg(unix)]
fn copy_selected_dir(
    dir: std::fs::File,
    source: &Path,
    dest: &Path,
    budget: &mut Budget,
    relative: &Path,
    include: &dyn Fn(&Path) -> bool,
    transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    use nix::fcntl::{openat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, Mode, SFlag};
    use std::os::unix::ffi::OsStrExt;
    let listing = nix::dir::Dir::from_fd(
        nix::unistd::dup(&dir).map_err(|e| EngineError::io(source, e.into()))?,
    )
    .map_err(|e| EngineError::io(source, e.into()))?;
    for entry in listing {
        let entry = entry.map_err(|e| EngineError::io(source, e.into()))?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." || SKIPPED_NAMES.iter().any(|skip| name == *skip) {
            continue;
        }
        let rel = relative.join(name);
        if !include(&rel) {
            continue;
        }
        let from = source.join(name);
        let to = dest.join(name);
        let stat = fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| EngineError::io(&from, e.into()))?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFREG {
            let file = read_stable_file(&dir, name, &from, budget)?;
            budget.bytes = budget.bytes.saturating_add(file.bytes.len() as u64);
            let bytes = transform(&rel, file.bytes)?;
            copy_private_file(&mut bytes.as_slice(), &to, file.executable)?;
            continue;
        }
        if kind != SFlag::S_IFDIR {
            return Err(unsafe_entry(&from, "a symlink or special file"));
        }
        // Open relative to the held directory, then inspect the opened inode.
        // A swap to a symlink fails, including between enumeration and open.
        let input = std::fs::File::from(
            openat(
                &dir,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| EngineError::io(&from, e.into()))?,
        );
        let meta = input.metadata().map_err(|e| EngineError::io(&from, e))?;
        check_identity(&meta, &stat, &from, budget)?;
        budget.take(0)?;
        create_private_dir(&to)?;
        copy_selected_dir(input, &from, &to, budget, &rel, include, transform)?;
    }
    Ok(())
}

#[cfg(unix)]
struct StableFile {
    bytes: Vec<u8>,
    executable: bool,
}

/// Read one selected regular file as a stable, singly linked snapshot. A
/// host-owned file that changed while it was read (host agents rewrite their
/// config, often by atomic rename) is reread a bounded number of times; a
/// guest-writable one is refused on the first change.
#[cfg(unix)]
fn read_stable_file(
    dir: &std::fs::File,
    name: &std::ffi::OsStr,
    from: &Path,
    budget: &mut Budget,
) -> Result<StableFile, EngineError> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{fstatat, SFlag};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let attempts = match budget.trust {
        TreeTrust::HostOwned => crate::data::fs::safe_tree::HOST_READ_ATTEMPTS,
        TreeTrust::GuestWritable { .. } => 1,
    };
    for _ in 0..attempts {
        let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| EngineError::io(from, e.into()))?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(unsafe_entry(from, "a symlink or special file"));
        }
        let opened = match &budget.trust {
            TreeTrust::HostOwned => {
                crate::data::fs::safe_tree::platform::open_host_file_at(dir, name)
            }
            TreeTrust::GuestWritable { staging } => {
                crate::data::fs::safe_tree::platform::open_file_at(dir, name, staging)
            }
        };
        let mut input = match opened {
            Ok(input) => input,
            // Replaced between stat and open: reread the new inode.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(EngineError::io(from, e)),
        };
        let meta = input.metadata().map_err(|e| EngineError::io(from, e))?;
        if check_identity(&meta, &stat, from, budget).is_err() {
            continue;
        }
        if meta.nlink() != 1 {
            return Err(unsafe_entry(from, "a hard link"));
        }
        if meta.len() > 512 * 1024 * 1024 {
            return Err(EngineError::Config(format!(
                "{} exceeds 512 MiB; awman refuses to copy it into the session",
                from.display()
            )));
        }
        budget.entries += 1;
        budget.check(meta.len())?;
        // Bound the actual read too, even if a file grows after metadata.
        let remaining = budget.max_bytes.saturating_sub(budget.bytes);
        let mut bytes = Vec::new();
        input
            .by_ref()
            .take(remaining + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| EngineError::io(from, e))?;
        let after = input.metadata().map_err(|e| EngineError::io(from, e))?;
        let stable = bytes.len() as u64 == meta.len()
            && after.len() == meta.len()
            && after.nlink() == 1
            && after.mtime() == meta.mtime()
            && after.mtime_nsec() == meta.mtime_nsec()
            && after.ctime() == meta.ctime()
            && after.ctime_nsec() == meta.ctime_nsec();
        if !stable {
            budget.entries -= 1;
            continue;
        }
        return Ok(StableFile {
            bytes,
            executable: meta.mode() & 0o111 != 0,
        });
    }
    Err(EngineError::Config(format!(
        "settings file kept changing while awman copied it: {}. Retry once the \
         program writing it is idle",
        from.display()
    )))
}

/// The opened inode is the one enumerated, and a host-owned tree belongs to
/// the host user.
#[cfg(unix)]
fn check_identity(
    meta: &std::fs::Metadata,
    stat: &nix::sys::stat::FileStat,
    from: &Path,
    budget: &Budget,
) -> Result<(), EngineError> {
    use std::os::unix::fs::MetadataExt;
    // libc's device/inode integer widths differ across Unix hosts.
    #[allow(clippy::unnecessary_cast)]
    let same_identity = meta.ino() == stat.st_ino as u64 && meta.dev() == stat.st_dev as u64;
    if !same_identity {
        return Err(EngineError::Config(format!(
            "settings entry changed: {}",
            from.display()
        )));
    }
    let host_owned = matches!(budget.trust, TreeTrust::HostOwned);
    if foreign_profile_owner(meta.uid(), nix::unistd::geteuid().as_raw(), host_owned) {
        return Err(EngineError::Config(format!(
            "{} is not owned by the current user; awman refuses to copy it",
            from.display()
        )));
    }
    Ok(())
}

/// A selected entry the security contract refuses (security.md "Host
/// settings delivery"), named with what the person can do about it.
#[cfg(unix)]
fn unsafe_entry(path: &Path, what: &str) -> EngineError {
    EngineError::Config(format!(
        "{} is {what}. awman copies agent settings privately and never follows or \
         copies links, special files or hard links. Replace it with a regular file \
         (for example, copy the link target in place) or remove it, then retry",
        path.display()
    ))
}

#[cfg(unix)]
fn foreign_profile_owner(file_uid: u32, host_uid: u32, require_owner: bool) -> bool {
    require_owner && file_uid != host_uid
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), EngineError> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| EngineError::io(path, e))
}

#[cfg(unix)]
fn copy_private_file(
    input: &mut impl std::io::Read,
    to: &Path,
    executable: bool,
) -> Result<u64, EngineError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o700 } else { 0o600 });
    }
    let mut output = options.open(to).map_err(|e| EngineError::io(to, e))?;
    std::io::copy(input, &mut output).map_err(|e| EngineError::io(to, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh private directory inside a per-test sandbox (never the
    /// developer HOME). The sandbox is returned so it outlives the path.
    struct Dir(
        #[allow(dead_code)] awman_test_support::TestSandbox,
        std::path::PathBuf,
    );
    impl Dir {
        fn path(&self) -> &Path {
            &self.1
        }
    }
    fn tempdir() -> Dir {
        let sandbox = awman_test_support::TestSandbox::new();
        let path = sandbox.tmp().join("dir");
        std::fs::create_dir_all(&path).unwrap();
        Dir(sandbox, path)
    }

    /// A HOME whose parent the user cannot write (macOS `/Users` is root
    /// 755) reached through a symlinked ancestor (macOS `/var`, Fedora
    /// `/home`). Restores write access on drop so the sandbox can clean up.
    #[cfg(unix)]
    struct LockedHome {
        _dir: Dir,
        locked: std::path::PathBuf,
        alias_home: std::path::PathBuf,
    }
    #[cfg(unix)]
    impl LockedHome {
        fn new(populate: impl FnOnce(&Path)) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempdir();
            let locked = dir.path().join("locked");
            let home = locked.join("home");
            std::fs::create_dir_all(&home).unwrap();
            populate(&home);
            std::os::unix::fs::symlink(&locked, dir.path().join("alias")).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
            let alias_home = dir.path().join("alias/home");
            Self {
                _dir: dir,
                locked,
                alias_home,
            }
        }
        fn entries(&self) -> Vec<std::ffi::OsString> {
            let mut names: Vec<_> = std::fs::read_dir(self.locked.join("home"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        }
    }
    #[cfg(unix)]
    impl Drop for LockedHome {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_seeds_read_a_home_with_an_unwritable_parent_through_an_alias() {
        let home = LockedHome::new(|home| {
            std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
            std::fs::write(home.join(".config/opencode/opencode.json"), "{}").unwrap();
            std::fs::write(home.join(".claude.json"), "{\"a\":1}").unwrap();
        });
        let before = home.entries();
        let dest = tempdir();
        seed_from_home(Some(&home.alias_home), ".config/opencode", dest.path()).unwrap();
        assert_eq!(
            std::fs::read(dest.path().join("opencode.json")).unwrap(),
            b"{}"
        );

        // Profile seeding copies from HOME itself, whose parent is locked.
        let tree = tempdir();
        std::fs::create_dir(tree.path().join("tree")).unwrap();
        copy_profile_tree(
            &home.alias_home,
            &tree.path().join("tree"),
            &|p| p == Path::new(".claude.json"),
            &|_, bytes| Ok(bytes),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(tree.path().join("tree/.claude.json")).unwrap(),
            b"{\"a\":1}"
        );

        // A single host file (Claude's global config) is read the same way.
        assert_eq!(
            crate::data::fs::skill_dirs::read_skill_file(&home.alias_home, ".claude.json").unwrap(),
            b"{\"a\":1}"
        );
        // Reading creates nothing beside or inside the host tree.
        assert_eq!(home.entries(), before);
    }

    #[cfg(unix)]
    #[test]
    fn refusals_name_the_entry_and_the_remedy() {
        let home = tempdir();
        let other = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(other.path().join("opencode.json"), "{}").unwrap();
        std::os::unix::fs::symlink(
            other.path().join("opencode.json"),
            cfg.join("opencode.json"),
        )
        .unwrap();
        let dest = tempdir();
        let err = seed_from_home(Some(home.path()), ".config/opencode", dest.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("opencode.json") && err.contains("regular file"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_tree_export_does_not_require_host_uid_ownership() {
        assert!(foreign_profile_owner(2000, 1000, true));
        assert!(!foreign_profile_owner(2000, 1000, false));
    }

    #[cfg(unix)]
    #[test]
    fn copies_regular_files_and_skips_heavy_dirs() {
        let home = tempdir();
        let dest = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(cfg.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(cfg.join(".git")).unwrap();
        std::fs::create_dir_all(cfg.join("agent")).unwrap();
        std::fs::write(cfg.join("opencode.json"), "{\"permission\":{}}").unwrap();
        std::fs::write(cfg.join("agent/review.md"), "review").unwrap();
        std::fs::write(cfg.join("node_modules/pkg/index.js"), "x").unwrap();

        seed_from_home(Some(home.path()), ".config/opencode", dest.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.path().join("opencode.json")).unwrap(),
            "{\"permission\":{}}"
        );
        assert!(dest.path().join("agent/review.md").is_file());
        assert!(!dest.path().join("node_modules").exists());
        assert!(!dest.path().join(".git").exists());
        assert!(std::fs::symlink_metadata(dest.path().join("linked")).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dest.path().join("opencode.json")), 0o600);
            assert_eq!(mode(&dest.path().join("agent")), 0o700);
        }
        // Writes into the copy never reach the host.
        std::fs::write(dest.path().join("opencode.json"), "changed").unwrap();
        assert_eq!(
            std::fs::read_to_string(cfg.join("opencode.json")).unwrap(),
            "{\"permission\":{}}"
        );
    }

    #[test]
    fn missing_host_directory_or_home_starts_empty() {
        let home = tempdir();
        let dest = tempdir();
        seed_from_home(Some(home.path()), ".config/opencode", dest.path()).unwrap();
        seed_from_home(None, ".config/opencode", dest.path()).unwrap();
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_seed_root_is_not_followed() {
        let home = tempdir();
        let elsewhere = tempdir();
        std::fs::write(elsewhere.path().join("secret"), "x").unwrap();
        std::fs::create_dir_all(home.path().join(".config")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(".config/opencode")).unwrap();
        let dest = tempdir();
        assert!(seed_from_home(Some(home.path()), ".config/opencode", dest.path()).is_err());
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn exceeding_a_cap_fails_closed_naming_the_directory() {
        let home = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(&cfg).unwrap();
        for i in 0..4 {
            std::fs::write(cfg.join(format!("f{i}")), "0123456789").unwrap();
        }
        let dest = tempdir();
        let err = seed_with_caps(
            Some(home.path()),
            ".config/opencode",
            dest.path(),
            3,
            1 << 20,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("~/.config/opencode") && err.contains("3 entries"),
            "{err}"
        );
        let dest = tempdir();
        let err = seed_with_caps(Some(home.path()), ".config/opencode", dest.path(), 100, 25)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("~/.config/opencode") && err.contains("MiB"),
            "{err}"
        );
    }

    #[test]
    fn deny_listed_or_escaping_paths_are_refused() {
        let home = tempdir();
        let dest = tempdir();
        for bad in [".ssh", "../x", "/etc", "", ".config/gh"] {
            assert!(
                seed_from_home(Some(home.path()), bad, dest.path()).is_err(),
                "{bad}"
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn protected_aliases_and_intermediate_links_are_refused() {
        use std::os::unix::fs::symlink;
        for outside in [false, true] {
            let home = tempdir();
            let other = tempdir();
            let root = if outside {
                other.path().to_path_buf()
            } else {
                home.path().join(".ssh")
            };
            std::fs::create_dir_all(root.join("opencode")).unwrap();
            std::fs::write(root.join("opencode/private-key"), "canary").unwrap();
            symlink(&root, home.path().join(".config")).unwrap();
            let dest = tempdir();
            assert!(seed_from_home(Some(home.path()), ".config/opencode", dest.path()).is_err());
            assert!(!dest.path().join("private-key").exists());
        }
        let home = tempdir();
        std::fs::create_dir_all(home.path().join(".config/opencode")).unwrap();
        symlink(
            home.path().join(".config/opencode"),
            home.path().join(".awman"),
        )
        .unwrap();
        let dest = tempdir();
        assert!(seed_from_home(Some(home.path()), ".config/opencode", dest.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn linked_policy_file_or_subdirectory_fails_closed() {
        for name in ["opencode.json", "policies"] {
            let home = tempdir();
            let other = tempdir();
            let cfg = home.path().join(".config/opencode");
            std::fs::create_dir_all(&cfg).unwrap();
            std::os::unix::fs::symlink(other.path(), cfg.join(name)).unwrap();
            let dest = tempdir();
            assert!(seed_from_home(Some(home.path()), ".config/opencode", dest.path()).is_err());
        }
    }

    #[test]
    fn actual_data_home_is_never_copied() {
        let home = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(&cfg).unwrap();
        let dest = tempdir();
        assert!(seed_with_data_home(
            Some(home.path()),
            Some(&cfg),
            ".config/opencode",
            dest.path(),
            100,
            1000
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn replacement_link_after_directory_open_is_refused() {
        let home = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("policy"), "old").unwrap();
        let pinned = open_seed_root(home.path(), Path::new(".config/opencode")).unwrap();
        std::fs::remove_file(cfg.join("policy")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", cfg.join("policy")).unwrap();
        let dest = tempdir();
        let mut budget = Budget {
            entries: 0,
            bytes: 0,
            max_entries: 100,
            max_bytes: 1000,
            root: "fixture".into(),
            trust: TreeTrust::HostOwned,
        };
        assert!(copy_dir(pinned, &cfg, dest.path(), &mut budget).is_err());
        assert!(!dest.path().join("policy").exists());
    }
}
