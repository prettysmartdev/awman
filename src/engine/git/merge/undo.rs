//! Take back what an unfinished merge did to a checkout.
//!
//! `read-tree` writes one file after the other and reports a failure at the end,
//! when others are written already. The reason can be a full disk, on which no
//! further Git command works. So awman prepares everything before the files
//! change ([`Merge::keep`]): it lets Git write the new files to a private
//! directory first, which also shows which paths change, and keeps the old
//! files as hard links. Afterwards it needs neither Git nor space to compare
//! each path with both, and to put the old file back where the merge has
//! written. Another change was made by someone else, and stays.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::{
    cause, checked, io, io_at, nul_joined, nul_separated, parents, path_from_git_bytes,
    path_to_git_bytes, Merge, Result, SUBMODULE,
};
use crate::data::fs::work_tree::{FileStat, WorkTree, WorkTreeEntry};
use crate::engine::error::EngineError;
use crate::engine::git::nested::display;

#[cfg(all(test, unix))]
mod tests;

/// The names of the private index from before the merge, and of the one that
/// the merge has published.
pub(super) const SAVED: &str = "saved";
pub(super) const MERGED: &str = "merged-index";

/// Space for the Git commands and the index of [`Merge::take_back`].
const RESERVE: usize = 1 << 20;

/// A disk with less space is called full. It has to be more than what the
/// failed command has freed.
const PROBE: usize = 256 << 10;

/// What is at a path of the work tree.
#[derive(PartialEq, Eq)]
pub(super) enum Seen {
    File(FileStat),
    Link(Vec<u8>),
    Directory { empty: bool },
    Absent,
}

/// What was at the paths of a merge before it, and what it writes there.
pub(super) struct Kept {
    places: BTreeMap<Vec<u8>, Place>,
    /// The paths, and the directories above them, that were no directories.
    no_directories: BTreeSet<Vec<u8>>,
    /// The files of the merge.
    merged: PathBuf,
    /// The old files. It is in the Git directory, which is usually on the same
    /// file system as the work tree.
    directory: tempfile::TempDir,
}

struct Place {
    seen: Seen,
    /// The old file.
    copy: Option<PathBuf>,
}

impl Kept {
    /// Whether `now` is what was at `path`, with the same times.
    pub(super) fn is(&self, path: &[u8], now: &Seen) -> bool {
        let place = self.places.get(path);
        place.is_some_and(|place| place.seen == *now)
    }
}

/// The paths that are not as they were after a take-back.
#[derive(Default)]
struct Left {
    /// Something else is there: another change, or one that can't be removed.
    changed: BTreeSet<Vec<u8>>,
    /// Nothing is there, or something in place of a directory above.
    missing: BTreeSet<Vec<u8>>,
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
    /// Prepare for [`Self::undo`] and [`Self::take_back`], before the change of
    /// the files from `HEAD` to `tree`. The files of a conflict can be written
    /// although they don't change. The saved index is the one of the files.
    pub(super) fn keep<'p>(
        &self,
        tree: &str,
        conflicts: impl Iterator<Item = &'p Vec<u8>>,
    ) -> Result<Kept> {
        let before = self.entries(self.checkout.root())?;
        let merged = self.checkout.private_directory("merged-files")?;
        let args = ["read-tree", "-um", &self.head, tree];
        checked("read-tree", self.checkout.run_in(&merged, &args, b"")?)?;
        let after = self.entries(&merged)?;

        let mut paths: BTreeSet<Vec<u8>> = conflicts.cloned().collect();
        let marked = |path: &&Vec<u8>| {
            after
                .get(*path)
                .is_some_and(|e| e[0].eq_ignore_ascii_case(&b'S'))
        };
        let marked: Vec<_> = paths.iter().filter(marked).map(Vec::as_slice).collect();
        if !marked.is_empty() {
            let args = ["checkout-index", "--ignore-skip-worktree-bits"];
            let args = [&args[..], &["-z", "--stdin"]].concat();
            let input = nul_joined(&marked);
            let output = self.checkout.run_in(&merged, &args, &input)?;
            checked("checkout-index", output)?;
        }
        self.checkout.restore_index(SAVED)?;
        // Also those that only a sparse checkout adds or removes.
        let differ = |path: &&Vec<u8>| before.get(*path) != after.get(*path);
        paths.extend(before.keys().chain(after.keys()).filter(differ).cloned());

        // `read-tree` also removes ignored files in the way of a new one.
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let mut in_the_way = Vec::new();
        for path in &paths {
            for parent in parents(path) {
                if matches!(look(&root, parent)?, Seen::File(_) | Seen::Link(_)) {
                    in_the_way.push(parent.to_vec());
                }
            }
            let submodule = |entry: &Vec<u8>| entry[2..].starts_with(SUBMODULE.as_bytes());
            if after.get(path).is_some_and(|entry| !submodule(entry))
                && look(&root, path)? == (Seen::Directory { empty: false })
            {
                below(self.checkout.root(), path, &mut in_the_way)?;
            }
        }
        paths.extend(in_the_way);
        // For a file with another mark, the index would not learn the new time.
        let link = |path: &[u8]| before.get(path).is_none_or(|entry| entry[0] == b'H');
        self.keep_files(&root, paths, link, merged)
    }

    fn keep_files(
        &self,
        root: &WorkTree,
        paths: BTreeSet<Vec<u8>>,
        link: impl Fn(&[u8]) -> bool,
        merged: PathBuf,
    ) -> Result<Kept> {
        let directory = tempfile::Builder::new()
            .prefix("awman-merge-")
            .tempdir_in(self.checkout.git_dir())
            .map_err(io)?;
        let mut copies = BTreeMap::new();
        for (number, path) in paths.iter().enumerate() {
            if matches!(look(root, path)?, Seen::File(_)) {
                let copy = directory.path().join(number.to_string());
                let relative = path_from_git_bytes(path);
                let kept = root.keep_file(&relative, &copy, link(path));
                kept.map_err(io_at(path))?;
                copies.insert(path.clone(), copy);
            }
        }
        // Only now, as a new link changes a time of the file.
        let mut places = BTreeMap::new();
        let mut no_directories = BTreeSet::new();
        for path in paths {
            for path in parents(&path).chain([path.as_slice()]) {
                if !no_directories.contains(path)
                    && !matches!(look(root, path)?, Seen::Directory { .. })
                {
                    no_directories.insert(path.to_vec());
                }
            }
            let seen = look(root, &path)?;
            let copy = copies.remove(&path);
            places.insert(path, Place { seen, copy });
        }
        let index = self.checkout.private_size(SAVED)?;
        let reserve = vec![0; RESERVE + 2 * index];
        fs::write(directory.path().join("reserve"), &reserve).map_err(io)?;
        self.checkout.private_file("reserve", &reserve)?;
        // For the same reason, the index has to learn the new time.
        let args = ["update-index", "-q", "--ignore-submodules", "--refresh"];
        self.checkout.run_on_files(&args, b"")?;
        Ok(Kept {
            places,
            no_directories,
            merged,
            directory,
        })
    }

    /// The entries of the private index with their marks, as seen from a
    /// directory with files: `<mark> <mode> <object> <stage>`. The mark is `S` with
    /// skip-worktree, and a small letter with assume-unchanged.
    fn entries(&self, files: &Path) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let args = ["ls-files", "-v", "--stage", "-z"];
        let listed = checked("ls-files", self.checkout.run_in(files, &args, b"")?)?;
        Ok(nul_separated(&listed)
            .filter_map(|entry| {
                let tab = entry.iter().position(|byte| *byte == b'\t')?;
                Some((entry[tab + 1..].to_vec(), entry[..tab].to_vec()))
            })
            .collect())
    }

    /// Bring the files back while the live index is locked and unchanged,
    /// because of `error`. `cut_short` says that Git didn't end by itself.
    pub(super) fn undo(&self, kept: &Kept, error: &EngineError, cut_short: bool) -> EngineError {
        let reason = self.reason(error);
        let files = self.describe(self.restore(kept, &cause(error), cut_short));
        EngineError::Git(format!("nothing was merged, {files}: {reason}"))
    }

    /// Bring the files and the live index, which have the result of the merge
    /// to `tree`, back to what they were, because of `error`. Also returns
    /// whether the index is as it was.
    pub(super) fn take_back(
        &self,
        kept: &Kept,
        tree: &str,
        error: &EngineError,
    ) -> (EngineError, bool) {
        let reason = self.reason(error);
        let _ = fs::remove_file(kept.directory.path().join("reserve"));
        self.checkout.remove_private("reserve");
        // The index first, as this can fail before anything is changed.
        let locked = (|| {
            let mut locked = self.checkout.lock_index()?;
            if self.checkout.is_index(MERGED)? {
                self.checkout.restore_index(SAVED)?;
            } else {
                // Someone has staged something else meanwhile, which stays.
                let args = ["read-tree", "-m", tree, &self.head];
                checked("read-tree", self.checkout.run(&args)?)?;
            }
            self.checkout.fill_lock(&mut locked)?;
            Ok(locked)
        })();
        let mut taken_back = false;
        let files = match locked {
            Ok(locked) => {
                let files = self.describe(self.restore(kept, "", false));
                match self.checkout.publish_index(locked) {
                    Ok(()) => {
                        taken_back = true;
                        files
                    }
                    Err(error) => format!(
                        "{files}. The index still has the result of the merge ({}), and \
                         `git reset` takes it back",
                        cause(&error)
                    ),
                }
            }
            Err(error) => format!(
                "but the files and the index in {} still have the result of the merge ({})",
                self.checkout.root().display(),
                cause(&error)
            ),
        };
        let error = EngineError::Git(format!("nothing was merged, {files}: {reason}"));
        (error, taken_back)
    }

    /// The cause of an error. Git doesn't always say that a disk is full.
    pub(super) fn reason(&self, error: &EngineError) -> String {
        let cause = cause(error);
        let full = |error: &io::Error| {
            use io::ErrorKind::{QuotaExceeded, StorageFull};
            matches!(error.kind(), StorageFull | QuotaExceeded)
        };
        let checkout = &self.checkout;
        for directory in [checkout.root(), checkout.git_dir(), checkout.private()] {
            let mut probe = match tempfile::tempfile_in(directory) {
                Ok(probe) => probe,
                Err(error) if full(&error) => return with(cause, &error),
                Err(_) => continue,
            };
            match probe.write_all(&vec![0; PROBE]) {
                Err(error) if full(&error) => return with(cause, &error),
                _ => {}
            }
        }
        cause
    }

    fn describe(&self, left: Result<Left>) -> String {
        let root = self.checkout.root().display();
        let left = match left {
            Ok(left) => left,
            Err(error) => {
                let cause = cause(&error);
                return format!(
                    "but the files in {root} may still have the result of the merge or a part of \
                     it ({cause})"
                );
            }
        };
        let list = |paths: &BTreeSet<Vec<u8>>| {
            let paths: Vec<_> = paths.iter().map(|path| display(path).to_string()).collect();
            paths.join(", ")
        };
        let mut parts = Vec::new();
        if !left.missing.is_empty() {
            parts.push(format!(
                "these files in {root} are missing, as they could not be put back \
                 (`git checkout -- <path>` restores a committed one when nothing is in its way): {}",
                list(&left.missing)
            ));
        }
        if !left.changed.is_empty() {
            parts.push(format!(
                "these files in {root} were changed meanwhile or could not be taken back, and \
                 are left as they are: {}",
                list(&left.changed)
            ));
        }
        match parts.is_empty() {
            true => "and the files are as they were".into(),
            false => format!("but {}", parts.join("; ")),
        }
    }

    /// Put back what was at each path, if the merge has changed it. A path at
    /// which this fails doesn't stop the others. It uses no Git command, and
    /// first frees the space that the merge took.
    fn restore(&self, kept: &Kept, reason: &str, cut_short: bool) -> Result<Left> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let merged = WorkTree::open(&kept.merged).map_err(io)?;
        let mut left = Left::default();
        let mut touched = Vec::new();
        let mut written = Vec::new();
        // Those with only the beginning of the merge's file.
        let mut begun = Vec::new();
        for (path, was) in &kept.places {
            let now = look(&root, path);
            if now.as_ref().is_ok_and(|now| *now == was.seen) {
                continue;
            }
            touched.push((path, was));
            if !matches!(now, Ok(Seen::Absent | Seen::Directory { .. })) {
                let relative = path_from_git_bytes(path);
                match compare(&root, &relative, &merged, &relative) {
                    Ok(Likeness::Same) => written.push(path),
                    Ok(Likeness::Beginning) => begun.push(path),
                    _ => {
                        left.changed.insert(path.clone());
                    }
                }
            }
        }
        // Git names the files that it could not complete, unless it was killed.
        // Then it was writing one. Any other shorter file was made by someone.
        let named = |path: &&Vec<u8>| {
            reason.lines().any(|line| {
                let name = line.strip_prefix("error: unable to write file ");
                let name = name.map(|name| name.trim_matches('\''));
                name.is_some_and(|name| name.as_bytes() == path.as_slice())
            })
        };
        let only = cut_short && begun.len() == 1;
        let (partial, others): (Vec<_>, Vec<_>) =
            begun.into_iter().partition(|path| only || named(path));
        left.changed.extend(others.into_iter().cloned());

        let expected = written.iter().map(|path| (*path, false));
        for (path, partial) in expected.chain(partial.iter().map(|path| (*path, true))) {
            if !remove_written(&root, kept, &merged, path, partial) {
                left.changed.insert(path.clone());
            }
        }
        // The deepest ones first.
        for path in kept.no_directories.iter().rev() {
            if matches!(look(&root, path), Ok(Seen::Directory { empty: true })) {
                let _ = root.remove_directory(&path_from_git_bytes(path));
            }
        }
        for (path, was) in touched {
            if left.changed.contains(path) {
                continue;
            }
            let relative = path_from_git_bytes(path);
            let above = || root.create_directories(relative.parent().unwrap_or(Path::new("")));
            let put = match (&was.seen, &was.copy) {
                (Seen::File(_), Some(copy)) => {
                    above().and_then(|()| root.put_file(copy, &relative))
                }
                (Seen::Link(to), _) => above().and_then(|()| root.put_link(to, &relative)),
                (Seen::Directory { empty: true }, _) => root.create_directories(&relative),
                _ => Ok(()),
            };
            if put.is_err() {
                left.missing.insert(path.clone());
            }
        }
        Ok(left)
    }
}

fn with(cause: String, error: &io::Error) -> String {
    match cause.contains("No space left") {
        true => cause,
        false => format!("{cause}: {error}"),
    }
}

/// Everything below a directory. Links aren't followed.
fn below(root: &Path, directory: &[u8], found: &mut Vec<Vec<u8>>) -> Result<()> {
    let entries = fs::read_dir(root.join(path_from_git_bytes(directory)));
    for entry in entries.map_err(io_at(directory))? {
        let entry = entry.map_err(io_at(directory))?;
        let name = path_to_git_bytes(&entry.file_name());
        let path = [directory, b"/", &name].concat();
        if entry.file_type().map_err(io_at(&path))?.is_dir() {
            below(root, &path, found)?;
        }
        found.push(path);
    }
    Ok(())
}

/// Remove a file that is the merge's, or with `partial` the beginning of it. It
/// is moved aside and compared again there, so that a file that was saved in
/// between is put back.
fn remove_written(
    root: &WorkTree,
    kept: &Kept,
    merged: &WorkTree,
    path: &[u8],
    partial: bool,
) -> bool {
    let relative = path_from_git_bytes(path);
    let aside = kept.directory.path().join("aside");
    if root.move_out(&relative, &aside).is_err() {
        // The Git directory is on another file system.
        return root.remove_file(&relative).is_ok();
    }
    let still = WorkTree::open(kept.directory.path())
        .and_then(|directory| compare(&directory, Path::new("aside"), merged, &relative));
    let still = match still {
        Ok(Likeness::Same) => true,
        Ok(Likeness::Beginning) => partial,
        _ => false,
    };
    if !still {
        let _ = match fs::read_link(&aside) {
            Ok(to) => root.put_link(&path_to_git_bytes(to.as_os_str()), &relative),
            Err(_) => root.put_file(&aside, &relative),
        };
    }
    let _ = fs::remove_file(&aside);
    still
}

enum Likeness {
    Same,
    /// The first file has less than the second, and no other content.
    Beginning,
    Different,
}

fn compare(root: &WorkTree, path: &Path, merged: &WorkTree, other: &Path) -> io::Result<Likeness> {
    let (mut now, mut whole) = match (root.entry(path)?, merged.entry(other)?) {
        (WorkTreeEntry::Link(now), WorkTreeEntry::Link(whole)) if now == whole => {
            return Ok(Likeness::Same)
        }
        (WorkTreeEntry::File { file: now, .. }, WorkTreeEntry::File { file: whole, .. }) => {
            (now, whole)
        }
        _ => return Ok(Likeness::Different),
    };
    let (mut found, mut expected) = (Vec::new(), Vec::new());
    loop {
        found.clear();
        expected.clear();
        (&mut now).take(64 << 10).read_to_end(&mut found)?;
        (&mut whole).take(64 << 10).read_to_end(&mut expected)?;
        if found != expected {
            return Ok(match expected.starts_with(&found) {
                true => Likeness::Beginning,
                false => Likeness::Different,
            });
        }
        if found.is_empty() {
            return Ok(Likeness::Same);
        }
    }
}
