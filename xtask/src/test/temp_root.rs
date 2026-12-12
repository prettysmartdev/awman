//! Short, private roots for macOS guest control sockets.
use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};

pub(crate) const APPLE_SOCKET_LIMIT: usize = 103;

/// The longest guest-driver socket after the runner and VM state roots are
/// created. Check the canonical path because macOS resolves /tmp to /private/tmp.
pub(crate) fn guest_socket_len(root: &Path) -> Result<usize> {
    let canonical = root.canonicalize()?;
    Ok(guest_socket_len_at(&canonical))
}

fn guest_socket_len_at(canonical: &Path) -> usize {
    canonical
        .join("r-XXXXXX/tmp/g-XXXXXXXX/s/run/agent/00000000000000000000000000000000.control.sock")
        .as_os_str()
        .as_encoded_bytes()
        .len()
}

/// Kit-run supplies TMPROOT directly to the tests, so the generic runner's
/// r-*/tmp nesting is absent. Include the separator in the declared suffix.
pub(crate) const KIT_SOCKET_SUFFIX_BYTES: usize = 69;
#[cfg(unix)]
pub(crate) fn kit_guest_socket_len(root: &Path) -> Result<usize> {
    Ok(root.canonicalize()?.as_os_str().as_encoded_bytes().len() + KIT_SOCKET_SUFFIX_BYTES)
}

/// Longest guest-driver socket path the platform accepts (sun_path less NUL).
#[cfg(unix)]
pub(crate) const PLATFORM_SOCKET_LIMIT: usize = if cfg!(target_os = "macos") {
    APPLE_SOCKET_LIMIT
} else {
    107
};

/// Parent of the default short private roots. `/tmp` on Unix: macOS's
/// ambient `/var/folders/.../T` is too long for guest sockets.
pub(crate) fn short_parent() -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

/// Create a private (0700) directory `<parent>/<prefix>XXXXXX`. The one
/// place a short private root is allocated: the test runner, the Apple
/// guest root and the native kit roots all use it or its parent.
pub(crate) fn private_root(parent: &Path, prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).rand_bytes(6);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

/// Why an explicitly configured root cannot hold the runner's private roots
/// and guest sockets, or `None` when it can.
pub(crate) fn explicit_root_defect(root: &Path) -> Option<String> {
    if !root.is_absolute() {
        return Some("not an absolute path".into());
    }
    match std::fs::metadata(root) {
        Err(e) => return Some(format!("not usable: {e}")),
        Ok(m) if !m.is_dir() => return Some("not a directory".into()),
        Ok(_) => {}
    }
    if let Err(e) = tempfile::Builder::new().prefix(".w").tempfile_in(root) {
        return Some(format!("not writable: {e}"));
    }
    #[cfg(unix)]
    match guest_socket_len(root) {
        Ok(n) if n > PLATFORM_SOCKET_LIMIT => {
            return Some(format!(
                "too long: its guest socket would be {n} bytes (limit {PLATFORM_SOCKET_LIMIT})"
            ))
        }
        Ok(_) => {}
        Err(e) => return Some(format!("not resolvable: {e}")),
    }
    None
}

/// Where the test runner allocates its private root. An explicit
/// `AWMAN_TEST_TMPROOT` is honoured, but an invalid one is reported and never
/// replaced by a default. Without it: `/tmp` on macOS whatever the ambient
/// `TMPDIR`; elsewhere the ambient temp directory while its guest sockets
/// fit, else `/tmp`.
pub(crate) fn runner_parent(explicit: Option<&std::ffi::OsStr>, ambient: &Path) -> Result<PathBuf> {
    if let Some(root) = explicit {
        let root = PathBuf::from(root);
        if let Some(why) = explicit_root_defect(&root) {
            anyhow::bail!(
                "BLOCKED[tempdir]: AWMAN_TEST_TMPROOT={} is {why}",
                root.display()
            );
        }
        return Ok(root);
    }
    if cfg!(target_os = "macos") {
        return Ok(short_parent());
    }
    #[cfg(unix)]
    {
        let fits = guest_socket_len(ambient).is_ok_and(|n| n <= PLATFORM_SOCKET_LIMIT);
        if !fits {
            return Ok(short_parent());
        }
    }
    Ok(ambient.to_path_buf())
}

/// A job-owned short private root under `/tmp` whose guest sockets fit this
/// platform. CI's `$RUNNER_TEMP` is too deep for Linux guest sockets too.
#[cfg(unix)]
pub(crate) fn short_job_root() -> Result<tempfile::TempDir> {
    let root = private_root(&short_parent(), "a.")?;
    let length = guest_socket_len(root.path())?;
    ensure!(
        length <= PLATFORM_SOCKET_LIMIT,
        "test socket would be {length} bytes (limit {PLATFORM_SOCKET_LIMIT}) under {}; use a shorter private /tmp",
        root.path().canonicalize()?.display()
    );
    Ok(root)
}

pub(crate) fn short_apple_root() -> Result<tempfile::TempDir> {
    let root = private_root(Path::new("/tmp"), "a.")?;
    let length = guest_socket_len(root.path())?;
    ensure!(
        length <= APPLE_SOCKET_LIMIT,
        "Apple test socket would be {length} bytes (limit {APPLE_SOCKET_LIMIT}) under {}; use a shorter private /tmp mount",
        root.path().canonicalize()?.display()
    );
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn short_root_has_room_for_the_canonical_guest_socket() {
        let root = short_apple_root().unwrap();
        assert!(root.path().starts_with("/tmp"));
        assert!(guest_socket_len(root.path()).unwrap() <= APPLE_SOCKET_LIMIT);
        assert_eq!(
            guest_socket_len_at(Path::new("/private/tmp/a.123456")),
            APPLE_SOCKET_LIMIT
        );
        assert!(
            guest_socket_len_at(Path::new("/private/tmp/awman-test.123456")) > APPLE_SOCKET_LIMIT
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(root.path()).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    #[cfg(unix)]
    fn job_root_is_accepted_as_an_explicit_tmproot() {
        let root = short_job_root().unwrap();
        assert_eq!(explicit_root_defect(root.path()), None);
        let deep = root.path().join("home/runner/work/_temp/a-70b6775197d1");
        std::fs::create_dir_all(&deep).unwrap();
        assert!(explicit_root_defect(&deep).is_some_and(|why| why.starts_with("too long")));
    }
}
