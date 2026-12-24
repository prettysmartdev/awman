//! Receipts for images that were built locally but not yet installed.
//!
//! After a successful source-matched build, the engine records what the
//! build produced before it starts the import. Until an install of exactly
//! that content succeeds and removes the receipt, the next `awman ready`
//! must re-acquire from the source and check the content against it, rather
//! than reuse an older cached copy. The receipt lives on disk because the
//! process that built the image may not be the one that retries the import.
//!
//! This module owns only the record format and its private, atomic
//! persistence; when to write, enforce and clear a receipt is the engine's
//! policy.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::{
    create_private_dir, read_private_json, remove_private_file, write_private_json_atomic,
};
use crate::data::image_build_lock::BuildStoreKey;
use crate::data::oci_identity::{BuiltImageIdentity, OciPlatform};

/// Subdirectory of awman's data home that holds pending receipts.
pub const PENDING_BUILDS_SUBDIR: &str = "pending-builds";

/// What a pending receipt is for: the image built at `reference` in `store`
/// for `platform`, to be installed as `install_tag`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PendingBuildKey {
    pub store: BuildStoreKey,
    pub reference: String,
    pub platform: OciPlatform,
    pub install_tag: String,
}

impl PendingBuildKey {
    fn file_name(&self) -> String {
        let key = format!(
            "v1\n{}\n{}\n{}\n{}",
            self.store.describe(),
            self.reference,
            self.platform,
            self.install_tag
        );
        format!("{}.json", sha256_hex(&key))
    }
}

/// A built image awaiting a verified install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingBuiltImage {
    pub key: PendingBuildKey,
    /// What the build produced; the imported content must match it.
    pub identity: BuiltImageIdentity,
}

/// The directory of pending receipts for one runtime.
#[derive(Debug, Clone)]
pub struct PendingBuiltImageStore {
    root: PathBuf,
}

impl PendingBuiltImageStore {
    /// Receipts under `root`. Tests inject a temporary root.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Receipts under the supplied root and [`PENDING_BUILDS_SUBDIR`].
    pub fn under_data_home(data_home: &Path) -> Self {
        Self::new(data_home.join(PENDING_BUILDS_SUBDIR))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, key: &PendingBuildKey) -> PathBuf {
        self.root.join(key.file_name())
    }

    /// Every pending receipt, including tags absent from the installed
    /// catalogue. An invalid receipt makes the result incomplete.
    pub fn inventory(
        &self,
        mut check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<Vec<PendingBuiltImage>, DataError> {
        use std::io::ErrorKind;
        match std::fs::symlink_metadata(&self.root) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DataError::io(&self.root, e)),
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                return Err(DataError::Other("unsafe pending build directory".into()));
            }
            Ok(_) => {}
        }
        let mut receipts = Vec::new();
        for entry in std::fs::read_dir(&self.root).map_err(|e| DataError::io(&self.root, e))? {
            check()?;
            let path = entry.map_err(|e| DataError::io(&self.root, e))?.path();
            if !std::fs::symlink_metadata(&path)
                .map_err(|e| DataError::io(&path, e))?
                .is_file()
            {
                return Err(DataError::Other("unsafe pending build receipt".into()));
            }
            let Some(receipt) = crate::data::fs::private_files::read_private_approval_json::<
                PendingBuiltImage,
            >(&path, 1 << 20)?
            else {
                return Err(DataError::Other("pending build receipt disappeared".into()));
            };
            if path != self.path(&receipt.key) {
                return Err(DataError::Other(
                    "unrecognized pending build receipt".into(),
                ));
            }
            receipts.push(receipt);
        }
        Ok(receipts)
    }

    /// The receipt for `key`, if one is pending. A receipt that is unsafe,
    /// unreadable, or recorded for a different key is an error, so a damaged
    /// receipt can never silently allow a stale image.
    pub fn load(&self, key: &PendingBuildKey) -> Result<Option<PendingBuiltImage>, DataError> {
        let path = self.path(key);
        let Some(record) = read_private_json::<PendingBuiltImage>(&path)? else {
            return Ok(None);
        };
        if record.key != *key {
            return Err(DataError::InvalidPath {
                path,
                reason: "pending build receipt belongs to a different image; remove it and retry"
                    .into(),
            });
        }
        Ok(Some(record))
    }

    /// Record `receipt`, replacing any earlier one for the same key. `check`
    /// runs just before the receipt is published; an error from it leaves
    /// the previous receipt in place.
    pub fn save(
        &self,
        receipt: &PendingBuiltImage,
        mut check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<(), DataError> {
        check()?;
        create_private_dir(&self.root)?;
        write_private_json_atomic(&self.path(&receipt.key), receipt, check)
    }

    /// Clear the receipt for `key` after a verified install. Absent is
    /// success.
    pub fn remove(&self, key: &PendingBuildKey) -> Result<(), DataError> {
        remove_private_file(&self.path(key))
    }
}
