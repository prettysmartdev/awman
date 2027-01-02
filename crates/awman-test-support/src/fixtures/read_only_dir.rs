//! A directory that refuses changes to its entries, for root too.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Makes a directory refuse creating, renaming and removing its entries
/// until the guard is dropped.
///
/// Clearing the write bits is enough for an ordinary user. Root ignores mode
/// bits, so where a new entry is still accepted the directory is also made
/// immutable (`FS_IMMUTABLE_FL` on Linux, `UF_IMMUTABLE` on macOS), which
/// refuses root as well. The refusal is proved before `new` returns; where
/// it cannot be had, `new` panics with `BLOCKED[read-only-dir]` instead of
/// letting a test run without the failure it is about.
///
/// Entries that already exist stay readable, and what is inside a
/// subdirectory can still change.
///
/// A test killed while it holds the guard leaves an immutable directory,
/// which `chattr -i` (Linux) or `chflags nouchg` (macOS) releases.
#[derive(Debug)]
pub struct ReadOnlyDir {
    path: PathBuf,
    mode: u32,
    immutable: bool,
}

impl ReadOnlyDir {
    /// Make `dir` read-only.
    pub fn new(dir: &Path) -> Self {
        let blocked = |what: &str, e: std::io::Error| -> ! {
            panic!("BLOCKED[read-only-dir]: {what} {}: {e}", dir.display())
        };
        let mode = std::fs::metadata(dir)
            .unwrap_or_else(|e| blocked("cannot inspect", e))
            .permissions()
            .mode();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o222))
            .unwrap_or_else(|e| blocked("cannot clear the write bits of", e));
        let mut guard = Self {
            path: dir.to_path_buf(),
            mode,
            immutable: false,
        };
        if guard.accepts_an_entry() {
            // Mode bits do not bind this user: root, or its equivalent.
            crate::sys::set_immutable(dir, true)
                .unwrap_or_else(|e| blocked("cannot make immutable", e));
            guard.immutable = true;
            if guard.accepts_an_entry() {
                drop(guard);
                panic!(
                    "BLOCKED[read-only-dir]: {} still accepts new entries",
                    dir.display()
                );
            }
        }
        guard
    }

    fn accepts_an_entry(&self) -> bool {
        let probe = self.path.join(".read-only-probe");
        let created = std::fs::File::create(&probe).is_ok();
        if created {
            let _ = std::fs::remove_file(&probe);
        }
        created
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Give the directory its earlier mode back. The same as dropping the
    /// guard; for a test that goes on to change the directory.
    pub fn restore(self) {}
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let mut result = Ok(());
        if self.immutable {
            result = crate::sys::set_immutable(&self.path, false);
        }
        let result = result.and_then(|()| {
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode))
        });
        // A directory left read-only would make the sandbox unremovable.
        if let Err(e) = result {
            let message = format!("cannot make {} writable again: {e}", self.path.display());
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_cannot_be_added_or_removed_until_it_is_restored() {
        let sandbox = crate::TestSandbox::new();
        let dir = sandbox.work().join("held");
        std::fs::create_dir_all(dir.join("child")).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        let before = std::fs::metadata(&dir).unwrap().permissions().mode();

        let guard = ReadOnlyDir::new(&dir);
        let denied = std::io::ErrorKind::PermissionDenied;
        let kind = |r: std::io::Result<()>| r.unwrap_err().kind();
        assert_eq!(kind(std::fs::write(dir.join("new"), "x")), denied);
        assert_eq!(kind(std::fs::remove_file(dir.join("file"))), denied);
        assert_eq!(kind(std::fs::remove_dir(dir.join("child"))), denied);
        assert_eq!(
            kind(std::fs::rename(dir.join("file"), dir.join("moved"))),
            denied
        );
        // What is inside a subdirectory is not held.
        std::fs::write(dir.join("child/inner"), "x").unwrap();
        assert_eq!(std::fs::read(dir.join("file")).unwrap(), b"x");

        guard.restore();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode(),
            before
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
