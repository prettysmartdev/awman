//! aw manifest forks kept per worktree. Only a fork's `.toml` and `.lock`
//! are stored, under names awman assigns; a kept fork is selected explicitly
//! and reviewed like any other manifest an agent could have written.
use super::private_files::{create_private_dir, create_private_file_new, lock_private_exclusive};
use crate::data::error::DataError;
use std::{
    io::Write,
    path::{Path, PathBuf},
};

/// Where a worktree's kept forks are mounted, read-only, outside every
/// directory the agent is given.
pub const GUEST: &str = "/opt/awman/aw-forks";
/// Most forks kept for one worktree; keeping another drops the oldest.
pub const CAP: usize = 20;

/// The store of the worktree at `worktree` (its host path as mounted).
pub fn dir(data_home: &Path, worktree: &Path) -> PathBuf {
    let path = worktree
        .canonicalize()
        .unwrap_or_else(|_| worktree.to_owned());
    data_home
        .join("aw-forks")
        .join(super::hash::sha256_hex(path.to_string_lossy().as_bytes()))
}

/// `name` as `(base, n)` when it is `<base>-fork-<n>`. An agent chose the
/// base and awman prints it, so only plain file-name characters count.
pub fn parts(name: &str) -> Option<(&str, u32)> {
    let (base, n) = name.rsplit_once("-fork-")?;
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    (name.len() <= 64 && base.starts_with(|c: char| c.is_ascii_alphanumeric())).then_some(())?;
    (base.chars().all(plain) && n.chars().all(|c| c.is_ascii_digit())).then_some(())?;
    Some((base, n.parse().ok()?))
}

/// The kept fork names, oldest first.
pub fn list(store: &Path) -> Vec<String> {
    let mut found: Vec<_> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry
                .file_name()
                .to_str()?
                .strip_suffix(".toml")?
                .to_owned();
            let (_, n) = parts(&name)?;
            Some((entry.metadata().ok()?.modified().ok()?, n, name))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, _, name)| name).collect()
}

/// Keep one fork pair made as `made` (aw's own name for it) and return the
/// name it is kept under: the next free number for its base in this store.
pub fn keep(store: &Path, made: &str, manifest: &[u8], lock: &[u8]) -> Result<String, DataError> {
    let (base, _) =
        parts(made).ok_or_else(|| DataError::Other(format!("{made:?} is not a fork name")))?;
    create_private_dir(store.parent().unwrap_or(store))?;
    create_private_dir(store)?;
    let _held = lock_private_exclusive(&store.with_extension("store-lock"), || Ok(()))?;
    let kept = list(store);
    let next = kept
        .iter()
        .filter_map(|name| parts(name).filter(|(b, _)| *b == base).map(|(_, n)| n))
        .max()
        .map_or(1, |n| n + 1);
    let name = format!("{base}-fork-{next}");
    // The lock first: a manifest is only ever listed with its lock in place.
    // One left without its manifest by an interrupted keep is replaced.
    let _ = std::fs::remove_file(store.join(format!("{name}.lock")));
    for (extension, bytes) in [("lock", lock), ("toml", manifest)] {
        let path = store.join(format!("{name}.{extension}"));
        create_private_file_new(&path)?
            .write_all(bytes)
            .map_err(|e| DataError::io(&path, e))?;
    }
    for old in kept.iter().take((kept.len() + 1).saturating_sub(CAP)) {
        for extension in ["toml", "lock"] {
            let _ = std::fs::remove_file(store.join(format!("{old}.{extension}")));
        }
    }
    Ok(name)
}

/// Forget the forks in `store`, whose worktree no longer exists.
pub fn remove(store: &Path) -> Result<(), DataError> {
    let _ = std::fs::remove_file(store.with_extension("store-lock"));
    super::agent_profiles::remove_tree(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_assigned_per_base_and_the_oldest_is_dropped_at_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let store = dir(root.path(), &work);
        assert_ne!(store, dir(root.path(), root.path()));
        // aw numbers from 1 in every fresh home; awman assigns the kept name.
        for expected in ["workspace-fork-1", "workspace-fork-2"] {
            assert_eq!(
                keep(&store, "workspace-fork-1", b"m", b"l").unwrap(),
                expected
            );
        }
        assert_eq!(
            keep(&store, "team-fork-7", b"m", b"l").unwrap(),
            "team-fork-1"
        );
        for not_a_fork in ["default", "x;$(id);-fork-1", "-fork-1", "a-fork-+1"] {
            assert!(keep(&store, not_a_fork, b"m", b"l").is_err());
        }
        std::fs::write(store.join("team-fork-2.lock"), b"interrupted").unwrap();
        assert_eq!(
            keep(&store, "team-fork-1", b"m", b"l").unwrap(),
            "team-fork-2"
        );
        std::fs::remove_file(store.join("team-fork-2.toml")).unwrap();
        assert_eq!(
            std::fs::read(store.join("workspace-fork-2.lock")).unwrap(),
            b"l"
        );
        for _ in 0..CAP {
            keep(&store, "workspace-fork-1", b"m", b"l").unwrap();
        }
        let kept = list(&store);
        assert_eq!(kept.len(), CAP);
        assert!(!kept.contains(&"workspace-fork-1".to_owned()));
        assert!(!store.join("workspace-fork-1.lock").exists());
        assert!(kept.contains(&format!("workspace-fork-{}", CAP + 2)));
        remove(&store).unwrap();
        assert!(!store.exists() && list(&store).is_empty());
        remove(&store).unwrap();
    }
}
