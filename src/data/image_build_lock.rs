//! Cross-process locks that serialize local image builds per output.
//!
//! Two awman processes building the same reference into the same store would
//! retag it under each other, so a build (and the export and import that
//! follow it) holds a lock keyed by the store and the output reference. The
//! lock root is per user and independent of any runtime's state directory,
//! so processes with different private caches still serialize on the same
//! store. Different stores or references never contend.
//!
//! This module owns only the lock files. Which locks to take, in what order,
//! and for how long is the engine's policy.

use std::fs::File;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::{
    create_private_dir, lock_private_exclusive, lock_private_timeout, LockMode,
};

/// Subdirectory of the awman data home that holds the build locks.
pub const IMAGE_BUILD_LOCK_SUBDIR: &str = "locks/image-build";
const PREPARATION_FENCE: &str = "preparations.lock";

/// Probe an existing private producer lock without creating it or waiting.
/// An unrecognized file type or unreadable lock is uncertainty, not absence.
pub fn existing_lock_held(path: &Path) -> Result<bool, DataError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(DataError::io(path, e)),
        Ok(meta) if !meta.is_file() => {
            return Err(DataError::Other("unsafe producer lock".into()));
        }
        Ok(_) => {}
    }
    let Some(file) = crate::data::fs::private_files::open_private_lock(path, false)? else {
        return Ok(false);
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(DataError::io(path, e)),
    }
}

/// The image store a local build writes into. Holds no credentials and no
/// source-kind spelling, so aliases of one source map to one store.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum BuildStoreKey {
    /// A Docker Engine, by its normalized endpoint (e.g.
    /// `unix:///var/run/docker.sock`).
    Docker { endpoint: String },
    /// The local Apple Containers image store.
    AppleLocal,
}

impl BuildStoreKey {
    /// Stable, non-secret text naming the store.
    pub fn describe(&self) -> String {
        match self {
            Self::Docker { endpoint } => format!("docker {endpoint}"),
            Self::AppleLocal => "apple-containers".to_string(),
        }
    }
}

impl std::fmt::Display for BuildStoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

/// The per-user directory of build lock files.
#[derive(Debug, Clone)]
pub struct ImageBuildLockStore {
    root: PathBuf,
}

impl ImageBuildLockStore {
    /// Locks under `root`. Tests inject a temporary root.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Locks under `<data home>/`[`IMAGE_BUILD_LOCK_SUBDIR`].
    pub fn under_data_home(data_home: &Path) -> Self {
        Self::new(data_home.join(IMAGE_BUILD_LOCK_SUBDIR))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Build locks have hashed names, so any held lock without a separately
    /// known receipt protects the image set conservatively.
    pub fn has_active_builds(
        &self,
        check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<bool, DataError> {
        self.probe_builds(false, check)
    }

    /// After taking the cleanup fence, also check legacy per-reference
    /// locks. Older producers may still hold one without the shared fence.
    pub fn has_legacy_active_builds(
        &self,
        check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<bool, DataError> {
        self.probe_builds(true, check)
    }

    fn probe_builds(
        &self,
        skip_fence: bool,
        mut check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<bool, DataError> {
        self.validate_parent()?;
        match std::fs::symlink_metadata(&self.root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(DataError::io(&self.root, e)),
            Ok(meta) if !meta.is_dir() => {
                return Err(DataError::Other("unsafe build lock directory".into()))
            }
            Ok(_) => {}
        }
        for entry in std::fs::read_dir(&self.root).map_err(|e| DataError::io(&self.root, e))? {
            check()?;
            let path = entry.map_err(|e| DataError::io(&self.root, e))?.path();
            if skip_fence
                && path
                    .file_name()
                    .is_some_and(|name| name == PREPARATION_FENCE)
            {
                continue;
            }
            if existing_lock_held(&path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Cleanup needs a stable set of pending receipts while it holds the
    /// cache or import lock. Builds retain the shared side until settlement.
    /// Try once: cleanup never waits for all image builds to finish.
    pub fn try_cleanup_fence(&self) -> Result<Option<File>, DataError> {
        self.validate_parent()?;
        create_private_dir(&self.root)?;
        lock_private_timeout(
            &self.root.join(PREPARATION_FENCE),
            LockMode::Exclusive,
            std::time::Duration::ZERO,
            || Ok(()),
        )
    }

    fn validate_parent(&self) -> Result<(), DataError> {
        if let Some(parent) = self.root.parent() {
            match std::fs::symlink_metadata(parent) {
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(DataError::io(parent, e)),
                Ok(_) => return Err(DataError::Other("unsafe build lock parent".into())),
            }
        }
        Ok(())
    }

    /// The lock file for `reference` in `store`.
    pub fn lock_path(&self, store: &BuildStoreKey, reference: &str) -> PathBuf {
        let key = format!("v1\n{}\n{reference}", store.describe());
        self.root.join(format!("{}.lock", sha256_hex(&key)))
    }

    /// Wait for and take the lock on `reference` in `store`. `check` runs
    /// before every attempt; returning an error from it abandons the wait.
    /// The lock is held until the returned lease is dropped.
    pub fn lock(
        &self,
        store: &BuildStoreKey,
        reference: &str,
        mut check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<ImageBuildLease, DataError> {
        create_private_dir(&self.root)?;
        let fence = crate::data::fs::private_files::lock_private(
            &self.root.join(PREPARATION_FENCE),
            LockMode::Shared,
            &mut check,
        )?;
        let path = self.lock_path(store, reference);
        let file = lock_private_exclusive(&path, check)?;
        Ok(ImageBuildLease {
            store: store.clone(),
            reference: reference.to_string(),
            _file: file,
            _fence: fence,
        })
    }

    /// Take the lock only if it is free right now: `Ok(None)` means another
    /// holder has it, so a caller can say it is waiting before [`Self::lock`].
    pub fn try_lock(
        &self,
        store: &BuildStoreKey,
        reference: &str,
    ) -> Result<Option<ImageBuildLease>, DataError> {
        create_private_dir(&self.root)?;
        let Some(fence) = lock_private_timeout(
            &self.root.join(PREPARATION_FENCE),
            LockMode::Shared,
            std::time::Duration::ZERO,
            || Ok(()),
        )?
        else {
            return Ok(None);
        };
        let path = self.lock_path(store, reference);
        Ok(lock_private_timeout(
            &path,
            LockMode::Exclusive,
            std::time::Duration::ZERO,
            || Ok(()),
        )?
        .map(|file| ImageBuildLease {
            store: store.clone(),
            reference: reference.to_string(),
            _file: file,
            _fence: fence,
        }))
    }
}

/// A held build lock. Released when dropped, including on error and
/// cancellation paths.
#[derive(Debug)]
pub struct ImageBuildLease {
    store: BuildStoreKey,
    reference: String,
    _file: File,
    _fence: File,
}

impl Drop for ImageBuildLease {
    fn drop(&mut self) {
        // A fork can inherit this open file description. Closing our handle
        // alone would leave its flock held until the child closes its copy.
        let _ = self._file.unlock();
        let _ = self._fence.unlock();
    }
}

impl ImageBuildLease {
    pub fn store(&self) -> &BuildStoreKey {
        &self.store
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }
}
