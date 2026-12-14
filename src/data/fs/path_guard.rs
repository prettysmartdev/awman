//! Shared path-escape validation (Layer 0).
//!
//! `validate_under_root` generalizes the canonicalize-with-fallback +
//! `starts_with` check that `context_dirs::validate_context_path` previously
//! hardcoded to `~/.awman/context/`. Any accessor that resolves a
//! user-influenced sub-path (a task slug, a context slug) under a fixed
//! root uses this to guarantee the resolved path cannot escape the root via
//! `..` or a crafted component.

use std::path::{Component, Path, PathBuf};

use crate::data::error::DataError;

/// Reject a symlink at a managed path, including a dangling symlink.
/// Missing paths are allowed so create-if-missing callers can use this guard.
pub fn ensure_not_symlinked(path: &Path) -> Result<(), DataError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(DataError::InvalidPath {
            path: path.into(),
            reason: "must not be a symlink".into(),
        }),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DataError::io(path, e)),
    }
}

/// Verify that `resolved` stays under `root`. Both are resolved with
/// [`canonicalize_lenient`], so the check holds for not-yet-created
/// directories as well as existing ones.
///
/// Returns `DataError::InvalidPath { path: resolved, reason }` when `resolved`
/// escapes `root`.
pub fn validate_under_root(root: &Path, resolved: &Path, reason: &str) -> Result<(), DataError> {
    let canonical_root = canonicalize_lenient(root);
    let canonical_resolved = canonicalize_lenient(resolved);
    if !canonical_resolved.starts_with(&canonical_root) {
        return Err(DataError::InvalidPath {
            path: resolved.to_path_buf(),
            reason: reason.to_string(),
        });
    }
    Ok(())
}

/// A host-owned directory (HOME, the data home, the temporary directory, or a
/// directory beneath one) spelled as a trusted base (design.md "Host settings
/// delivery"): the source is resolved once, so system aliases (macOS `/var`, a
/// symlinked `/home`) or a relocated data home never reach the anchored
/// no-follow readers below it in another spelling. Readers walk every
/// component with no-follow and never canonicalize again; [`Self::beneath`]
/// extends the spelling lexically, so a link below the base is refused when it
/// is opened rather than followed.
///
/// Resolved through the deepest existing ancestor on Unix, where the anchored
/// readers run. Windows keeps the lexical path (its canonical form is a
/// verbatim `\\?\` path, and its portable reader canonicalizes for itself).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrustedBase(PathBuf);

impl TrustedBase {
    /// Resolve a host-owned directory at its source.
    pub fn resolve(lexical: &Path) -> Self {
        Self(if cfg!(unix) {
            canonicalize_lenient(lexical)
        } else {
            lexical.to_path_buf()
        })
    }

    /// A directory or file beneath this base, in the same trusted spelling.
    /// (`join`, through `Deref`, gives a plain path for every other use.)
    pub fn beneath(&self, relative: impl AsRef<Path>) -> TrustedBase {
        TrustedBase(self.0.join(relative))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl std::ops::Deref for TrustedBase {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TrustedBase {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl From<TrustedBase> for PathBuf {
    fn from(base: TrustedBase) -> PathBuf {
        base.0
    }
}

impl From<&TrustedBase> for PathBuf {
    fn from(base: &TrustedBase) -> PathBuf {
        base.0.clone()
    }
}

/// Canonicalize as much of `path` as exists on disk.
///
/// `std::fs::canonicalize` fails outright when the leaf does not exist yet, and
/// the previous fallback — treating the whole path lexically — compared a
/// symlink-resolved root against an unresolved child. Wherever the root sits
/// behind a symlink (macOS resolves `/var/folders/...` to
/// `/private/var/folders/...`) that made a perfectly contained path look like
/// an escape.
///
/// So canonicalize the deepest existing ancestor, then re-apply the trailing
/// components lexically. Those components do not exist, so none of them can be
/// a symlink and resolving them lexically cannot hide a traversal — a trailing
/// `..` pops a directory exactly as the kernel would.
pub(crate) fn canonicalize_lenient(path: &Path) -> PathBuf {
    // Walk up to the deepest existing ancestor, collecting what we skip past.
    let mut tail: Vec<Component<'_>> = Vec::new();
    let mut cursor = path;
    let base = loop {
        if let Ok(canonical) = std::fs::canonicalize(cursor) {
            break canonical;
        }
        let mut components = cursor.components();
        let Some(last) = components.next_back() else {
            // Nothing exists anywhere along the path, so keep it lexical.
            break PathBuf::new();
        };
        tail.push(last);
        cursor = components.as_path();
    };

    let mut resolved = base;
    for component in tail.into_iter().rev() {
        match component {
            Component::CurDir => {}
            // `pop` at the root is a no-op, matching the kernel's `/.. == /`.
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

/// Whether `root` overlaps a protected host location: awman's data and
/// config homes or a credential directory under the user's home. The rule is
/// bidirectional, like settings mounts: a protected location and every one of
/// its ancestors are refused. Missing protected leaves are still resolved
/// through symlinks.
pub fn protected_root(root: &Path, env: &crate::data::config::env::EnvSnapshot) -> bool {
    let mut protected = vec![];
    if let Some(home) = env.home_dir() {
        protected.extend(
            crate::data::config::agent_definition::HOST_DIR_DENY_LIST
                .iter()
                .map(|dir| home.join(dir)),
        );
    }
    if let Ok(data) = super::data_paths::data_home(env) {
        protected.push(data.into());
    }
    if let Ok(config) = super::data_paths::config_home(env) {
        protected.push(config);
    }
    protected
        .iter()
        .map(|p| canonicalize_lenient(p))
        .any(|p| root.starts_with(&p) || p.starts_with(root))
}
