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

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::{
    cause, checked, io, io_at, nul_joined, nul_separated, parents, path_from_git_bytes,
    path_to_git_bytes, warn, Change, GitFrontend, Merge, Result, NOTHING, SUBMODULE,
};
use crate::data::fs::git_metadata::PendingMetadataPublication;
use crate::data::fs::work_tree::{FileStat, WorkTree, WorkTreeEntry};
use crate::engine::error::EngineError;
use crate::engine::git::index_times::{self, Times};
use crate::engine::git::live_commit::PrivateIndex;
use crate::engine::git::nested::{display, summary};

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

/// The names of the directories with old files, of the space in them, and of
/// the old files that no index had.
const OLD_FILES: &str = "awman-merge-";
const RESERVED: &str = "reserve";
const UNTRACKED: &str = "untracked-";

/// An error names at most this many lines of Git's reason.
const LINES: usize = 10;

/// What is at a path of the work tree.
#[derive(PartialEq, Eq)]
pub(super) enum Seen {
    File(FileStat),
    Link(Vec<u8>),
    Directory { empty: bool },
    Absent,
}

impl Seen {
    /// Whether this is the same, except that a hard link was made or removed.
    fn is_unchanged(&self, now: &Self) -> bool {
        let (Seen::File(was), Seen::File(now)) = (self, now) else {
            return self == now;
        };
        let number = |stat: &FileStat| stat.inode.as_ref().map(|inode| inode.number);
        same_change(was, now) && number(was) == number(now)
    }
}

/// Whether two files, one of which can be a copy, were last changed together.
fn same_change(a: &FileStat, b: &FileStat) -> bool {
    (a.modified, a.size, a.executable) == (b.modified, b.size, b.executable)
}

/// What was at the paths of a merge before it, and what it writes there.
pub(super) struct Kept {
    places: BTreeMap<Vec<u8>, Place>,
    /// The paths, and the directories above them, that were no directories.
    no_directories: BTreeSet<Vec<u8>>,
    /// The permissions of the other directories.
    directories: BTreeMap<Vec<u8>, u32>,
    /// The files of the merge.
    merged: PathBuf,
    old: OldFiles,
}

struct Place {
    seen: Seen,
    /// The data that the index has of the file, if it has some.
    recorded: Option<FileStat>,
    /// The name of the old file.
    copy: Option<PathBuf>,
    tracked: bool,
    /// A FIFO, a socket or a device.
    special: bool,
}

impl Kept {
    /// Whether `now` is what was at `path`, with the same times.
    pub(super) fn is(&self, path: &[u8], now: &Seen) -> bool {
        let place = self.places.get(path);
        place.is_some_and(|place| place.seen == *now)
    }
}

/// The private directory for the old files. It is in the Git directory, which
/// is usually on the same file system as the work tree. It is kept open, as
/// others can write next to it, and nothing in it is reached through a link.
struct OldFiles {
    path: PathBuf,
    tree: WorkTree,
    /// Space for later. It is locked as long as this process needs the files.
    reserved: RefCell<Option<fs::File>>,
    directory: RefCell<Option<tempfile::TempDir>>,
}

impl OldFiles {
    fn new(git_dir: &Path, reserve: &[u8]) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix(OLD_FILES)
            .tempdir_in(git_dir)?;
        let path = directory.path().to_owned();
        let old = Self {
            tree: WorkTree::open(&path)?,
            path,
            reserved: RefCell::new(None),
            directory: RefCell::new(Some(directory)),
        };
        old.reserve(reserve)?;
        Ok(old)
    }

    fn reserve(&self, content: &[u8]) -> io::Result<()> {
        let mut file = self.tree.create_file(Path::new(RESERVED))?;
        // Not every file system has locks.
        let _ = file.try_lock();
        file.write_all(content)?;
        *self.reserved.borrow_mut() = Some(file);
        Ok(())
    }

    fn free_reserve(&self) {
        if self.reserved.take().is_some() {
            let _ = self.tree.remove_file(Path::new(RESERVED));
        }
    }

    /// Remove the directory, unless it is to stay.
    fn remove(&self) {
        self.reserved.take();
        self.directory.take();
    }

    /// Leave the directory there. Without the reserve, no later merge takes it
    /// for a leftover.
    fn preserve(&self) {
        self.free_reserve();
        if let Some(directory) = self.directory.take() {
            let _ = directory.keep();
        }
    }
}

/// Remove the directories of merges that were killed. The caller has the lock
/// of the index. One with the only copy of an untracked file stays, and is
/// returned.
fn remove_leftovers(git_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let git = WorkTree::open(git_dir)?;
    let mut left = Vec::new();
    for name in git.names(Path::new(""))? {
        let directory = Path::new(&name);
        if !name.as_encoded_bytes().starts_with(OLD_FILES.as_bytes()) {
            continue;
        }
        // Not through a link.
        let Ok(files) = git.names(directory) else {
            continue;
        };
        let mut locked = None;
        if !files.is_empty() {
            match git.entry(&directory.join(RESERVED)) {
                Ok(WorkTreeEntry::File { file, .. }) if file.try_lock().is_ok() => {
                    locked = Some(file);
                }
                // In use, or left there on purpose.
                _ => continue,
            }
        }
        let is_only_copy = |file: &OsString| {
            file.as_encoded_bytes().starts_with(UNTRACKED.as_bytes())
                && !matches!(git.has_other_link(&directory.join(file)), Ok(true))
        };
        if files.iter().any(is_only_copy) {
            left.push(git_dir.join(&name));
            continue;
        }
        // The mark of a leftover last, in case that this is stopped, too.
        let (mark, files): (Vec<_>, Vec<_>) = files.iter().partition(|file| *file == RESERVED);
        for file in files {
            let _ = git.remove_file(&directory.join(file));
        }
        // Windows doesn't remove an open file.
        drop(locked);
        for file in mark {
            let _ = git.remove_file(&directory.join(file));
        }
        let _ = git.remove_directory(directory);
    }
    Ok(left)
}

/// The paths that are not as they were after a take-back.
#[derive(Default)]
struct Left {
    /// Something else is there: another change, or one that can't be removed.
    changed: BTreeSet<Vec<u8>>,
    /// Nothing is there, or something in place of a directory above.
    missing: BTreeSet<Vec<u8>>,
    /// FIFOs, sockets and devices, of which there is no copy.
    special: BTreeSet<Vec<u8>>,
    /// Whether an old file is only in the directory of [`OldFiles`].
    preserved: bool,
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

type Entries = BTreeMap<Vec<u8>, Vec<u8>>;

impl Merge<'_> {
    /// Prepare for [`Self::undo`] and [`Self::take_back`], before the change of
    /// the files from `HEAD` to `tree`. The files of a conflict can be written
    /// although they don't change. The saved index is the one of the files, and
    /// `locked` the lock of the live one.
    pub(super) fn keep<'p>(
        &self,
        tree: &str,
        changes: &[Change],
        conflicts: impl Iterator<Item = &'p Vec<u8>>,
        locked: &mut Option<PendingMetadataPublication>,
        sink: &mut dyn GitFrontend,
    ) -> Result<Kept> {
        for directory in remove_leftovers(self.checkout.git_dir()).map_err(io)? {
            let text = format!(
                "{} is from a merge that was stopped, and has old versions of ignored files that \
                 it may have replaced. Delete it if you don't need them",
                directory.display()
            );
            warn(sink, text);
        }
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let before = self.entries(self.checkout.root())?;
        let merged = self.checkout.private_directory("merged-files")?;
        self.copy_untracked_attributes(&root, &merged, &before, changes)?;
        let args = ["read-tree", "-um", &self.head, tree];
        checked("read-tree", self.checkout.run_in(&merged, &args, b"")?)?;
        let after = self.entries(&merged)?;

        let mut paths: BTreeSet<Vec<u8>> = conflicts.cloned().collect();
        let marked = |path: &&Vec<u8>| {
            let entry = after.get(*path);
            entry.is_some_and(|entry| entry[0].eq_ignore_ascii_case(&b'S'))
        };
        let marked: Vec<_> = paths.iter().filter(marked).map(Vec::as_slice).collect();
        if !marked.is_empty() {
            let args = ["checkout-index", "--ignore-skip-worktree-bits"];
            let args = [&args[..], &["-z", "--stdin"]].concat();
            let input = nul_joined(&marked);
            let output = self.checkout.run_in(&merged, &args, &input)?;
            checked("checkout-index", output)?;
        }
        // Also those that only a sparse checkout adds or removes.
        let differ = |path: &&Vec<u8>| before.get(*path) != after.get(*path);
        paths.extend(before.keys().chain(after.keys()).filter(differ).cloned());

        // `read-tree` also removes ignored files in the way of a new one.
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
                below(&root, path, &mut in_the_way)?;
            }
        }
        paths.extend(in_the_way);

        let saved = self.checkout.read_index(SAVED)?;
        let reserve = vec![0; RESERVE + 2 * saved.bytes.len()];
        self.checkout.private_file(RESERVED, &reserve)?;
        let mut kept = Kept {
            places: BTreeMap::new(),
            no_directories: BTreeSet::new(),
            directories: BTreeMap::new(),
            merged,
            old: OldFiles::new(self.checkout.git_dir(), &reserve).map_err(io)?,
        };
        let filled = kept.fill(&root, paths, &before).and_then(|()| {
            // The index of the merge has to know the new times of the files.
            let times = kept.times(|_, place| match &place.seen {
                Seen::File(stat) => Some(stat.clone()),
                _ => None,
            });
            let mut index = saved;
            index.bytes = record(&index.bytes, &times)?;
            self.checkout.restore_index(SAVED)?;
            self.checkout.write_index("index", &index)
        });
        if let Err(error) = filled {
            self.record_times(&kept, &root, locked);
            return Err(error);
        }
        Ok(kept)
    }

    /// Git takes attributes from the work tree where the index has none.
    fn copy_untracked_attributes(
        &self,
        root: &WorkTree,
        merged: &Path,
        before: &Entries,
        changes: &[Change],
    ) -> Result<()> {
        let written = changes.iter().filter(|change| change.new_mode != NOTHING);
        let written: HashSet<&[u8]> = written.map(|change| change.path.as_slice()).collect();
        let tracked = before.keys().map(Vec::as_slice);
        let mut directories: BTreeSet<&[u8]> = BTreeSet::from([&b""[..]]);
        for path in tracked.chain(written.iter().copied()) {
            directories.extend(parents(path));
        }
        let merged = WorkTree::open(merged).map_err(io)?;
        for directory in directories {
            let separator: &[u8] = if directory.is_empty() { b"" } else { b"/" };
            let path = [directory, separator, b".gitattributes"].concat();
            let replaced = parents(&path).chain([path.as_slice()]);
            if before.contains_key(&path) || replaced.into_iter().any(|p| written.contains(p)) {
                continue;
            }
            let relative = path_from_git_bytes(&path);
            if root.stat_file(&relative).map_err(io_at(&path))?.is_some() {
                let above = path_from_git_bytes(directory);
                merged
                    .create_directories(&above)
                    .and_then(|()| root.copy_file(&relative, &merged, &relative))
                    .map_err(io_at(&path))?;
            }
        }
        Ok(())
    }

    /// Let the live index know the times of the files that are as they were, but
    /// have another inode or a new hard link. Without that, Git can take a file
    /// for edited. It is locked, and still the one from before the merge.
    pub(super) fn record_times(
        &self,
        kept: &Kept,
        root: &WorkTree,
        locked: &mut Option<PendingMetadataPublication>,
    ) {
        let Some(mut locked) = locked.take() else {
            return;
        };
        let result = (|| {
            let index = self.index_with_times(kept, root)?;
            self.checkout.fill_lock(&mut locked, &index)?;
            self.checkout.publish_index(locked)
        })();
        if let Err(error) = result {
            // `git status` or a later merge compares the content instead.
            tracing::warn!("recording the times of files: {error}");
        }
    }

    /// The saved index with the times that the files have now. The old files go
    /// before, as that changes a time of each file with a hard link.
    fn index_with_times(&self, kept: &Kept, root: &WorkTree) -> Result<PrivateIndex> {
        kept.old.remove();
        let mut index = self.checkout.read_index(SAVED)?;
        let times = kept.times(|path, place| match (&place.seen, look(root, path)) {
            (Seen::File(was), Ok(Seen::File(now))) if same_change(was, &now) => Some(now),
            _ => None,
        });
        index.bytes = record(&index.bytes, &times)?;
        Ok(index)
    }

    /// The entries of the private index with their marks, as seen from a
    /// directory with files: `<mark> <mode> <object> <stage>`. The mark is `S` with
    /// skip-worktree, and a small letter with assume-unchanged.
    fn entries(&self, files: &Path) -> Result<Entries> {
        let args = ["ls-files", "-v", "--stage", "-z"];
        let listed = checked("ls-files", self.checkout.run_in(files, &args, b"")?)?;
        Ok(nul_separated(&listed)
            .filter_map(|entry| {
                let tab = entry.iter().position(|byte| *byte == b'\t')?;
                Some((entry[tab + 1..].to_vec(), entry[..tab].to_vec()))
            })
            .collect())
    }

    /// Bring the files back while the live index is `locked` and unchanged,
    /// because of `error`. `cut_short` says that Git didn't end by itself.
    pub(super) fn undo(
        &self,
        kept: &Kept,
        error: &EngineError,
        cut_short: bool,
        locked: &mut Option<PendingMetadataPublication>,
    ) -> EngineError {
        let reason = self.reason(error);
        // Git goes on after a file that it can't write, and leaves the others
        // incomplete or empty as well.
        let unwritten = cause(error).contains("unable to write") || is_full(&reason);
        let left = self.restore(kept, unwritten, cut_short);
        let files = self.describe(kept, left);
        if let Ok(root) = WorkTree::open(self.checkout.root()) {
            self.record_times(kept, &root, locked);
        }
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
        kept.old.free_reserve();
        self.checkout.remove_private(RESERVED);
        // The index first, as this can fail before anything is changed.
        let mut is_saved = false;
        let locked = (|| {
            let mut locked = self.checkout.lock_index()?;
            let live = self.checkout.read_index("index")?;
            let index = if live.bytes == self.checkout.read_index(MERGED)?.bytes {
                is_saved = true;
                self.checkout.read_index(SAVED)?
            } else {
                // Someone has staged something else meanwhile, which stays.
                let args = ["read-tree", "-m", tree, &self.head];
                checked("read-tree", self.checkout.run(&args)?)?;
                self.checkout.read_index("index")?
            };
            self.checkout.fill_lock(&mut locked, &index)?;
            Ok(locked)
        })();
        let mut taken_back = false;
        let files = match locked {
            Ok(mut locked) => {
                let left = self.restore(kept, false, false);
                let files = self.describe(kept, left);
                let index = (|| {
                    if is_saved {
                        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
                        let index = self.index_with_times(kept, &root)?;
                        self.checkout.fill_lock(&mut locked, &index)?;
                    }
                    self.checkout.publish_index(locked)
                })();
                match index {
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

    /// The cause of an error, shortened. Git doesn't always say that a disk is
    /// full.
    pub(super) fn reason(&self, error: &EngineError) -> String {
        let cause = cause(error);
        let mut lines: Vec<_> = cause.lines().map(str::to_owned).collect();
        if lines.len() > LINES {
            let more = lines.len() - LINES;
            lines.truncate(LINES);
            lines.push(format!("and {more} more lines"));
        }
        let shown = lines.join("\n");
        if is_full(&cause) {
            return match is_full(&shown) {
                true => shown,
                false => format!("{shown}: {NO_SPACE}"),
            };
        }
        let full = |error: &io::Error| {
            use io::ErrorKind::{QuotaExceeded, StorageFull};
            matches!(error.kind(), StorageFull | QuotaExceeded)
        };
        let checkout = &self.checkout;
        for directory in [checkout.root(), checkout.git_dir(), checkout.private()] {
            let probed = tempfile::tempfile_in(directory)
                .and_then(|mut probe| probe.write_all(&vec![0; PROBE]));
            if let Err(error) = probed {
                if full(&error) {
                    return format!("{shown}: {error}");
                }
            }
        }
        shown
    }

    /// Say what is not as it was. The old files stay if one of them has no other
    /// copy.
    fn describe(&self, kept: &Kept, left: Result<Left>) -> String {
        let root = self.checkout.root().display();
        let old = kept.old.path.display();
        let left = match left {
            Ok(left) => left,
            Err(error) => {
                kept.old.preserve();
                return format!(
                    "but the files in {root} may still have the result of the merge or a part of \
                     it ({}). The old files are in {old}",
                    cause(&error)
                );
            }
        };
        let list = |paths: &BTreeSet<Vec<u8>>| {
            let paths: Vec<_> = paths.iter().map(|path| display(path)).collect();
            summary(&paths)
        };
        let mut parts = Vec::new();
        if !left.missing.is_empty() {
            parts.push(format!(
                "these files in {root} are missing, as they could not be put back \
                 (`git checkout -- <path>` restores a committed one when nothing is in its way): {}",
                list(&left.missing)
            ));
        }
        if !left.special.is_empty() {
            parts.push(format!(
                "these in {root} were no regular files, and awman has no copy of them: {}",
                list(&left.special)
            ));
        }
        if !left.changed.is_empty() {
            parts.push(format!(
                "these files in {root} were changed meanwhile or could not be taken back, and \
                 are left as they are: {}",
                list(&left.changed)
            ));
        }
        if left.preserved {
            kept.old.preserve();
            parts.push(format!("the old files are in {old}"));
        }
        match parts.is_empty() {
            true => "and the files are as they were".into(),
            false => format!("but {}", parts.join("; ")),
        }
    }

    /// Put back what was at each path, if the merge has changed it. A path at
    /// which this fails doesn't stop the others. It uses no Git command, and
    /// first frees the space that the merge took. `unwritten` says that Git
    /// could not complete files, and `cut_short` that it was killed.
    fn restore(&self, kept: &Kept, unwritten: bool, cut_short: bool) -> Result<Left> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let merged = WorkTree::open(&kept.merged).map_err(io)?;
        let mut left = Left::default();
        let mut touched = Vec::new();
        let mut written = Vec::new();
        // Those with only the beginning of the merge's file.
        let mut begun = Vec::new();
        for (path, was) in &kept.places {
            let now = look(&root, path);
            if now.as_ref().is_ok_and(|now| was.seen.is_unchanged(now)) {
                continue;
            }
            touched.push((path, was));
            if !matches!(now, Ok(Seen::Absent | Seen::Directory { .. })) {
                let relative = path_from_git_bytes(path);
                match compare(&root, &relative, &merged, &relative) {
                    Ok(Likeness::Same) => written.push((path, false)),
                    Ok(Likeness::Beginning) => begun.push(path),
                    _ => {
                        left.changed.insert(path.clone());
                    }
                }
            }
        }
        // When Git is killed, it was writing one file. Any other shorter file
        // was made by someone, unless Git could not write.
        if unwritten || cut_short && begun.len() == 1 {
            written.extend(begun.into_iter().map(|path| (path, true)));
        } else {
            left.changed.extend(begun.into_iter().cloned());
        }

        for (number, (path, partial)) in written.into_iter().enumerate() {
            match remove_written(&root, kept, &merged, path, partial, number) {
                Removal::Done => {}
                Removal::Left => {
                    left.changed.insert(path.clone());
                }
                Removal::Aside => {
                    left.missing.insert(path.clone());
                    left.preserved = true;
                }
            }
        }
        // The deepest ones first.
        for path in kept.no_directories.iter().rev() {
            if matches!(look(&root, path), Ok(Seen::Directory { empty: true })) {
                let _ = root.remove_directory(&path_from_git_bytes(path));
            }
        }
        let is_directory = |path: &[u8]| matches!(look(&root, path), Ok(Seen::Directory { .. }));
        let gone = kept.directories.iter();
        let gone: Vec<_> = gone.filter(|(path, _)| !is_directory(path)).collect();
        for (path, was) in touched {
            if left.changed.contains(path) {
                // For a tracked file, Git has the old version.
                left.preserved |= was.copy.is_some() && !was.tracked;
                continue;
            }
            if left.missing.contains(path) {
                continue;
            }
            let relative = path_from_git_bytes(path);
            let above = || root.create_directories(relative.parent().unwrap_or(Path::new("")));
            let put = match (&was.seen, &was.copy) {
                (Seen::File(_), Some(copy)) => {
                    above().and_then(|()| kept.old.tree.put_file(copy, &root, &relative))
                }
                (Seen::Link(to), _) => above().and_then(|()| root.put_link(to, &relative)),
                (Seen::Directory { empty: true }, _) => root.create_directories(&relative),
                _ => Ok(()),
            };
            if put.is_err() {
                left.missing.insert(path.clone());
                left.preserved |= was.copy.is_some();
            }
        }
        for (path, mode) in gone.into_iter().rev() {
            if is_directory(path) {
                let _ = root.set_directory_mode(&path_from_git_bytes(path), *mode);
            }
        }
        for (path, _) in kept.places.iter().filter(|(_, was)| was.special) {
            if !matches!(root.is_special(&path_from_git_bytes(path)), Ok(true)) {
                left.special.insert(path.clone());
            }
        }
        Ok(left)
    }
}

impl Kept {
    /// Keep what is at `paths`. `before` are the entries of the index.
    fn fill(&mut self, root: &WorkTree, paths: BTreeSet<Vec<u8>>, before: &Entries) -> Result<()> {
        // All of them first, as two paths can be links to one file.
        let look_at = |path: Vec<u8>| Ok((look(root, &path)?, path));
        let seen: Vec<_> = paths.into_iter().map(look_at).collect::<Result<_>>()?;
        for (number, (seen, path)) in seen.into_iter().enumerate() {
            let path = &path;
            let relative = path_from_git_bytes(path);
            let tracked = before.contains_key(path);
            let name = old_name(number, &relative, tracked);
            let (old, kept) = (&self.old.tree, Path::new(&name));
            let (recorded, copy) = match &seen {
                Seen::File(stat) => {
                    let put = root.put_file(&relative, old, kept);
                    put.map_err(io_at(path))?;
                    (Some(stat.clone()), Some(kept.to_owned()))
                }
                Seen::Link(to) => {
                    // Only for the user, if the directory stays.
                    old.put_link(to, kept).map_err(io_at(path))?;
                    (None, Some(kept.to_owned()))
                }
                _ => (None, None),
            };
            let special = root.is_special(&relative).map_err(io_at(path))?;
            let place = Place {
                seen,
                recorded,
                copy,
                tracked,
                special,
            };
            self.places.insert(path.clone(), place);
        }
        // Only now, as a new link changes a time of the file.
        for (path, place) in &mut self.places {
            for path in parents(path).chain([path.as_slice()]) {
                if self.no_directories.contains(path) || self.directories.contains_key(path) {
                    continue;
                }
                if matches!(look(root, path)?, Seen::Directory { .. }) {
                    let mode = root.directory_mode(&path_from_git_bytes(path));
                    if let Some(mode) = mode.map_err(io_at(path))? {
                        self.directories.insert(path.to_vec(), mode);
                    }
                } else {
                    self.no_directories.insert(path.to_vec());
                }
            }
            let now = look(root, path)?;
            if !place.seen.is_unchanged(&now) {
                let text = format!("{} changed meanwhile; retry", display(path));
                return Err(EngineError::Git(text));
            }
            place.seen = now;
        }
        Ok(())
    }

    /// For each file of the index, what it has recorded and what `now` gives.
    fn times(&self, now: impl Fn(&[u8], &Place) -> Option<FileStat>) -> Times {
        let places = self.places.iter();
        places
            .filter_map(|(path, place)| {
                let times = (place.recorded.clone()?, now(path, place)?);
                Some((path.clone(), times))
            })
            .collect()
    }
}

fn record(index: &[u8], times: &Times) -> Result<Vec<u8>> {
    index_times::record(index, times)
        .ok_or_else(|| EngineError::Git("the format of the Git index is unknown".into()))
}

const NO_SPACE: &str = "No space left on device";

fn is_full(reason: &str) -> bool {
    reason.contains(NO_SPACE) || reason.contains("Disk quota exceeded")
}

/// A name for an old file by which the user can recognize it.
fn old_name(number: usize, path: &Path, tracked: bool) -> OsString {
    let mut name = OsString::from(if tracked { "" } else { UNTRACKED });
    name.push(number.to_string());
    let last = path.file_name().unwrap_or(OsStr::new(""));
    if last.len() <= 200 {
        name.push("-");
        name.push(last);
    }
    name
}

/// Everything below a directory. Links aren't followed.
fn below(root: &WorkTree, directory: &[u8], found: &mut Vec<Vec<u8>>) -> Result<()> {
    let names = root.names(&path_from_git_bytes(directory));
    for name in names.map_err(io_at(directory))? {
        let path = [directory, b"/", &path_to_git_bytes(&name)].concat();
        if matches!(look(root, &path)?, Seen::Directory { .. }) {
            below(root, &path, found)?;
        }
        found.push(path);
    }
    Ok(())
}

enum Removal {
    Done,
    /// Something else is there, or it can't be removed.
    Left,
    /// It was changed meanwhile, and is only with the old files now.
    Aside,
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
    number: usize,
) -> Removal {
    let relative = path_from_git_bytes(path);
    let is_ours = |tree: &WorkTree, path: &Path| match compare(tree, path, merged, &relative) {
        Ok(Likeness::Same) => true,
        Ok(Likeness::Beginning) => partial,
        _ => false,
    };
    let old = &kept.old.tree;
    let aside = PathBuf::from(format!("aside-{number}"));
    if root.move_file(&relative, old, &aside).is_err() {
        // The Git directory is on another file system.
        return match is_ours(root, &relative) && root.remove_file(&relative).is_ok() {
            true => Removal::Done,
            false => Removal::Left,
        };
    }
    if is_ours(old, &aside) {
        let _ = old.remove_file(&aside);
        return Removal::Done;
    }
    let put = match old.entry(&aside) {
        Ok(WorkTreeEntry::Link(to)) => root.put_link(&to, &relative),
        _ => old.put_file(&aside, root, &relative),
    };
    match put {
        Ok(()) => {
            let _ = old.remove_file(&aside);
            Removal::Left
        }
        Err(_) => Removal::Aside,
    }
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
