//! Take back what an unfinished merge did to the files of a checkout.
//!
//! `read-tree` writes one file after the other and reports a failure at the end,
//! when others are written already. The live index still has the old entries
//! then, so all that has to go back are the files. awman notes what is at each
//! path before the merge, and afterwards changes only what is different *and*
//! what the merge has written: another change was made by someone else.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;

use super::{cause, io, io_at, parents, path_from_git_bytes, Change, Merge, Result, NOTHING};
use crate::data::fs::work_tree::{FileStat, WorkTree, WorkTreeEntry};
use crate::engine::error::EngineError;
use crate::engine::git::live_commit::nul_joined;
use crate::engine::git::nested::display;

#[cfg(all(test, unix))]
mod tests;

/// What is at a path of the work tree.
#[derive(PartialEq, Eq)]
pub(super) enum Seen {
    File(FileStat),
    Link(Vec<u8>),
    Directory { empty: bool },
    Absent,
}

/// What was at the paths of a merge before it.
pub(super) struct Before {
    paths: BTreeMap<Vec<u8>, Place>,
    /// The paths, and the directories above them, that were no directories.
    no_directories: BTreeSet<Vec<u8>>,
}

struct Place {
    seen: Seen,
    /// Whether the index has an entry to restore the file from.
    tracked: bool,
}

impl Before {
    /// Whether `now` is what was at `path`, with the same times.
    pub(super) fn is(&self, path: &[u8], now: &Seen) -> bool {
        self.paths.get(path).is_some_and(|place| place.seen == *now)
    }
}

pub(super) fn look(root: &WorkTree, path: &[u8]) -> Result<Seen> {
    let relative = path_from_git_bytes(path);
    if let Some(stat) = root.stat_file(&relative).map_err(io_at(path))? {
        return Ok(Seen::File(stat));
    }
    Ok(match root.entry(&relative).map_err(io_at(path))? {
        WorkTreeEntry::Link(target) => Seen::Link(target),
        WorkTreeEntry::Directory { empty } => Seen::Directory { empty },
        WorkTreeEntry::File { .. } | WorkTreeEntry::Absent => Seen::Absent,
    })
}

impl Merge<'_> {
    /// Note what is at the changed paths, and at those of a conflict, which can
    /// be written although they don't change.
    pub(super) fn before<'p>(
        &self,
        changes: &'p [Change],
        conflicts: impl Iterator<Item = &'p Vec<u8>>,
    ) -> Result<Before> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let mut paths = BTreeMap::new();
        let mut no_directories = BTreeSet::new();
        let changed = changes.iter().map(|c| (&c.path, c.old_mode != NOTHING));
        for (path, tracked) in conflicts.map(|path| (path, true)).chain(changed) {
            let seen = look(&root, path)?;
            for parent in parents(path) {
                if !no_directories.contains(parent)
                    && !matches!(look(&root, parent)?, Seen::Directory { .. })
                {
                    no_directories.insert(parent.to_vec());
                }
            }
            if !matches!(seen, Seen::Directory { .. }) {
                no_directories.insert(path.clone());
            }
            paths.insert(path.clone(), Place { seen, tracked });
        }
        Ok(Before {
            paths,
            no_directories,
        })
    }

    /// Bring the files back to `before`, because of `reason`. The merge was to
    /// `tree`, the saved index is the one from before, and the live one is still
    /// locked and unchanged.
    pub(super) fn undo(&self, before: &Before, tree: &str, reason: &str) -> EngineError {
        let files = match self.restore(before, tree) {
            Ok(left) if left.is_empty() => {
                ", and the tracked files are as they were (an ignored file that the merge \
                 replaced is not restored)"
                    .to_owned()
            }
            Ok(left) => {
                let left: Vec<_> = left.iter().map(|path| display(path).to_string()).collect();
                format!(
                    ", but these files in {} were changed meanwhile or could not be taken back, \
                     and are left as they are: {}",
                    self.checkout.root().display(),
                    left.join(", ")
                )
            }
            Err(error) => format!(
                ", but the files in {} may still have the result of the merge or a part of it \
                 ({})",
                self.checkout.root().display(),
                cause(&error)
            ),
        };
        EngineError::Git(format!("nothing was merged{files}: {reason}"))
    }

    /// The paths that are not as they were, although this tried it.
    fn restore(&self, before: &Before, tree: &str) -> Result<BTreeSet<Vec<u8>>> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let mut left = BTreeSet::new();
        let mut touched = Vec::new();
        let mut files = Vec::new();
        for (path, was) in &before.paths {
            let now = look(&root, path)?;
            if now != was.seen {
                touched.push((path.as_slice(), was));
                if matches!(now, Seen::File(_) | Seen::Link(_)) {
                    files.push(path.as_slice());
                }
            }
        }

        if !files.is_empty() {
            let merged = self.checkout.export(tree, &files)?;
            let merged = WorkTree::open(&merged).map_err(io)?;
            for path in files {
                let written = is_part_of(&root, &merged, path).map_err(io_at(path))?;
                let file = self.checkout.root().join(path_from_git_bytes(path));
                if !written || fs::remove_file(file).is_err() {
                    left.insert(path.to_vec());
                }
            }
        }
        // The deepest ones first.
        for path in before.no_directories.iter().rev() {
            if look(&root, path)? == (Seen::Directory { empty: true }) {
                let _ = fs::remove_dir(self.checkout.root().join(path_from_git_bytes(path)));
            }
        }

        self.checkout.restore_index(SAVED)?;
        let mut missing: Vec<&[u8]> = Vec::new();
        for (path, was) in touched {
            match &was.seen {
                Seen::File(_) | Seen::Link(_) if was.tracked && !left.contains(path) => {
                    missing.push(path);
                }
                // One of a submodule, or an untracked one.
                Seen::Directory { empty: true } if look(&root, path)? == Seen::Absent => {
                    let directory = self.checkout.root().join(path_from_git_bytes(path));
                    if fs::create_dir_all(directory).is_err() {
                        left.insert(path.to_vec());
                    }
                }
                _ => {}
            }
        }
        if !missing.is_empty() {
            // Writes over nothing. What it could not write is found next.
            let args = ["checkout-index", "--ignore-skip-worktree-bits"];
            let args = [&args[..], &["-z", "--stdin", "-q"]].concat();
            self.checkout.run_on_files(&args, &nul_joined(&missing))?;
            left.extend(self.checkout.unequal(&missing)?);
        }
        Ok(left)
    }
}

/// The name of the private index from before the files change.
pub(super) const SAVED: &str = "saved";

/// Whether the file at `path` is the one in `merged`, or the beginning of it: a
/// full disk or a killed Git leaves a part. Nothing gets lost with such a file.
fn is_part_of(root: &WorkTree, merged: &WorkTree, path: &[u8]) -> std::io::Result<bool> {
    let path = path_from_git_bytes(path);
    Ok(match (root.entry(&path)?, merged.entry(&path)?) {
        (WorkTreeEntry::Link(now), WorkTreeEntry::Link(merged)) => now == merged,
        (WorkTreeEntry::File { file: now, .. }, WorkTreeEntry::File { file: merged, .. }) => {
            let (mut found, mut whole) = (Vec::new(), Vec::new());
            let size = now.metadata()?.len();
            if size > merged.metadata()?.len() {
                return Ok(false);
            }
            // One byte more, in case the file grows.
            now.take(size + 1).read_to_end(&mut found)?;
            merged.take(size + 1).read_to_end(&mut whole)?;
            whole.starts_with(&found)
        }
        _ => false,
    })
}
