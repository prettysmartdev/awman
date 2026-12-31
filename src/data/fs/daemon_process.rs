//! `DaemonProcess` — PID-file lifecycle and server-meta persistence for a
//! single awman daemon.
//!
//! Layer 0 owns the on-disk state: the PID file, the `ServerMeta` sidecar,
//! the daemon's paths, and its fixed `awman-daemon` systemd unit and
//! `io.awman.daemon` launchd label.
//!
//! An OS file lock alone decides who owns a daemon root (see
//! [`DaemonProcess::claim_ownership`]). The system drops it when the process
//! dies, however it dies. The PID file only names the owner for people: a PID
//! repeats across container restarts, so it never proves that a daemon runs.
//!
//! The *process* half — `systemd-run`, launchd, the direct spawn — is
//! `engine::daemon::DaemonSupervisor` (WI 0114 F-29, decision Q1: no process
//! spawning in Layer 0). A supervisor owns one of these.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::data::error::DataError;
use crate::data::fs::config_file::write_config_file_atomically;
use crate::data::fs::daemon_paths::DaemonPaths;
use crate::data::fs::daemon_sidecar::ServerSidecar;
use crate::data::fs::private_files::{lock_private_timeout, open_private_lock, LockMode};

/// systemd unit name / launchd plist label for the API daemon.
pub const DAEMON_UNIT_NAME: &str = "awman-daemon";
pub const DAEMON_PLIST_LABEL: &str = "io.awman.daemon";
pub const API_UNIT_NAME: &str = DAEMON_UNIT_NAME;
pub const API_PLIST_LABEL: &str = DAEMON_PLIST_LABEL;

/// systemd unit name / launchd plist label for the squad daemon.
pub const SQUAD_UNIT_NAME: &str = DAEMON_UNIT_NAME;
pub const SQUAD_PLIST_LABEL: &str = DAEMON_PLIST_LABEL;

/// Sidecar metadata for a running daemon. Written next to the PID file when
/// the server boots so other commands (status, kill) can locate the bound
/// endpoint without re-parsing flags.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerMeta {
    pub port: u16,
    pub bind_ip: String,
    pub scheme: String,
    /// Legacy sidecar migration field. Current daemon startup does not permit
    /// unauthenticated network listeners; the removed skip-auth flag is rejected.
    #[serde(default)]
    pub auth_disabled: bool,
}

/// Whether a daemon owns a root, as one consistent observation.
#[derive(Debug)]
pub enum Ownership {
    /// Nobody does. Whatever files are there are left over.
    Free,
    Held(Owner),
}

/// What the owner of a root has published about itself.
#[derive(Debug)]
pub struct Owner {
    /// `None` when the PID file is missing or unusable: still an owner.
    pub pid: Option<u32>,
    pub sidecar: Result<Option<ServerSidecar>, DataError>,
}

/// An exclusive lock on one of a root's two lock files, until dropped.
///
/// It is unlocked explicitly rather than only by closing: a child that
/// another thread is spawning shares the open file until its exec, and would
/// keep the lock for that long. The close follows in any case, so a failure to
/// unlock is no concern.
struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// While it is held nobody else can start or observe.
pub struct PublicationLock {
    _held: HeldLock,
}

/// While it is held this process owns the root.
pub struct OwnershipLock {
    _held: HeldLock,
}

/// Typed owner of one daemon's PID / meta / spawn lifecycle.
pub struct DaemonProcess {
    paths: DaemonPaths,
    unit_name: &'static str,
    plist_label: &'static str,
}

impl DaemonProcess {
    /// Construct over a daemon's paths and its systemd/launchd identity.
    pub fn new(paths: DaemonPaths, _unit_name: &'static str, _plist_label: &'static str) -> Self {
        Self {
            paths,
            unit_name: DAEMON_UNIT_NAME,
            plist_label: DAEMON_PLIST_LABEL,
        }
    }

    /// Unified constructor; `new` is a temporary legacy shim.
    pub fn unified(paths: DaemonPaths) -> Self {
        Self::new(paths, DAEMON_UNIT_NAME, DAEMON_PLIST_LABEL)
    }

    /// The daemon's paths.
    pub fn paths(&self) -> &DaemonPaths {
        &self.paths
    }

    /// The systemd unit name this daemon runs under.
    pub fn unit_name(&self) -> &'static str {
        self.unit_name
    }

    /// The launchd plist label this daemon runs under.
    pub fn plist_label(&self) -> &'static str {
        self.plist_label
    }

    /// Raw PID read with no liveness check.
    pub fn read_pid(&self) -> Result<Option<u32>, DataError> {
        read_pid(&self.paths.pid_file())
    }

    /// The owner's PID as published, best effort. Never evidence that a
    /// daemon runs.
    pub fn published_pid(&self) -> Option<u32> {
        self.read_pid().ok().flatten().filter(|pid| *pid != 0)
    }

    /// Take the publication lock exclusively, waiting up to `wait` for another
    /// start or for observers. `None` when it stayed busy.
    pub fn lock_publication(&self, wait: Duration) -> Result<Option<PublicationLock>, DataError> {
        let path = self.paths.publication_lock_file();
        let file = lock_private_timeout(&path, LockMode::Exclusive, wait, || Ok(()))
            .map_err(|e| lock_failure(&path, e))?;
        Ok(file.map(|file| PublicationLock {
            _held: HeldLock(file),
        }))
    }

    /// Try once to own the root. `None` means that a daemon owns it: no
    /// observer can be in the way while the publication lock is held.
    pub fn claim_ownership(
        &self,
        _publication: &PublicationLock,
    ) -> Result<Option<OwnershipLock>, DataError> {
        let path = self.paths.ownership_lock_file();
        let file = open_private_lock(&path, true)
            .map_err(|e| lock_failure(&path, e))?
            .ok_or_else(|| DataError::Other(format!("lock {} vanished", path.display())))?;
        let taken = lock_taken(&path, file.try_lock())?;
        Ok(taken.then(|| OwnershipLock {
            _held: HeldLock(file),
        }))
    }

    /// Observe the root without waiting, creating or changing anything.
    /// `None` while a daemon is publishing its start: neither free nor held.
    pub fn try_ownership(&self) -> Result<Option<Ownership>, DataError> {
        let path = self.paths.publication_lock_file();
        let Some(file) = open_private_lock(&path, false).map_err(|e| lock_failure(&path, e))?
        else {
            // The first claim of a root creates it before anything else.
            return Ok(Some(Ownership::Free));
        };
        if !lock_taken(&path, file.try_lock_shared())? {
            return Ok(None);
        }
        let _publication = HeldLock(file);
        let path = self.paths.ownership_lock_file();
        let Some(file) = open_private_lock(&path, false).map_err(|e| lock_failure(&path, e))?
        else {
            return Ok(Some(Ownership::Free));
        };
        if lock_taken(&path, file.try_lock_shared())? {
            // Given back before the publication lock: whoever gets that one
            // next would take this probe for an owner.
            drop(HeldLock(file));
            return Ok(Some(Ownership::Free));
        }
        Ok(Some(Ownership::Held(Owner {
            pid: self.published_pid(),
            sidecar: ServerSidecar::read(&self.paths.server_meta_file()),
        })))
    }

    /// Truncating PID overwrite. (Was `write_pid`.)
    pub fn force_write_pidfile(&self, pid: u32) -> Result<(), DataError> {
        write_pid(&self.paths.pid_file(), pid)
    }

    /// Remove the PID file (idempotent). (Was `clear_pid`.)
    pub fn release_pidfile(&self) -> Result<(), DataError> {
        clear_pid(&self.paths.pid_file())
    }

    /// Remove the PID file **only while it still names `pid`**, reporting
    /// whether it did.
    ///
    /// A courtesy of the exiting owner, which still holds the root's lock.
    pub fn release_pidfile_owned_by(&self, pid: u32) -> Result<bool, DataError> {
        clear_pid_owned_by(&self.paths.pid_file(), pid)
    }

    /// Persist server bind metadata.
    pub fn write_meta(&self, meta: &ServerMeta) -> Result<(), DataError> {
        write_server_meta(&self.paths.server_meta_file(), meta)
    }

    /// Read server bind metadata, or `None` when absent.
    pub fn read_meta(&self) -> Result<Option<ServerMeta>, DataError> {
        read_server_meta(&self.paths.server_meta_file())
    }

    /// Remove the server metadata file (idempotent).
    pub fn clear_meta(&self) -> Result<(), DataError> {
        clear_server_meta(&self.paths.server_meta_file())
    }
}

/// Map one non-blocking attempt: only `WouldBlock` means that someone else has
/// the lock. Everything else fails closed, as nothing else proves ownership.
fn lock_taken(path: &Path, attempt: Result<(), TryLockError>) -> Result<bool, DataError> {
    match attempt {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(lock_failure(path, DataError::io(path, e))),
    }
}

/// Why a daemon lock can't be used and what to do. Never "remove it": a
/// running daemon may hold that very file.
fn lock_failure(path: &Path, error: DataError) -> DataError {
    let cause = match error {
        DataError::Io { source, .. } => source.to_string(),
        DataError::InvalidPath { reason, .. } => {
            reason.trim_end_matches("; remove it and retry").to_string()
        }
        other => other.to_string(),
    };
    DataError::Other(format!(
        "cannot lock {} ({cause}). Check lock support and permissions, or move AWMAN_HOME \
         to a local filesystem with working file locks",
        path.display()
    ))
}

// ─── Ported free functions (now pub(crate) implementation details) ──────────

/// Truncating PID write — overwrites whatever is already on disk.
pub(crate) fn write_pid(pid_path: &Path, pid: u32) -> Result<(), DataError> {
    let parent = pid_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        crate::data::fs::private_files::create_private_dir(parent)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| DataError::io(parent, e))?;
    std::io::Write::write_all(&mut file, pid.to_string().as_bytes())
        .map_err(|e| DataError::io(pid_path, e))?;
    file.persist(pid_path)
        .map_err(|e| DataError::io(pid_path, e.error))?;
    Ok(())
}

pub(crate) fn read_pid(pid_path: &Path) -> Result<Option<u32>, DataError> {
    match std::fs::read_to_string(pid_path) {
        Ok(content) => {
            let pid: u32 = content
                .trim()
                .parse()
                .map_err(|_| DataError::Other(format!("invalid PID in {}", pid_path.display())))?;
            Ok(Some(pid))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DataError::io(pid_path, e)),
    }
}

pub(crate) fn clear_pid(pid_path: &Path) -> Result<(), DataError> {
    match std::fs::remove_file(pid_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DataError::io(pid_path, e)),
    }
}

/// `clear_pid`, but only when the file still names `pid`. `Ok(false)` — and no
/// removal — when it is absent, unreadable, or names somebody else.
pub(crate) fn clear_pid_owned_by(pid_path: &Path, pid: u32) -> Result<bool, DataError> {
    // A pidfile we cannot parse is not one we can claim to own, so it is left
    // exactly where it is.
    match read_pid(pid_path) {
        Ok(Some(existing)) if existing == pid => {
            clear_pid(pid_path)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(_) => Ok(false),
    }
}

/// Persist server bind metadata (port, scheme, bind IP).
pub(crate) fn write_server_meta(meta_path: &Path, meta: &ServerMeta) -> Result<(), DataError> {
    if let Some(parent) = meta_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| DataError::io(parent, e))?;
    }
    let json = serde_json::to_string(meta)
        .map_err(|e| DataError::Other(format!("serialize ServerMeta: {e}")))?;
    // Atomic: `read_server_meta` treats a partial file as a parse error.
    write_config_file_atomically(meta_path, &json)
}

pub(crate) fn read_server_meta(meta_path: &Path) -> Result<Option<ServerMeta>, DataError> {
    match std::fs::read_to_string(meta_path) {
        Ok(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| DataError::Other(format!("parse ServerMeta: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DataError::io(meta_path, e)),
    }
}

pub(crate) fn clear_server_meta(meta_path: &Path) -> Result<(), DataError> {
    match std::fs::remove_file(meta_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DataError::io(meta_path, e)),
    }
}

/// Create (or tighten) the daemon log file so it is owner-read/write only.
/// Existing files keep their contents; only the mode is enforced.
pub(crate) fn ensure_private_log(log_path: &Path) -> Result<(), DataError> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(log_path)
        .map_err(|e| DataError::io(log_path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(log_path)
            .map_err(|e| DataError::io(log_path, e))?
            .permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(log_path, perms).map_err(|e| DataError::io(log_path, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    /// Only contention is an owner. A volume that can't lock is an error that
    /// names the file, the cause and the way out.
    #[test]
    fn only_contention_means_held_and_other_lock_errors_fail_closed() {
        let path = Path::new("/data/awman.lock");
        assert!(lock_taken(path, Ok(())).unwrap());
        assert!(!lock_taken(path, Err(TryLockError::WouldBlock)).unwrap());
        let mut causes = vec![
            Error::from(ErrorKind::Unsupported),
            Error::from(ErrorKind::PermissionDenied),
        ];
        #[cfg(unix)]
        causes.extend(
            [libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOSYS, libc::EACCES]
                .map(Error::from_raw_os_error),
        );
        for cause in causes {
            let expected = cause.to_string();
            let error = lock_taken(path, Err(TryLockError::Error(cause)))
                .unwrap_err()
                .to_string();
            for part in ["/data/awman.lock", &expected, "local filesystem"] {
                assert!(error.contains(part), "{error}");
            }
        }
        // A daemon may hold a lock file that this one refuses.
        let refused = DataError::InvalidPath {
            path: path.into(),
            reason: "is accessible to other users; remove it and retry".into(),
        };
        let error = lock_failure(path, refused).to_string();
        assert!(error.contains("accessible to other users"), "{error}");
        assert!(!error.contains("remove it"), "{error}");
    }
}
