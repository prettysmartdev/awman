//! One-way seeding of private agent settings from host-owned trees.
//!
//! Session storage (opencode-v2's private `~/.config/opencode`), settings
//! overlays and profile imports receive a private, per-execution copy of the
//! selected host entries, so the container never writes the files host agents
//! read. Rules (design.md "Host settings delivery"):
//!
//! - the source is a [`TrustedBase`]: resolved once where it is produced;
//!   every component below it is opened with no-follow and never followed;
//! - regular files and directories only; unsafe entries fail the launch with
//!   the entry, the reason and the fix; `node_modules` and `.git` are excluded;
//! - files are read as stable, singly linked snapshots
//!   ([`safe_tree::read_stable_at`]);
//! - nothing is ever copied back;
//! - a missing host directory starts the private directory empty;
//! - the immutable launch policy caps entries and bytes per root. A
//!   partial copy could drop a `deny` rule, so exceeding a cap fails the
//!   launch instead of truncating;
//! - files are private (`0600`, or `0700` for executable helpers), directories
//!   `0700` (Unix).

use crate::data::config::host_settings::HostCopyPolicy;
#[cfg(unix)]
use crate::data::host_settings_report::{BudgetDimension, HostSettingsBudgetExceeded};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::data::fs::path_guard::TrustedBase;
#[cfg(unix)]
use crate::data::fs::safe_tree::{self, TreeTrust};
use crate::engine::error::EngineError;

type FileTransform<'a> = dyn Fn(&Path, Vec<u8>) -> Result<Vec<u8>, EngineError> + 'a;

#[derive(Clone, Copy)]
pub(crate) struct SeedLimits<'a> {
    pub policy: &'a HostCopyPolicy,
    pub root: &'a str,
}

/// Most bytes one file of a profile tree may hold.
#[cfg(unix)]
const PROFILE_FILE_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// An ancestor opened only to reach a selection must be a directory, not
/// an additional file whose contents may be copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    Skip,
    Directory,
    /// Include a file, or a directory only when retained descendants remain.
    Prune,
    Include,
    /// An exact selected leaf that must be a regular file. A directory or
    /// other entry at this name is refused before traversal, so the name can
    /// never select an unexpected subtree.
    File,
    /// Require a regular file with a tighter format-specific input limit.
    BoundedFile(u64),
    /// Copy a regular file through the stable streaming reader.
    StreamFile,
}

/// Copy the selected entries of `<home>/<relative>` into `dest` (which must
/// already exist). With `None`, validate through the same reader without
/// writing a copy. Returns whether the host directory existed: a missing one
/// (or no HOME) leaves `dest` empty.
pub(crate) fn seed_selected(
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
    dest: Option<&Path>,
    limits: &SeedLimits<'_>,
    include: &dyn Fn(&Path) -> Selection,
    cancelled: &AtomicBool,
) -> Result<bool, EngineError> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(EngineError::HostSettingsCopyCancelled);
    }
    #[cfg(unix)]
    {
        let Some((source_dir, source)) = open_seed_source(home, data_home, relative)? else {
            return Ok(false);
        };
        let mut budget = Budget {
            entries: 0,
            bytes: 0,
            max_entries: limits.policy.max_entries().value,
            max_bytes: limits.policy.max_bytes().value,
            max_file_bytes: limits.policy.max_bytes().value,
            root: format!("~/{relative}"),
            trust: TreeTrust::HostOwned,
            host: Some(*limits),
            cancelled,
        };
        copy_selected_dir(
            &source_dir,
            &source,
            dest,
            &mut budget,
            Path::new(""),
            include,
            None,
        )?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = (dest, limits.policy, limits.root, include);
        if seed_source_exists(home, data_home, relative)? {
            return Err(EngineError::Config(
                "secure session config copying is unavailable on this platform".into(),
            ));
        }
        Ok(false)
    }
}

/// The validated `~/<relative>` a seed may copy from: a selectable path that
/// overlaps no protected directory. `None` when there is no HOME.
fn seed_source(
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
) -> Result<Option<std::path::PathBuf>, EngineError> {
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
    let Some(home) = home else {
        return Ok(None);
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
    Ok(Some(source))
}

/// Open the validated seed source with no-follow beneath HOME's trusted
/// base. `None` when there is no HOME or the directory does not exist.
#[cfg(unix)]
pub(crate) fn open_seed_source(
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
) -> Result<Option<(std::os::fd::OwnedFd, std::path::PathBuf)>, EngineError> {
    let (Some(home), Some(source)) = (home, seed_source(home, data_home, relative)?) else {
        return Ok(None);
    };
    match safe_tree::platform::open_host_dir(home, Path::new(relative)) {
        Ok(dir) => Ok(Some((dir, source))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            Err(refused(&source, safe_tree::StableReadError::LinkOrSpecial))
        }
        Err(e) => Err(EngineError::io(&source, e)),
    }
}

#[cfg(not(unix))]
pub(crate) fn seed_source_exists(
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
) -> Result<bool, EngineError> {
    let Some(source) = seed_source(home, data_home, relative)? else {
        return Ok(false);
    };
    match std::fs::symlink_metadata(&source) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(EngineError::io(&source, e)),
    }
}

#[cfg(unix)]
struct Budget<'a> {
    entries: u64,
    bytes: u64,
    max_entries: u64,
    max_bytes: u64,
    max_file_bytes: u64,
    root: String,
    trust: TreeTrust,
    host: Option<SeedLimits<'a>>,
    cancelled: &'a AtomicBool,
}

#[cfg(unix)]
impl Budget<'_> {
    /// Count one entry, refusing once a cap is exceeded. A partial copy could
    /// drop a restrictive rule.
    fn take_entry(&mut self, path: &Path, relative: &Path) -> Result<(), EngineError> {
        let next = self.entries.checked_add(1);
        self.entries = next.unwrap_or(u64::MAX);
        if next.is_none() || self.entries > self.max_entries {
            if self.host.is_some() {
                return Err(self.exceeded(BudgetDimension::Entries, relative, self.bytes));
            }
            return Err(EngineError::Config(format!(
                "{} has more than {} entries; awman copies it into the session and refuses a \
                 partial copy. Remove unneeded files from it and retry (at {})",
                self.root,
                self.max_entries,
                path.display()
            )));
        }
        Ok(())
    }

    fn over_bytes(&self, path: &Path, relative: &Path, size: u64) -> EngineError {
        if self.host.is_some() {
            return self.exceeded(
                BudgetDimension::Bytes,
                relative,
                self.bytes.saturating_add(size),
            );
        }
        EngineError::Config(format!(
            "{} is larger than {} MiB; awman copies it into the session and refuses a \
             partial copy. Remove unneeded files from it and retry (at {})",
            self.root,
            self.max_bytes / (1024 * 1024),
            path.display()
        ))
    }

    fn exceeded(
        &self,
        dimension: BudgetDimension,
        relative: &Path,
        observed_bytes: u64,
    ) -> EngineError {
        let host = self.host.expect("host budget context");
        let limit = match dimension {
            BudgetDimension::Bytes => host.policy.max_bytes(),
            BudgetDimension::Entries => host.policy.max_entries(),
        };
        EngineError::HostSettingsBudget(Box::new(HostSettingsBudgetExceeded {
            agent: host.policy.agent().into(),
            root: host.root.into(),
            dimension,
            limit: limit.value,
            limit_key: limit.key.clone(),
            limit_source: limit.source,
            observed_bytes,
            observed_entries: self.entries,
            observations_complete: false,
            crossing_path: Path::new(host.root)
                .join(relative)
                .to_string_lossy()
                .into_owned(),
            policy: host.policy.clone(),
        }))
    }

    /// The most bytes the next file may hold.
    fn file_limit(&self) -> u64 {
        self.max_bytes
            .saturating_sub(self.bytes)
            .min(self.max_file_bytes)
    }
}

/// Profile import and HOME seeding: a host-owned source tree beneath a
/// trusted base. Selection runs before opening an excluded entry (credential
/// sockets too).
#[cfg(unix)]
pub(crate) fn copy_profile_tree(
    source: &TrustedBase,
    dest: &Path,
    include: &dyn Fn(&Path) -> Selection,
    transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    copy_tree(source, dest, include, transform, TreeTrust::HostOwned)
}

/// Profile run-tree export: the container wrote this tree, so it may be owned
/// by the guest user. It keeps no-follow traversal, regular-file checks,
/// descriptor pinning (in the awman-owned `runs` directory above it) and the
/// same byte and entry limits.
#[cfg(unix)]
pub(crate) fn copy_run_tree(
    source: &Path,
    dest: &Path,
    include: &dyn Fn(&Path) -> Selection,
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
    include: &dyn Fn(&Path) -> Selection,
    transform: &FileTransform<'_>,
    trust: TreeTrust,
) -> Result<(), EngineError> {
    let dir =
        safe_tree::platform::context_root(source, false).map_err(|e| EngineError::io(source, e))?;
    let mut budget = Budget {
        entries: 0,
        bytes: 0,
        max_entries: 50_000,
        max_bytes: 2 * 1024 * 1024 * 1024,
        max_file_bytes: PROFILE_FILE_MAX_BYTES,
        root: "profile state".into(),
        trust,
        host: None,
        cancelled: &AtomicBool::new(false),
    };
    copy_selected_dir(
        &dir,
        source,
        Some(dest),
        &mut budget,
        Path::new(""),
        include,
        Some(transform),
    )
    .map(|_| ())
}
#[cfg(not(unix))]
pub(crate) fn copy_profile_tree(
    _source: &TrustedBase,
    _dest: &Path,
    _include: &dyn Fn(&Path) -> Selection,
    _transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    Err(EngineError::Config(
        "secure profile copying unavailable on this platform".into(),
    ))
}
#[cfg(not(unix))]
pub(crate) fn copy_run_tree(
    _source: &Path,
    _dest: &Path,
    _include: &dyn Fn(&Path) -> Selection,
    _transform: &FileTransform<'_>,
) -> Result<(), EngineError> {
    Err(EngineError::Config(
        "secure profile copying unavailable on this platform".into(),
    ))
}

#[cfg(unix)]
fn copy_selected_dir(
    dir: &std::os::fd::OwnedFd,
    source: &Path,
    dest: Option<&Path>,
    budget: &mut Budget<'_>,
    relative: &Path,
    include: &dyn Fn(&Path) -> Selection,
    transform: Option<&FileTransform<'_>>,
) -> Result<bool, EngineError> {
    use nix::fcntl::{openat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, Mode, SFlag};
    use safe_tree::StableReadError;
    use std::os::unix::ffi::OsStrExt;
    if budget.cancelled.load(Ordering::Relaxed) {
        return Err(EngineError::HostSettingsCopyCancelled);
    }
    let listing = nix::dir::Dir::from_fd(
        nix::unistd::dup(dir).map_err(|e| EngineError::io(source, e.into()))?,
    )
    .map_err(|e| EngineError::io(source, e.into()))?;
    let mut retained = false;
    for entry in listing {
        if budget.cancelled.load(Ordering::Relaxed) {
            return Err(EngineError::HostSettingsCopyCancelled);
        }
        let entry = entry.map_err(|e| EngineError::io(source, e.into()))?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." || safe_tree::host_copy_skips(name) {
            continue;
        }
        let rel = relative.join(name);
        let selection = include(&rel);
        if selection == Selection::Skip {
            continue;
        }
        let from = source.join(name);
        if budget.host.is_some() && rel.components().count() > 256 {
            return Err(refused(
                &from,
                StableReadError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "settings tree exceeds the traversal depth of 256",
                )),
            ));
        }
        let to = dest.map(|dest| dest.join(name));
        let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| EngineError::io(&from, e.into()))?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFREG {
            if selection == Selection::Directory {
                return Err(EngineError::Config(if budget.host.is_some() {
                    format!(
                        "{} must be a directory to reach the selected settings path; remove the file or correct settings.host_paths and retry",
                        from.display()
                    )
                } else {
                    format!(
                        "{} must be a directory to reach selected profile state; remove the file and retry",
                        rel.display()
                    )
                }));
            }
            budget.take_entry(&from, &rel)?;
            let limit = match selection {
                Selection::BoundedFile(limit) => budget.file_limit().min(limit),
                _ => budget.file_limit(),
            };
            if transform.is_none() || selection == Selection::StreamFile {
                let copied = match &to {
                    Some(to) => safe_tree::copy_stable_at(
                        dir,
                        name,
                        &budget.trust,
                        limit,
                        to,
                        budget.cancelled,
                    ),
                    None => safe_tree::check_stable_at(
                        dir,
                        name,
                        &budget.trust,
                        limit,
                        budget.cancelled,
                    ),
                };
                let copied = match copied {
                    Ok(copied) => copied,
                    Err(safe_tree::StableCopyError::Source(StableReadError::TooLarge(size)))
                        if budget
                            .bytes
                            .checked_add(size)
                            .is_none_or(|bytes| bytes > budget.max_bytes) =>
                    {
                        return Err(budget.over_bytes(&from, &rel, size))
                    }
                    Err(safe_tree::StableCopyError::Source(reason)) => {
                        return Err(refused(&from, reason))
                    }
                    Err(safe_tree::StableCopyError::Write(error)) => {
                        return Err(EngineError::io(to.as_deref().unwrap_or(&from), error))
                    }
                    Err(safe_tree::StableCopyError::Cancelled) => {
                        return Err(EngineError::HostSettingsCopyCancelled)
                    }
                };
                // The primitive sets the private mode, including executable helpers.
                debug_assert!(copied.mode != 0);
                budget.bytes = budget
                    .bytes
                    .checked_add(copied.bytes)
                    .filter(|bytes| *bytes <= budget.max_bytes)
                    .ok_or_else(|| budget.over_bytes(&from, &rel, copied.bytes))?;
                retained = true;
                continue;
            }
            let file = match safe_tree::read_stable_at(dir, name, &budget.trust, limit) {
                Ok(file) => file,
                Err(StableReadError::TooLarge(size))
                    if budget
                        .bytes
                        .checked_add(size)
                        .is_none_or(|bytes| bytes > budget.max_bytes) =>
                {
                    return Err(budget.over_bytes(&from, &rel, size))
                }
                Err(e) => return Err(refused(&from, e)),
            };
            budget.bytes = budget
                .bytes
                .checked_add(file.bytes.len() as u64)
                .filter(|bytes| *bytes <= budget.max_bytes)
                .ok_or_else(|| budget.over_bytes(&from, &rel, file.bytes.len() as u64))?;
            if let Some(to) = &to {
                let bytes = transform.expect("buffered transform")(&rel, file.bytes)?;
                copy_private_file(&mut bytes.as_slice(), to, file.mode & 0o111 != 0)?;
            }
            retained = true;
            continue;
        }
        if kind != SFlag::S_IFDIR {
            return Err(refused(&from, StableReadError::LinkOrSpecial));
        }
        if matches!(
            selection,
            Selection::File | Selection::BoundedFile(_) | Selection::StreamFile
        ) {
            // Refused before opening, so no descendant is ever read.
            return Err(EngineError::Config(format!(
                "{} must be a regular file, not a directory; remove the directory and retry",
                if budget.host.is_some() {
                    from.display().to_string()
                } else {
                    rel.display().to_string()
                }
            )));
        }
        // Open relative to the held directory, then inspect the opened inode.
        // A swap to a symlink fails, including between enumeration and open.
        let input = match openat(
            dir,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(input) => input,
            Err(nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) => {
                return Err(refused(&from, StableReadError::Changed))
            }
            Err(e) => return Err(EngineError::io(&from, e.into())),
        };
        check_dir(&input, &stat, &from, &budget.trust)?;
        if let Some(to) = &to {
            create_private_dir(to)?;
        }
        let children = copy_selected_dir(
            &input,
            &from,
            to.as_deref(),
            budget,
            &rel,
            include,
            transform,
        )?;
        if !children && matches!(selection, Selection::Directory | Selection::Prune) {
            if let Some(to) = &to {
                std::fs::remove_dir(to).map_err(|e| EngineError::io(to, e))?;
            }
            continue;
        }
        budget.take_entry(&from, &rel)?;
        retained = true;
    }
    Ok(retained)
}

/// The opened directory is the one enumerated, and a host-owned tree belongs
/// to the host user.
#[cfg(unix)]
fn check_dir(
    input: &std::os::fd::OwnedFd,
    stat: &nix::sys::stat::FileStat,
    from: &Path,
    trust: &TreeTrust,
) -> Result<(), EngineError> {
    let meta = nix::sys::stat::fstat(input).map_err(|e| EngineError::io(from, e.into()))?;
    if meta.st_ino != stat.st_ino || meta.st_dev != stat.st_dev {
        return Err(refused(from, safe_tree::StableReadError::Changed));
    }
    if matches!(trust, TreeTrust::HostOwned) && meta.st_uid != nix::unistd::geteuid().as_raw() {
        return Err(refused(from, safe_tree::StableReadError::ForeignOwner));
    }
    Ok(())
}

/// A selected entry the security contract refuses (security.md "Host
/// settings delivery"), named with the reason and what the person can do.
#[cfg(unix)]
fn refused(path: &Path, reason: safe_tree::StableReadError) -> EngineError {
    EngineError::HostEntryRefused {
        path: path.to_path_buf(),
        reason,
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| EngineError::io(path, e))
}

#[cfg(unix)]
fn copy_private_file(
    input: &mut impl std::io::Read,
    to: &Path,
    executable: bool,
) -> Result<u64, EngineError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if executable { 0o700 } else { 0o600 })
        .open(to)
        .map_err(|e| EngineError::io(to, e))?;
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

    /// Seed `relative` from `home` (resolved as a trusted base, as the
    /// environment produces it) with every entry selected.
    fn seed(home: &Path, relative: &str, dest: &Path) -> Result<bool, EngineError> {
        let policy = HostCopyPolicy::builtin_default("fixture");
        seed_selected(
            Some(&TrustedBase::resolve(home)),
            None,
            relative,
            Some(dest),
            &SeedLimits {
                policy: &policy,
                root: relative,
            },
            &|_| Selection::Include,
            &AtomicBool::new(false),
        )
    }

    #[cfg(unix)]
    fn seed_capped(
        home: &Path,
        relative: &str,
        dest: &Path,
        max_entries: usize,
        max_bytes: u64,
    ) -> Result<bool, EngineError> {
        let policy = HostCopyPolicy::with_limits("fixture", max_bytes, max_entries as u64, vec![]);
        seed_selected(
            Some(&TrustedBase::resolve(home)),
            None,
            relative,
            Some(dest),
            &SeedLimits {
                policy: &policy,
                root: relative,
            },
            &|_| Selection::Include,
            &AtomicBool::new(false),
        )
    }

    #[cfg(unix)]
    #[test]
    fn exact_default_byte_boundary_and_one_byte_over_are_typed() {
        let home = tempdir();
        let root = home.path().join(".future");
        std::fs::create_dir(&root).unwrap();
        let file = std::fs::File::create(root.join("large")).unwrap();
        let policy = HostCopyPolicy::builtin_default("future");
        assert_eq!(policy.max_bytes().value, 134_217_728);
        let limits = SeedLimits {
            policy: &policy,
            root: ".future",
        };
        file.set_len(policy.max_bytes().value).unwrap();
        assert!(seed_selected(
            Some(&TrustedBase::resolve(home.path())),
            None,
            ".future",
            None,
            &limits,
            &|_| Selection::Include,
            &AtomicBool::new(false)
        )
        .unwrap());
        file.set_len(policy.max_bytes().value + 1).unwrap();
        let error = seed_selected(
            Some(&TrustedBase::resolve(home.path())),
            None,
            ".future",
            None,
            &limits,
            &|_| Selection::Include,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.code(), "host_settings_budget_exceeded");
        assert_eq!(error.exit_code(), 2);
        let EngineError::HostSettingsBudget(report) = error else {
            panic!("typed report required");
        };
        assert_eq!(report.dimension, BudgetDimension::Bytes);
        assert_eq!(report.observed_bytes, policy.max_bytes().value + 1);
        assert_eq!(report.observed_entries, 1);
        assert_eq!(report.crossing_path, ".future/large");
        assert!(!report.observations_complete);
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
        assert!(seed(&home.alias_home, ".config/opencode", dest.path()).unwrap());
        assert_eq!(
            std::fs::read(dest.path().join("opencode.json")).unwrap(),
            b"{}"
        );

        // Profile seeding copies from HOME itself, whose parent is locked.
        let tree = tempdir();
        std::fs::create_dir(tree.path().join("tree")).unwrap();
        copy_profile_tree(
            &TrustedBase::resolve(&home.alias_home),
            &tree.path().join("tree"),
            &|p| {
                if p == Path::new(".claude.json") {
                    Selection::File
                } else {
                    Selection::Skip
                }
            },
            &|_, bytes| Ok(bytes),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(tree.path().join("tree/.claude.json")).unwrap(),
            b"{\"a\":1}"
        );

        // A single host file (Claude's global config) is read the same way.
        assert_eq!(
            crate::data::fs::skill_dirs::read_host_file(
                &TrustedBase::resolve(&home.alias_home),
                ".claude.json"
            )
            .unwrap()
            .unwrap(),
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
        let err = seed(home.path(), ".config/opencode", dest.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("opencode.json") && err.contains("regular file"),
            "{err}"
        );
    }

    /// A host-owned file another user owns is refused at once with the
    /// ownership reason and fix, never retried as "kept changing". A system
    /// file owned by root stands in for it (nothing here can chown).
    #[cfg(unix)]
    #[test]
    fn a_foreign_owned_host_file_is_refused_with_the_ownership_fix() {
        // A file another user owns: `/etc/hosts` (root's) for an ordinary
        // user; as root, a private file handed to `nobody`.
        let private = tempdir();
        let base = if nix::unistd::geteuid().is_root() {
            let file = private.path().join("hosts");
            std::fs::write(&file, "127.0.0.1 localhost\n").unwrap();
            nix::unistd::chown(&file, Some(nix::unistd::Uid::from_raw(65534)), None).unwrap();
            TrustedBase::resolve(private.path())
        } else {
            TrustedBase::resolve(Path::new("/etc"))
        };
        let err = crate::data::fs::skill_dirs::read_host_file(&base, "hosts")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("hosts")
                && err.contains("not owned by the current user")
                && err.contains("chown")
                && !err.contains("kept changing"),
            "{err}"
        );
    }

    /// The trusted base is resolved once at its source; a link below it (here
    /// inside the profile store, beneath the data home) is refused rather than
    /// followed.
    #[cfg(unix)]
    #[test]
    fn a_symlink_below_the_trusted_base_is_refused_by_profile_copy() {
        let data_home = tempdir();
        let elsewhere = tempdir();
        std::fs::create_dir_all(elsewhere.path().join("tree")).unwrap();
        std::fs::write(elsewhere.path().join("tree/.claude.json"), "{}").unwrap();
        std::fs::create_dir_all(data_home.path().join("profiles")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), data_home.path().join("profiles/g-1"))
            .unwrap();
        let source = TrustedBase::resolve(data_home.path()).beneath("profiles/g-1/tree");
        let dest = tempdir();
        assert!(
            copy_profile_tree(&source, dest.path(), &|_| Selection::Include, &|_, b| Ok(b))
                .is_err()
        );
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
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

        seed(home.path(), ".config/opencode", dest.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.path().join("opencode.json")).unwrap(),
            "{\"permission\":{}}"
        );
        assert!(dest.path().join("agent/review.md").is_file());
        assert!(!dest.path().join("node_modules").exists());
        assert!(!dest.path().join(".git").exists());
        assert!(std::fs::symlink_metadata(dest.path().join("linked")).is_err());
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
        assert!(!seed(home.path(), ".config/opencode", dest.path()).unwrap());
        assert!(!seed_selected(
            None,
            None,
            ".config/opencode",
            Some(dest.path()),
            &SeedLimits {
                policy: &HostCopyPolicy::builtin_default("fixture"),
                root: ".config/opencode"
            },
            &|_| { Selection::Include },
            &AtomicBool::new(false)
        )
        .unwrap());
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
        assert!(seed(home.path(), ".config/opencode", dest.path()).is_err());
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
        let err = seed_capped(home.path(), ".config/opencode", dest.path(), 3, 1 << 20)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("~/.config/opencode") && err.contains("3 entries"),
            "{err}"
        );
        let dest = tempdir();
        let err = seed_capped(home.path(), ".config/opencode", dest.path(), 100, 25)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("~/.config/opencode") && err.contains("25 bytes"),
            "{err}"
        );
    }

    #[test]
    fn deny_listed_or_escaping_paths_are_refused() {
        let home = tempdir();
        let dest = tempdir();
        for bad in [".ssh", "../x", "/etc", "", ".config/gh"] {
            assert!(seed(home.path(), bad, dest.path()).is_err(), "{bad}");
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
            assert!(seed(home.path(), ".config/opencode", dest.path()).is_err());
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
        assert!(seed(home.path(), ".config/opencode", dest.path()).is_err());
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
            assert!(seed(home.path(), ".config/opencode", dest.path()).is_err());
        }
    }

    #[test]
    fn actual_data_home_is_never_copied() {
        let home = tempdir();
        let cfg = home.path().join(".config/opencode");
        std::fs::create_dir_all(&cfg).unwrap();
        let dest = tempdir();
        assert!(seed_selected(
            Some(&TrustedBase::resolve(home.path())),
            Some(&cfg),
            ".config/opencode",
            Some(dest.path()),
            &SeedLimits {
                policy: &HostCopyPolicy::with_limits("fixture", 1000, 100, vec![]),
                root: ".config/opencode"
            },
            &|_| Selection::Include,
            &AtomicBool::new(false),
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
        let pinned = safe_tree::platform::open_host_dir(
            &TrustedBase::resolve(home.path()),
            Path::new(".config/opencode"),
        )
        .unwrap();
        std::fs::remove_file(cfg.join("policy")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", cfg.join("policy")).unwrap();
        let dest = tempdir();
        let mut budget = Budget {
            entries: 0,
            bytes: 0,
            max_entries: 100,
            max_bytes: 1000,
            max_file_bytes: 1000,
            root: "fixture".into(),
            trust: TreeTrust::HostOwned,
            host: None,
            cancelled: &AtomicBool::new(false),
        };
        assert!(copy_selected_dir(
            &pinned,
            &cfg,
            Some(dest.path()),
            &mut budget,
            Path::new(""),
            &|_| Selection::Include,
            None,
        )
        .is_err());
        assert!(!dest.path().join("policy").exists());
    }
}
