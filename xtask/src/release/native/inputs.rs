//! Shared preparation of pinned native inputs (WI 0140 §2.2).
//!
//! One place decides that a pinned fixture or predecessor is usable: its
//! digest equals the reviewed pin, it is a regular file (never a link), and a
//! predecessor (`previous-release/*`) is owner-executable. The local launch,
//! the SSH supervisor's `fixture` command and `kit-run` all apply the same
//! rule before an upgrade test can start, so a predecessor staged without its
//! execute bit is refused early instead of failing inside the test.

use super::super::error::{Step, Stop};
use super::super::plan::Download;
use super::super::util::{private_dir, sha256_file};
use std::path::{Path, PathBuf};

/// Mode given to a staged predecessor (owner read/write/execute only).
pub const PREDECESSOR_MODE: u32 = 0o700;
/// Mode given to every other staged pinned input.
pub const FIXTURE_MODE: u32 = 0o600;

/// `previous-release:<triple>` is the upgrade test's predecessor.
pub fn is_predecessor(d: &Download) -> bool {
    d.id.starts_with("previous-release:")
}

/// Why a pinned file cannot be used, or `None` when it can. Shared with
/// `kit-run`, which has no `Download` (it reads the kit's own record).
pub fn pinned_defect(path: &Path, sha256: &str, executable: bool) -> Option<String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => return Some(format!("{} is missing: {e}", path.display())),
    };
    if !meta.file_type().is_file() {
        return Some(format!("{} is not a regular file", path.display()));
    }
    match sha256_file(path) {
        Ok(d) if d == sha256 => {}
        Ok(d) => {
            return Some(format!(
                "{} has digest {d}, not the reviewed pin {sha256}",
                path.display()
            ))
        }
        Err(e) => return Some(format!("{}: {e:#}", path.display())),
    }
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o100 == 0 {
            return Some(format!("{} is not executable by its owner", path.display()));
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    None
}

/// Digest equals the reviewed pin, regular file, and (for a predecessor)
/// owner-executable.
pub fn verify_pinned(path: &Path, d: &Download) -> Step {
    match pinned_defect(path, &d.sha256, is_predecessor(d)) {
        None => Ok(()),
        Some(why) => Err(Stop::new(
            "native-result-invalid",
            format!("pinned input {}: {why}", d.id),
        )),
    }
}

/// Copy a verified pinned input to `fixtures_root/<d.file>`; a predecessor
/// gets mode 0700, anything else 0600. The copy is verified again (digest
/// and mode) before its path is returned.
pub fn stage_pinned(src: &Path, d: &Download, fixtures_root: &Path) -> Step<PathBuf> {
    if d.file.is_empty()
        || Path::new(&d.file).is_absolute()
        || Path::new(&d.file)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(Stop::new(
            "manifest-stale",
            format!("pinned input {} has an unsafe file name {:?}", d.id, d.file),
        ));
    }
    match pinned_defect(src, &d.sha256, false) {
        None => {}
        Some(why) => {
            return Err(Stop::new(
                "state-corrupt",
                format!("cached pinned input {}: {why}", d.id),
            ))
        }
    }
    let to = fixtures_root.join(&d.file);
    if let Some(p) = to.parent() {
        let mut dir = fixtures_root.to_path_buf();
        private_dir(&dir)?;
        for c in p
            .strip_prefix(fixtures_root)
            .unwrap_or(Path::new(""))
            .components()
        {
            dir.push(c);
            private_dir(&dir)?;
        }
    }
    std::fs::copy(src, &to).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_predecessor(d) {
            PREDECESSOR_MODE
        } else {
            FIXTURE_MODE
        };
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode))
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
    }
    verify_pinned(&to, d)?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(id: &str, file: &str, bytes: &[u8]) -> Download {
        Download {
            id: id.into(),
            file: file.into(),
            sha256: crate::release::util::sha256(bytes),
            url: "https://example.invalid/x".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_predecessor_is_executable_and_matches_its_pin() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("cache");
        std::fs::write(&src, b"old awman").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o600)).unwrap();
        let d = download(
            "previous-release:x86_64-unknown-linux-musl",
            "previous-release/x86_64-unknown-linux-musl/awman-linux-amd64",
            b"old awman",
        );
        assert!(is_predecessor(&d));
        let staged = stage_pinned(&src, &d, &tmp.path().join("fixtures")).unwrap();
        let mode = std::fs::metadata(&staged).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, PREDECESSOR_MODE);
        verify_pinned(&staged, &d).unwrap();

        // The audit-script defect: right bytes, no execute bit.
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = verify_pinned(&staged, &d).unwrap_err();
        assert!(err.message.contains("not executable"), "{err}");

        let fixture = download("fixture:alpine", "oci/alpine.tar", b"layer");
        std::fs::write(&src, b"layer").unwrap();
        let staged = stage_pinned(&src, &fixture, &tmp.path().join("fixtures")).unwrap();
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            FIXTURE_MODE
        );
    }

    #[test]
    fn a_wrong_digest_link_or_unsafe_name_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("cache");
        std::fs::write(&src, b"tampered").unwrap();
        let d = download(
            "previous-release:aarch64-apple-darwin",
            "previous-release/aarch64-apple-darwin/awman-macos-arm64",
            b"reviewed",
        );
        let err = stage_pinned(&src, &d, &tmp.path().join("f")).unwrap_err();
        assert!(err.message.contains("not the reviewed pin"), "{err}");
        assert!(pinned_defect(&src, &d.sha256, true).is_some());
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&src, &link).unwrap();
            assert!(
                pinned_defect(&link, &crate::release::util::sha256(b"tampered"), false)
                    .unwrap()
                    .contains("not a regular file")
            );
        }
        let mut bad = download("fixture:x", "../escape", b"tampered");
        assert_eq!(
            stage_pinned(&src, &bad, &tmp.path().join("f"))
                .unwrap_err()
                .code,
            "manifest-stale"
        );
        bad.file = "/abs".into();
        assert!(stage_pinned(&src, &bad, &tmp.path().join("f")).is_err());
    }
}
