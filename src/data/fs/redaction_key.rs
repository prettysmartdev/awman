//! The daemon data folder's key for the hashes of a run's redaction set.
//!
//! One random key for each daemon data folder, in an owner-only file. It is
//! created when the first run with a settings profile needs it, never leaves
//! this machine and never appears in a log, an error or an API answer.
//! Replacing or deleting it makes every stored hash unmatchable, which only
//! ever refuses: see `aspec/architecture/security.md`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use super::daemon_paths::DaemonPaths;
use super::private_files::{
    create_private_file_new, lock_private_timeout, open_private_file, sync_private_dir, LockMode,
};
use crate::data::error::DataError;

const KEY_LEN: usize = 32;
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The key's bytes. Zeroed when dropped; `Debug` shows nothing.
pub struct RedactionKeyBytes([u8; KEY_LEN]);

impl RedactionKeyBytes {
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}
impl std::fmt::Debug for RedactionKeyBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedactionKeyBytes(<private>)")
    }
}
impl Drop for RedactionKeyBytes {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

/// The key file beneath one daemon data folder.
#[derive(Debug, Clone)]
pub struct RedactionKeyFile {
    daemon: DaemonPaths,
}

impl RedactionKeyFile {
    pub fn new(daemon: DaemonPaths) -> Self {
        Self { daemon }
    }

    pub fn path(&self) -> PathBuf {
        self.daemon.root().join("redaction-hash.key")
    }

    /// The stored key, or `None` when there is none. A file that is not an
    /// owner-only regular file of the right size is an error, never a key.
    pub fn read(&self) -> Result<Option<RedactionKeyBytes>, DataError> {
        let path = self.path();
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        let mut file = open_private_file(&path)?;
        let mut key = RedactionKeyBytes([0; KEY_LEN]);
        file.read_exact(&mut key.0)
            .map_err(|e| DataError::io(&path, e))?;
        let mut rest = [0u8; 1];
        if file.read(&mut rest).map_err(|e| DataError::io(&path, e))? != 0 {
            return Err(DataError::Other(format!(
                "{} is not a redaction key",
                path.display()
            )));
        }
        Ok(Some(key))
    }

    /// The stored key, created from `fresh` random bytes when there is none.
    /// Concurrent first users agree on one key, and a crash in between never
    /// leaves half of one.
    pub fn read_or_create(
        &self,
        fresh: impl FnOnce(&mut [u8]) -> Result<(), DataError>,
    ) -> Result<RedactionKeyBytes, DataError> {
        if let Some(key) = self.read()? {
            return Ok(key);
        }
        self.daemon.ensure_root()?;
        let lock = self.daemon.root().join("redaction-hash.lock");
        let _held = lock_private_timeout(&lock, LockMode::Exclusive, LOCK_WAIT, || Ok(()))?
            .ok_or_else(|| DataError::Other("the redaction key is being created".into()))?;
        if let Some(key) = self.read()? {
            return Ok(key);
        }
        let mut key = RedactionKeyBytes([0; KEY_LEN]);
        fresh(&mut key.0)?;
        let staged = self
            .daemon
            .root()
            .join(format!(".redaction-hash.{}.tmp", uuid::Uuid::new_v4()));
        let path = self.path();
        let written = (|| {
            let mut file = create_private_file_new(&staged)?;
            file.write_all(&key.0)
                .and_then(|()| file.sync_all())
                .map_err(|e| DataError::io(&staged, e))?;
            std::fs::rename(&staged, &path).map_err(|e| DataError::io(&path, e))
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
        sync_private_dir(self.daemon.root());
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &std::path::Path) -> RedactionKeyFile {
        RedactionKeyFile::new(DaemonPaths::new(dir.join("daemon")))
    }

    #[test]
    fn the_key_is_created_once_owner_only_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        assert!(file.read().unwrap().is_none());
        let fill = |byte: u8| {
            move |key: &mut [u8]| {
                key.fill(byte);
                Ok(())
            }
        };
        assert_eq!(file.read_or_create(fill(7)).unwrap().expose(), [7; 32]);
        assert_eq!(file.read_or_create(fill(9)).unwrap().expose(), [7; 32]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!format!("{:?}", file.read().unwrap()).contains('7'));
    }

    #[test]
    fn a_truncated_oversized_or_shared_key_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        file.read_or_create(|key| {
            key.fill(1);
            Ok(())
        })
        .unwrap();
        for len in [0, 31, 33] {
            std::fs::write(file.path(), vec![1; len]).unwrap();
            assert!(file.read().is_err(), "{len}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(file.path(), [1; 32]).unwrap();
            std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(file.read().is_err());
        }
    }
}
