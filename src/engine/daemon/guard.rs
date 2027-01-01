//! Single daemon identity and startup arbitration.
//!
//! The daemon that holds the exclusive lock on `awman.lock` owns its root,
//! from before the database opens until its listeners are gone. The system
//! gives the lock back when the process dies, however it dies. No PID, file or
//! age decides anything: in a restarted container the new daemon has the PID
//! of the one that was killed. `awman.start.lock` is held, first, only while a
//! start claims and publishes itself.
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::daemon_process::{DaemonProcess, OwnershipLock, PublicationLock};
use crate::data::fs::daemon_sidecar::ServerSidecar;
use crate::data::fs::{daemon_paths::DaemonPaths, data_paths::DataPaths};
use crate::engine::daemon::supervisor::{
    owner_without_pid, publication_busy, DaemonSupervisor, PUBLICATION_WAIT,
};
use crate::engine::error::EngineError;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug)]
pub enum AcquireError {
    AlreadyRunning { pid: u32 },
    Blocked(EngineError),
}
impl AcquireError {
    fn owned_by(pid: Option<u32>) -> Self {
        pid.map_or_else(
            || Self::Blocked(owner_without_pid()),
            |pid| Self::AlreadyRunning { pid },
        )
    }
    pub fn into_engine_error(self) -> EngineError {
        match self {
            Self::AlreadyRunning { pid } => {
                EngineError::Other(format!("the awman daemon is already running (PID {pid})"))
            }
            Self::Blocked(e) => e,
        }
    }
}
impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning { pid } => {
                write!(f, "the awman daemon is already running (PID {pid})")
            }
            Self::Blocked(e) => write!(f, "{e}"),
        }
    }
}
impl From<EngineError> for AcquireError {
    fn from(e: EngineError) -> Self {
        Self::Blocked(e)
    }
}
impl From<DataError> for AcquireError {
    fn from(e: DataError) -> Self {
        Self::Blocked(e.into())
    }
}

/// Ownership of a daemon root, shared by the runtime and the host that serves
/// its listeners. The root is free again when the last handle is gone.
#[derive(Clone)]
pub struct DaemonClaim(Arc<ClaimInner>);

struct ClaimInner {
    pid: u32,
    paths: DaemonPaths,
    _ownership: OwnershipLock,
}
impl Drop for ClaimInner {
    /// What names the owner goes while the lock, a field, is still held: a
    /// successor's files can't be there yet.
    fn drop(&mut self) {
        let _ = ServerSidecar::remove(&self.paths.server_meta_file());
        let _ = DaemonProcess::unified(self.paths.clone()).release_pidfile_owned_by(self.pid);
    }
}
impl DaemonClaim {
    pub fn pid(&self) -> u32 {
        self.0.pid
    }
    pub fn paths(&self) -> &DaemonPaths {
        &self.0.paths
    }
    pub fn remove_stale_endpoint(&self, path: &Path) -> Result<(), EngineError> {
        if path != self.0.paths.local_endpoint() {
            return Err(EngineError::Other(
                "endpoint does not belong to this daemon startup claim".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() => {
                    std::fs::remove_file(path).map_err(|e| DataError::io(path, e))?
                }
                Ok(_) => {
                    return Err(EngineError::Other(format!(
                        "refusing to remove non-socket endpoint {}",
                        path.display()
                    )))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(DataError::io(path, e).into()),
            }
        }
        Ok(())
    }
    /// Give up this handle. Another one, as the runtime's, still owns the root.
    pub fn finish(self) {}
}

/// Both locks of a start. Fields drop in this order, so the ownership is always
/// given back first: whoever gets the publication next finds no owner.
pub(super) struct StartLocks {
    ownership: OwnershipLock,
    publication: PublicationLock,
}

pub struct DaemonGuard {
    paths: DaemonPaths,
    supervisor: DaemonSupervisor,
}
impl DaemonGuard {
    pub fn new(paths: DaemonPaths) -> Self {
        Self {
            supervisor: DaemonSupervisor::for_paths(paths.clone()),
            paths,
        }
    }
    pub fn for_env(env: &EnvSnapshot) -> Result<Self, EngineError> {
        Ok(Self::new(DataPaths::from_env(env)?.daemon()))
    }
    pub fn paths(&self) -> &DaemonPaths {
        &self.paths
    }
    pub fn supervisor(&self) -> &DaemonSupervisor {
        &self.supervisor
    }
    pub fn running_pid(&self) -> Result<Option<u32>, EngineError> {
        self.supervisor.running_pid()
    }
    /// Own the root and publish `pid` as its owner's. Whatever an earlier
    /// daemon left there, `pid` itself included, is replaced. It may wait for
    /// a short time, so call it off the async executor.
    pub fn acquire(&self, pid: u32) -> Result<DaemonClaim, AcquireError> {
        let locks = self.claim()?;
        // First, so that no old endpoint is ever paired with the new PID.
        ServerSidecar::remove(&self.paths.server_meta_file())?;
        self.supervisor.process().force_write_pidfile(pid)?;
        drop(locks.publication);
        Ok(DaemonClaim(Arc::new(ClaimInner {
            pid,
            paths: self.paths.clone(),
            _ownership: locks.ownership,
        })))
    }

    /// Whether a daemon could start on the root now: the same locks, given
    /// back at once and with nothing published. May wait, as [`Self::acquire`].
    pub fn check_available(&self) -> Result<(), AcquireError> {
        self.claim().map(drop)
    }

    pub(super) fn claim(&self) -> Result<StartLocks, AcquireError> {
        self.paths.ensure_root()?;
        let process = self.supervisor.process();
        let publication = process
            .lock_publication(PUBLICATION_WAIT)?
            .ok_or_else(|| publication_busy(&self.paths))?;
        let Some(ownership) = process.claim_ownership(&publication)? else {
            return Err(AcquireError::owned_by(process.published_pid()));
        };
        if let Some(owner) = super::legacy::serving_owner(process)? {
            return Err(AcquireError::owned_by(owner.pid));
        }
        Ok(StartLocks {
            ownership,
            publication,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::fs::daemon_process::Ownership;
    use crate::data::fs::private_files::{create_private_file_new, open_private_lock};
    use awman_test_support::{TestCase, TestSandbox};
    use std::io::Write;
    use std::time::Duration;

    fn sandbox(id: &'static str) -> (TestSandbox, DaemonGuard) {
        let s = TestSandbox::for_test(TestCase::component(id));
        let guard = DaemonGuard::new(DaemonPaths::new(s.work().join("daemon")));
        guard.paths().ensure_root().unwrap();
        (s, guard)
    }

    fn held_by(guard: &DaemonGuard) -> Option<Option<u32>> {
        match guard.supervisor().try_ownership().unwrap().unwrap() {
            Ownership::Free => None,
            Ownership::Held(owner) => {
                assert!(owner.sidecar.unwrap().is_none(), "an old endpoint");
                Some(owner.pid)
            }
        }
    }

    /// Everything that a killed daemon can leave names this very process, as
    /// it does for PID 1 of a restarted container.
    #[test]
    fn a_start_ignores_leftovers_that_name_its_own_pid() {
        let (s, guard) = sandbox(
            "engine::daemon::guard::tests::a_start_ignores_leftovers_that_name_its_own_pid",
        );
        let pid = std::process::id();
        let put = |path: &Path, text: String| {
            let _ = std::fs::remove_file(path);
            let mut file = create_private_file_new(path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        let paths = guard.paths().clone();
        let sidecar = serde_json::json!({"version": "0.16.0", "protocol": {"api": 1}, "pid": pid,
            "transport": {"kind": "unix_socket", "address": paths.local_endpoint()},
            "started_at": "2026-01-01T00:00:00Z"});
        for left in [pid.to_string(), "not a pid".into()] {
            put(&paths.pid_file(), left);
            put(&paths.server_meta_file(), sidecar.to_string());
            // The create-new lock of 0.16.0, still fresh.
            put(
                &paths.root().join("startup.lock"),
                format!("{pid} {}", uuid::Uuid::new_v4()),
            );
            assert_eq!(held_by(&guard), None);
            assert_eq!(guard.running_pid().unwrap(), None);
            guard.check_available().unwrap();
            assert_eq!(held_by(&guard), None, "a check is not an owner");
            let claim = guard.acquire(pid).unwrap();
            assert_eq!(held_by(&guard), Some(Some(pid)));
            claim.finish();
            assert_eq!(held_by(&guard), None);
            assert!(!paths.pid_file().exists() && !paths.server_meta_file().exists());
        }
        s.finish();
    }

    #[test]
    fn a_root_in_use_is_refused_whatever_its_pid_file_says() {
        let (s, guard) = sandbox(
            "engine::daemon::guard::tests::a_root_in_use_is_refused_whatever_its_pid_file_says",
        );
        let pid_file = guard.paths().pid_file();
        let claim = guard.acquire(41).unwrap();
        assert!(guard
            .supervisor()
            .spawn_detached(&s.work().join("absent"), &[])
            .unwrap()
            .is_none());
        let shared = claim.clone();
        claim.finish();
        for start in [guard.acquire(42).map(drop), guard.check_available()] {
            assert!(matches!(
                start,
                Err(AcquireError::AlreadyRunning { pid: 41 })
            ));
        }
        for unusable in [None, Some(""), Some("0"), Some("x")] {
            std::fs::remove_file(&pid_file).unwrap();
            if let Some(text) = unusable {
                std::fs::write(&pid_file, text).unwrap();
            }
            let error = guard.acquire(42).map(drop).unwrap_err().to_string();
            assert!(error.contains("already running or starting"), "{error}");
            assert_eq!(held_by(&guard), Some(None));
            assert!(guard.running_pid().is_err(), "an owner is never `None`");
            std::fs::write(&pid_file, "7").unwrap();
        }
        // Not this owner's any more, so not its to remove.
        shared.finish();
        assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "7");
        assert_eq!(held_by(&guard), None);
        guard.acquire(42).unwrap().finish();
        s.finish();
    }

    /// Observers share both locks. One that is in the middle of its look is
    /// waited for, and never taken for a daemon.
    #[test]
    fn a_start_waits_for_observers_and_observers_for_a_start() {
        let (s, guard) = sandbox(
            "engine::daemon::guard::tests::a_start_waits_for_observers_and_observers_for_a_start",
        );
        guard.check_available().unwrap();
        let open = |path: std::path::PathBuf| open_private_lock(&path, false).unwrap().unwrap();
        let publication = open(guard.paths().publication_lock_file());
        let ownership = open(guard.paths().ownership_lock_file());
        publication.try_lock_shared().unwrap();
        ownership.try_lock_shared().unwrap();
        assert_eq!(held_by(&guard), None);

        let (tx, rx) = std::sync::mpsc::channel();
        let starter = DaemonGuard::new(guard.paths().clone());
        let start = std::thread::spawn(move || tx.send(starter.acquire(42)).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        ownership.unlock().unwrap();
        publication.unlock().unwrap();
        let claim = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        start.join().unwrap();
        assert_eq!(held_by(&guard), Some(Some(42)));

        // A start that is publishing itself is neither free nor held.
        publication.try_lock().unwrap();
        assert!(guard.supervisor().try_ownership().unwrap().is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        let observer = DaemonGuard::new(guard.paths().clone());
        let look = std::thread::spawn(move || tx.send(observer.running_pid()).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        publication.unlock().unwrap();
        let seen = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        look.join().unwrap();
        assert_eq!(seen.unwrap(), Some(42));
        claim.finish();
        s.finish();
    }

    /// A lock file that can't be trusted is an error with a way out, never a
    /// start without a guard.
    #[cfg(unix)]
    #[test]
    fn an_unusable_lock_file_refuses_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let (s, guard) =
            sandbox("engine::daemon::guard::tests::an_unusable_lock_file_refuses_the_start");
        guard.check_available().unwrap();
        for path in [
            guard.paths().publication_lock_file(),
            guard.paths().ownership_lock_file(),
        ] {
            let mode = |mode| std::fs::set_permissions(&path, PermissionsExt::from_mode(mode));
            mode(0o644).unwrap();
            for error in [
                guard.acquire(42).map(drop).unwrap_err().to_string(),
                guard.running_pid().unwrap_err().to_string(),
            ] {
                assert!(error.contains(path.to_str().unwrap()), "{error}");
                assert!(error.contains("local filesystem"), "{error}");
            }
            assert!(!guard.paths().pid_file().exists());
            mode(0o600).unwrap();
        }
        guard.acquire(42).unwrap().finish();
        s.finish();
    }
}
