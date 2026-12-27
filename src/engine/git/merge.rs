//! Merges that awman makes in a checkout, computed without its work tree.
//!
//! `git merge` starts other Git commands in the work tree, and those enter each
//! nested repository, with that repository's own configuration. So awman takes
//! the steps itself: `git merge-tree` computes the result from commits alone,
//! `git commit-tree` records it, `git read-tree -m -u` brings the index and the
//! files there, and `git update-ref` moves the branch. A dry run of `read-tree`
//! says first whether a local change is in the way. If a later step fails, awman
//! takes the files back ([`undo`]).
//!
//! A conflict is left as `git merge` leaves it: marker files, unmerged index
//! entries, and the files in the Git directory that say what is being merged.
//! So `git status`, `git merge --abort` and `git commit` go on from there.
//!
//! The new index is built aside. It replaces the live one, which is locked
//! meanwhile, only when the files are in place.
//!
//! `read-tree` would delete a submodule's directory to put a file there, and an
//! ignored repository in the way of a file. [`Merge::nested_in_the_way`] refuses
//! those merges first.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Output;

use super::file_list::{nul_separated, parents, split_entry};
use super::live_commit::{info, nul_joined, Checkout};
use super::nested::{display, IGNORE_NESTED_EDITS};
use super::session_worktree::observe;
use super::{index_times, path_from_git_bytes, GitEngine, GitFrontend};
use crate::data::fs::git_metadata::PendingMetadataPublication;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::error::EngineError;

mod undo;
use undo::{look, Kept, Seen, MERGED, SAVED};

type Result<T> = std::result::Result<T, EngineError>;

/// The first version with `git merge-tree --write-tree`.
const MINIMUM_GIT: (u32, u32) = (2, 38);

/// What the reflog says about a fast-forward.
const FORWARD: &str = "Fast-forward";

const SUBMODULE: &str = "160000";
/// The mode of a side of a [`Change`] that has nothing at the path.
const NOTHING: &str = "000000";

/// What Git removes from its directory when a merge has ended.
const MERGE_STATE: [&str; 4] = ["MERGE_MSG", "MERGE_MODE", "MERGE_RR", "AUTO_MERGE"];

/// Which merges make a merge commit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FastForward {
    /// Only one that is no fast-forward, unless `merge.ff` says otherwise.
    Allowed,
    /// Every one.
    Never,
}

/// How a merge ended. Unless it says so, the checkout is as it was before.
pub(super) enum Merged {
    AlreadyUpToDate,
    /// `HEAD` is at this commit now, and so are the index and the files.
    Done {
        commit: String,
        fast_forward: bool,
    },
    /// The index and the files have the result, and `HEAD` is where it was.
    Staged(Squashed),
    /// The result is the tree that `HEAD` already has.
    NoChanges,
    /// A conflict. If it was to be left in the checkout, it is there now. Some
    /// conflicts, such as a directory that was split, have no unmerged path.
    Conflict {
        output: String,
        paths: Vec<Vec<u8>>,
    },
    /// Git's reason not to merge, and the exit code that `git merge` has then.
    Refused {
        exit_code: i32,
        output: String,
    },
}

/// What a squash merge has put into the index and the files.
pub(super) struct Squashed {
    tree: String,
    state: OldState,
    kept: Kept,
}

/// Files of the Git directory, and what they had before the merge wrote them.
type OldState = Vec<(&'static str, Option<Vec<u8>>)>;

/// What `git merge-tree` says about a merge that is no fast-forward.
struct Computed {
    tree: String,
    conflict: bool,
    /// `<mode> <object> <stage>` of each unmerged index entry, by path.
    unmerged: BTreeMap<Vec<u8>, Vec<String>>,
    messages: String,
}

/// One entry of `git diff-tree --raw`.
struct Change {
    old_mode: String,
    new_mode: String,
    path: Vec<u8>,
}

/// What has to go before a new file can be written.
struct Obstacle<'p> {
    path: &'p [u8],
    /// The repository, other than the outer one, that `path` belongs to. It is
    /// `path` itself for a directory that is one or holds one.
    repository: Option<&'p [u8]>,
}

/// A checkout in which something is merged.
pub(super) struct Merge<'a> {
    checkout: Checkout<'a>,
    /// The merged revision as conflict markers and the reflog name it.
    name: String,
    /// How a merge message names it: `branch 'x'`.
    described: String,
    head: String,
    source: String,
}

/// The entries `<mode> <object>` that both sides of a conflict have for a path,
/// if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnmergedSides {
    pub ours: Option<String>,
    pub theirs: Option<String>,
    /// Whether only the other side has the path, and has it anew.
    pub added: bool,
}

/// What became of a path in a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedAs {
    /// It is as this side had it.
    Ours,
    /// This side had deleted it, and it has the other side's content.
    Restored,
}

impl GitEngine {
    /// Refuse a merge that awman could not make: the host's Git is too old to
    /// compute one without a work tree, or it is set to check signatures.
    pub fn require_host_merge(&self, repo: &Path) -> Result<()> {
        let found = self.version_check()?;
        if (found.major, found.minor) < MINIMUM_GIT {
            return Err(EngineError::Git(format!(
                "nothing was merged in {}: merges by awman need Git {}.{} or newer on the host, and this is Git {}.{}. Update Git and retry, or merge it yourself with `git merge`",
                repo.display(),
                MINIMUM_GIT.0,
                MINIMUM_GIT.1,
                found.major,
                found.minor
            )));
        }
        self.require_merge_without_signature_check(repo)
    }

    /// The unmerged paths that more than one side has, or only the other one.
    pub fn unmerged_sides(&self, root: &Path) -> Result<BTreeMap<String, UnmergedSides>> {
        let mut stages: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, entry) in self.index_entries(root, "--unmerged")? {
            stages.entry(path).or_default().push(entry);
        }
        let side = |entries: &[String], stage: &str| {
            let mut entries = entries.iter();
            entries.find_map(|entry| entry.strip_suffix(stage).map(str::to_owned))
        };
        Ok(stages
            .into_iter()
            .map(|(path, entries)| {
                let sides = UnmergedSides {
                    ours: side(&entries, " 2"),
                    theirs: side(&entries, " 3"),
                    added: entries.len() == 1,
                };
                (path, sides)
            })
            .filter(|(_, sides)| !sides.added || sides.theirs.is_some())
            .collect())
    }

    /// Which of these paths, from [`Self::unmerged_sides`], are staged just as
    /// one side had them, so that a change of the other side is not in the
    /// result.
    pub fn staged_as_one_side(
        &self,
        root: &Path,
        sides: &BTreeMap<String, UnmergedSides>,
    ) -> Result<Vec<(String, StagedAs)>> {
        let staged: BTreeMap<_, _> = self.index_entries(root, "--stage")?.into_iter().collect();
        Ok(sides
            .iter()
            .filter_map(|(path, sides)| {
                let staged = staged.get(path).map(|entry| entry.strip_suffix(" 0"));
                let is = |side: &Option<String>| staged == side.as_deref().map(Some);
                let staged_as = match sides {
                    sides if is(&sides.ours) => StagedAs::Ours,
                    // This side had deleted it.
                    sides if sides.ours.is_none() && !sides.added && is(&sides.theirs) => {
                        StagedAs::Restored
                    }
                    _ => return None,
                };
                Some((path.clone(), staged_as))
            })
            .collect())
    }

    /// `ls-files` entries as (path, `<mode> <object> <stage>`).
    fn index_entries(&self, root: &Path, which: &str) -> Result<Vec<(String, String)>> {
        let args = ["ls-files", which, "-z"];
        let listed = checked("ls-files", observe(self.env(), root, &args)?)?;
        nul_separated(&listed)
            .map(|entry| {
                let (fields, path) = split_entry(entry)?;
                Ok((String::from_utf8_lossy(path).into_owned(), fields))
            })
            .collect()
    }

    /// Move the branch, the index and the files of `root` forward to `target`,
    /// a commit that has `HEAD` in its history.
    pub(super) fn fast_forward(
        &self,
        root: &Path,
        target: &str,
        sink: &mut dyn GitFrontend,
    ) -> Result<()> {
        let Some(merge) = Merge::open(self, root, target, "commit")? else {
            return Err(EngineError::Git(format!("'{target}' is not a commit")));
        };
        let refused = match merge.unfinished()? {
            Some(refused) => refused,
            None => match merge.move_to(&merge.source, FORWARD, 1, sink)? {
                Some(refused) => refused,
                None => return Ok(()),
            },
        };
        match refused {
            Merged::Refused { output, .. } => Err(EngineError::Git(format!(
                "could not bring {} forward to {target}: {output}",
                root.display()
            ))),
            _ => unreachable!("only a refusal is returned"),
        }
    }
}

impl<'a> Merge<'a> {
    /// `None` if `name` is no commit. `kind` is what a message calls it.
    pub(super) fn open(
        engine: &'a GitEngine,
        root: &Path,
        name: &str,
        kind: &str,
    ) -> Result<Option<Self>> {
        let checkout = Checkout::open(engine, root)?;
        let mut name = name.to_owned();
        let full = format!("refs/heads/{name}");
        let [head, mut source, branch] = commits_of(&checkout, ["HEAD", &name, &full])?;
        let head = head.ok_or_else(|| {
            EngineError::Git(format!("{} has no commit to merge into", root.display()))
        })?;
        // Git prefers a tag with the same name.
        if kind == "branch" && branch.is_some() && branch != source {
            name = full;
            source = branch;
        }
        let described = format!("{kind} '{name}'");
        Ok(source.map(|source| Self {
            checkout,
            name,
            described,
            head,
            source,
        }))
    }

    /// `git merge -m <message>`, or with Git's own message. `keep_conflict`
    /// says whether a conflict goes into the checkout or is only returned.
    pub(super) fn commit(
        &self,
        fast_forward: FastForward,
        message: Option<&str>,
        overrides: &[String],
        keep_conflict: bool,
        sink: &mut dyn GitFrontend,
    ) -> Result<Merged> {
        if let Some(refused) = self.unfinished()? {
            return Ok(refused);
        }
        let base = self.base()?;
        if base.as_ref() == Some(&self.source) {
            self.remove_state(&MERGE_STATE);
            return Ok(Merged::AlreadyUpToDate);
        }
        let mut make_commit = fast_forward == FastForward::Never;
        if !make_commit {
            if base.as_ref() == Some(&self.head) {
                // Git's own reading of `false`, `off`, `00` and so on.
                let boolean = ["config", "--type=bool", "--get", "merge.ff"];
                make_commit = self.checkout.text(&boolean)?.as_deref() == Some("false");
            } else if self.config("merge.ff")?.as_deref() == Some("only") {
                return Ok(refused(
                    128,
                    "fatal: Not possible to fast-forward, aborting. (The Git setting merge.ff \
                     allows only fast-forwards.)",
                ));
            } else {
                make_commit = true;
            }
        }
        if !make_commit {
            // As Git says it for a merge with `-m`.
            let how = "Fast-forward (no commit created; -m option ignored)";
            return Ok(match self.move_to(&self.source, how, 1, sink)? {
                Some(refused) => refused,
                None => Merged::Done {
                    commit: self.source.clone(),
                    fast_forward: true,
                },
            });
        }
        let message = self.message(message)?;
        let computed = match self.compute()? {
            Ok(computed) => computed,
            Err(refused) => return Ok(refused),
        };
        if computed.conflict {
            return match keep_conflict {
                true => self.leave_conflict(&computed, Some(&message), sink),
                false => Ok(Merged::Conflict {
                    output: computed.messages,
                    paths: computed.unmerged.into_keys().collect(),
                }),
            };
        }
        // Before anything changes, as this fails without an identity.
        let file = self.checkout.private_file("message", message.as_bytes())?;
        let file = file.to_string_lossy();
        let mut args: Vec<&str> = overrides.iter().map(String::as_str).collect();
        args.extend(["commit-tree", &computed.tree]);
        args.extend(["-p", &self.head, "-p", &self.source, "-F", &file]);
        let made = self.checkout.run(&args)?;
        if !made.status.success() {
            return Ok(refused(code(&made), &text(&made.stderr)));
        }
        let commit = text(&made.stdout);
        let how = "Merge made by the 'ort' strategy.";
        Ok(match self.move_to(&commit, how, 2, sink)? {
            Some(refused) => refused,
            None => Merged::Done {
                commit,
                fast_forward: false,
            },
        })
    }

    /// `git merge --squash`: the result goes into the index and the files.
    pub(super) fn squash(&self, sink: &mut dyn GitFrontend) -> Result<Merged> {
        if let Some(refused) = self.unfinished()? {
            return Ok(refused);
        }
        let base = self.base()?;
        if base.as_ref() == Some(&self.source) {
            self.remove_state(&MERGE_STATE);
            return Ok(Merged::NoChanges);
        }
        let (tree, exit_code) = if base.as_ref() == Some(&self.head) {
            (self.tree_of(&self.source)?, 1)
        } else {
            let computed = match self.compute()? {
                Ok(computed) => computed,
                Err(refused) => return Ok(refused),
            };
            if computed.conflict {
                return self.leave_conflict(&computed, None, sink);
            }
            (computed.tree, 2)
        };
        if tree == self.tree_of(&self.head)? {
            return Ok(Merged::NoChanges);
        }
        let message = self.squash_message()?;
        let kept = match self.change_checkout(&tree, exit_code, sink)? {
            Ok(kept) => kept,
            Err(refused) => return Ok(refused),
        };
        let mut state = OldState::new();
        let result = self.write_state(&[("SQUASH_MSG", message)], &mut state);
        let squashed = Squashed { tree, state, kept };
        match result {
            Ok(()) => Ok(Merged::Staged(squashed)),
            Err(error) => Err(self.undo_squash(&squashed, &error)),
        }
    }

    /// Take the files and the index of [`Merged::Staged`] back, because of
    /// `error`. If that fails, the message for its commit stays too.
    pub(super) fn undo_squash(&self, squashed: &Squashed, error: &EngineError) -> EngineError {
        let (error, taken_back) = self.take_back(&squashed.kept, &squashed.tree, error);
        if taken_back {
            self.restore_state(&squashed.state);
        }
        error
    }

    /// The commit that is merged into.
    pub(super) fn head(&self) -> &str {
        &self.head
    }

    /// The branch that is merged into, for a message.
    pub(super) fn target(&self) -> Result<String> {
        let branch = self
            .checkout
            .text(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        Ok(branch.unwrap_or_else(|| "the detached HEAD".into()))
    }

    /// Git merges nothing before an earlier merge is concluded.
    fn unfinished(&self) -> Result<Option<Merged>> {
        let unmerged = self.live_ok(&["ls-files", "--unmerged", "-z"])?;
        if !unmerged.is_empty() {
            return Ok(Some(refused(
                128,
                "error: Merging is not possible because you have unmerged files.\n\
                 fatal: Exiting because of an unresolved conflict.",
            )));
        }
        let names = ["MERGE_HEAD", "CHERRY_PICK_HEAD"];
        let commits = commits_of(&self.checkout, names)?;
        for ((name, what), commit) in names.iter().zip(["merge", "cherry-pick"]).zip(commits) {
            if commit.is_some() {
                return Ok(Some(refused(
                    128,
                    &format!(
                        "fatal: You have not concluded your {what} ({name} exists).\n\
                         Please, commit your changes before you merge."
                    ),
                )));
            }
        }
        Ok(None)
    }

    /// Merge the two commits. The checkout is only asked whether something is
    /// staged, which Git refuses for a merge that is no fast-forward.
    fn compute(&self) -> Result<std::result::Result<Computed, Merged>> {
        let staged = self.live_ok(&[
            "diff-index",
            "--cached",
            IGNORE_NESTED_EDITS,
            "--name-only",
            "-z",
            &self.head,
        ])?;
        if !staged.is_empty() {
            let mut output = String::new();
            list_paths(
                &mut output,
                "error: Your local changes to the following files would be overwritten by merge:",
                nul_separated(&staged),
            );
            return Ok(Err(refused(2, &output)));
        }
        self.copy_attributes()?;
        // Conflict markers show the names, so Git has to resolve them itself.
        let output = self.checkout.run_on_objects(&[
            "merge-tree",
            "--write-tree",
            "-z",
            "--messages",
            "HEAD",
            &self.name,
        ])?;
        if !matches!(output.status.code(), Some(0 | 1)) {
            return Ok(Err(refused(code(&output), &text(&output.stderr))));
        }
        let computed = parse_merge_tree(&output.stdout, !output.status.success())?;
        let now = commits_of(&self.checkout, ["HEAD", &self.name])?;
        if now.each_ref().map(Option::as_ref) != [Some(&self.head), Some(&self.source)] {
            return Err(EngineError::Git(format!(
                "nothing was merged: HEAD or {} changed meanwhile; retry",
                self.described
            )));
        }
        Ok(Ok(computed))
    }

    fn head_moved(&self) -> Result<bool> {
        let [head] = commits_of(&self.checkout, ["HEAD"])?;
        Ok(head.as_ref() != Some(&self.head))
    }

    /// Git reads the attributes for a merge, such as `merge=union`, from the
    /// files of the work tree. Put those of `HEAD` where `merge-tree` runs.
    fn copy_attributes(&self) -> Result<()> {
        let listed = self.checkout.run(&["ls-tree", "-r", "-z", &self.head])?;
        let listed = checked("ls-tree", listed)?;
        let mut entries = Vec::new();
        for entry in nul_separated(&listed) {
            let (fields, path) = split_entry(entry)?;
            let name = path.rsplit(|byte| *byte == b'/').next();
            if name == Some(b".gitattributes") && fields.starts_with("100") {
                entries.extend_from_slice(entry);
                entries.push(0);
            }
        }
        if entries.is_empty() {
            return Ok(());
        }
        let args = ["update-index", "-z", "--index-info"];
        checked("update-index", self.checkout.run_with(&args, &entries)?)?;
        let args = ["checkout-index", "--all", "--force"];
        checked("checkout-index", self.checkout.run_on_objects(&args)?)?;
        Ok(())
    }

    /// Move `HEAD` to `commit`, with the index and the files. The reflog says
    /// `how`, and `exit_code` is that of a refusal.
    fn move_to(
        &self,
        commit: &str,
        how: &str,
        exit_code: i32,
        sink: &mut dyn GitFrontend,
    ) -> Result<Option<Merged>> {
        let kept = match self.change_checkout(commit, exit_code, sink)? {
            Ok(kept) => kept,
            Err(refused) => return Ok(Some(refused)),
        };
        let log = format!("merge {}: {how}", self.name);
        let args = ["update-ref", "-m", &log, "HEAD", commit, &self.head];
        let moved = self.checkout.run(&args);
        if let Err(error) = moved.and_then(|output| checked("update-ref", output)) {
            // Another program moved the branch, or has it locked.
            return Err(self.take_back(&kept, commit, &error).0);
        }
        self.remove_state(&MERGE_STATE);
        Ok(None)
    }

    /// Change the files and the live index from `HEAD` to `tree`, or nothing if
    /// something is in the way.
    fn change_checkout(
        &self,
        tree: &str,
        exit_code: i32,
        sink: &mut dyn GitFrontend,
    ) -> Result<std::result::Result<Kept, Merged>> {
        let changes = self.changes(&self.head, tree)?;
        self.refresh()?;
        let mut locked = match self.checkout.lock_index() {
            Ok(locked) => Some(locked),
            Err(error) => return Ok(Err(refused(128, &cause(&error)))),
        };
        let kept = match self.apply(
            tree,
            exit_code,
            &changes,
            &BTreeMap::new(),
            &mut locked,
            sink,
        )? {
            Ok(kept) => kept,
            Err(refused) => return Ok(Err(refused)),
        };
        self.publish(locked, &kept, Ok(()))?;
        Ok(Ok(kept))
    }

    /// Replace the locked index by the private one if `result` is `Ok`. If
    /// anything failed, take the files back, and keep the lock until then.
    fn publish(
        &self,
        mut locked: Option<PendingMetadataPublication>,
        kept: &Kept,
        result: Result<()>,
    ) -> Result<()> {
        let publish = || {
            result?;
            self.checkout.save_index(MERGED)?;
            if let Some(filled) = &mut locked {
                let index = self.checkout.read_index(MERGED)?;
                self.checkout.fill_lock(filled, &index)?;
            }
            locked
                .take()
                .map_or(Ok(()), |locked| self.checkout.publish_index(locked))
        };
        publish().map_err(|error| self.undo(kept, &error, false, &mut locked))
    }

    /// Change the files and the private index from `HEAD` to `tree`, while the
    /// live index is locked. Nothing changes if something is in the way, or if
    /// awman can't prepare to take the change back. As with Git, `ORIG_HEAD`
    /// says before where `HEAD` is, and so nothing changes if that can't be
    /// written.
    fn apply(
        &self,
        tree: &str,
        exit_code: i32,
        changes: &[Change],
        conflicts: &BTreeMap<Vec<u8>, Vec<String>>,
        locked: &mut Option<PendingMetadataPublication>,
        sink: &mut dyn GitFrontend,
    ) -> Result<std::result::Result<Kept, Merged>> {
        if let Some(reason) = self.nested_in_the_way(changes)? {
            return Ok(Err(refused(exit_code, &reason)));
        }
        let moved_submodules = self.moved_submodules(changes)?;
        self.checkout.save_index(SAVED)?;
        if index_times::is_split(&self.checkout.read_index(SAVED)?.bytes) {
            let args = ["update-index", "--force-write-index"];
            checked("update-index", self.checkout.run_on_files(&args, b"")?)?;
            self.checkout.save_index(SAVED)?;
        }
        let args = ["read-tree", "-n", "-m", "-u", &self.head, tree];
        let output = self.checkout.run_on_files(&args, b"")?;
        if !output.status.success() {
            let in_the_way = self.in_the_way(changes)?;
            let reason = in_the_way.unwrap_or_else(|| text(&output.stderr));
            return Ok(Err(refused(exit_code, &reason)));
        }
        let nothing = |error: EngineError| {
            EngineError::Git(format!("nothing was merged: {}", self.reason(&error)))
        };
        let [old] = commits_of(&self.checkout, ["ORIG_HEAD"])?;
        let kept = self.keep(tree, changes, conflicts.keys(), locked, sink);
        let kept = kept.map_err(nothing)?;
        if let Err(error) = self.set_ref("ORIG_HEAD", &self.head) {
            let root = WorkTree::open(self.checkout.root()).map_err(io)?;
            self.record_times(&kept, &root, locked);
            return Err(nothing(error));
        }
        // This writes one file after the other, and is not a refusal any more.
        let args = ["read-tree", "-m", "-u", &self.head, tree];
        let output = self.checkout.run_on_files(&args, b"");
        let cut_short = !matches!(&output, Ok(output) if output.status.code().is_some());
        let output = output.and_then(|output| {
            let reason = text(&output.stderr);
            match output.status.success() {
                true => Ok(reason),
                false if reason.is_empty() => Err(EngineError::Git(format!(
                    "git read-tree failed: {}",
                    output.status
                ))),
                false => Err(EngineError::Git(reason)),
            }
        });
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                let error = self.undo(&kept, &error, cut_short, locked);
                // Only tidiness: a leftover `ORIG_HEAD` does no harm.
                let _ = match &old {
                    Some(old) => self.set_ref("ORIG_HEAD", old),
                    None => self.delete_ref("ORIG_HEAD"),
                };
                return Err(error);
            }
        };
        for line in output.lines().map(str::to_owned).chain(moved_submodules) {
            warn(sink, line);
        }
        Ok(Ok(kept))
    }

    /// Let the live index know that a file with other times but the same content
    /// is no local change. The command fails if there is a local change, and
    /// `read-tree` decides about those.
    fn refresh(&self) -> Result<()> {
        let args = ["update-index", "-q", "--ignore-submodules", "--refresh"];
        self.checkout.run_live(&args)?;
        Ok(())
    }

    /// Why a file of the merge can't be written without deleting a submodule's
    /// files or something of another repository, if there is such a file.
    fn nested_in_the_way(&self, changes: &[Change]) -> Result<Option<String>> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let removed: HashSet<&[u8]> = changes
            .iter()
            .filter(|c| c.old_mode != NOTHING && c.new_mode == NOTHING)
            .map(|c| c.path.as_slice())
            .collect();
        let mut output = String::new();
        for change in changes {
            let was_submodule = change.old_mode == SUBMODULE;
            if [NOTHING, SUBMODULE].contains(&change.new_mode.as_str())
                || !(was_submodule || change.old_mode == NOTHING)
            {
                continue;
            }
            let Some(Obstacle { path, repository }) =
                self.obstacle(&root, &change.path, &removed)?
            else {
                continue;
            };
            let shown = display(path);
            let what = match repository {
                _ if was_submodule => "is recorded as a submodule and is not empty".to_owned(),
                Some(repository) if repository == path => {
                    "is a Git repository of its own, or holds one".to_owned()
                }
                Some(repository) => {
                    format!("belongs to the Git repository {}", display(repository))
                }
                None => continue,
            };
            let replacement = match path == change.path.as_slice() {
                true => "a file".to_owned(),
                false => format!("a directory with {}", display(&change.path)),
            };
            output.push_str(&format!(
                "error: {shown} {what}, and the merge would replace it by {replacement}. Move it \
                 out of the way, then merge again.\n"
            ));
        }
        Ok((!output.is_empty()).then_some(output))
    }

    /// What is in the way of a new file at `path`: a file there or in place of a
    /// directory above, or a directory with something in it.
    /// `removed` are the tracked files that the merge deletes.
    fn obstacle<'p>(
        &self,
        root: &WorkTree,
        path: &'p [u8],
        removed: &HashSet<&[u8]>,
    ) -> Result<Option<Obstacle<'p>>> {
        let mut repository = None;
        for parent in parents(path).chain([path]) {
            let relative = path_from_git_bytes(parent);
            match root.entry(&relative).map_err(io_at(parent))? {
                WorkTreeEntry::File { .. } | WorkTreeEntry::Link(_) => {
                    return Ok(Some(Obstacle {
                        path: parent,
                        repository,
                    }))
                }
                WorkTreeEntry::Directory { empty: false } if parent == path => {
                    if repository.is_none() && has_repository(self.checkout.root(), path, removed)?
                    {
                        repository = Some(path);
                    }
                    return Ok(Some(Obstacle { path, repository }));
                }
                WorkTreeEntry::Directory { empty: false } => {
                    if is_repository(root, parent)? {
                        repository = Some(parent);
                    }
                }
                WorkTreeEntry::Directory { empty: true } | WorkTreeEntry::Absent => break,
            }
        }
        Ok(None)
    }

    /// The local changes and untracked files that `read-tree` stopped at, which
    /// itself names only the first.
    fn in_the_way(&self, changes: &[Change]) -> Result<Option<String>> {
        let changed: HashSet<&[u8]> = changes.iter().map(|c| c.path.as_slice()).collect();
        let edited = ["diff-files", IGNORE_NESTED_EDITS, "--name-only", "-z"];
        let edited = self.live_ok(&edited)?;
        let staged = ["diff-index", "--cached", IGNORE_NESTED_EDITS];
        let staged = [&staged[..], &["--name-only", "-z", &self.head]].concat();
        let staged = self.live_ok(&staged)?;
        let local: BTreeSet<&[u8]> = nul_separated(&edited)
            .chain(nul_separated(&staged))
            .filter(|path| changed.contains(path))
            .collect();

        let others = ["ls-files", "--others", "--exclude-standard", "-z"];
        let others = self.live_ok(&others)?;
        let below = |path: &[u8], parent: &[u8]| {
            path.strip_prefix(parent.strip_suffix(b"/").unwrap_or(parent))
                .is_some_and(|rest| rest.starts_with(b"/"))
        };
        let written = || changes.iter().filter(|c| c.new_mode != NOTHING);
        let untracked: BTreeSet<&[u8]> = nul_separated(&others)
            .filter(|other| {
                written().any(|c| {
                    c.path == *other || below(other, &c.path) || {
                        !other.ends_with(b"/") && below(&c.path, other)
                    }
                })
            })
            .collect();

        let mut output = String::new();
        if !local.is_empty() {
            list_paths(
                &mut output,
                "error: Your local changes to the following files would be overwritten by merge:",
                local.into_iter(),
            );
            output.push_str("Please commit your changes or stash them before you merge.\n");
        }
        if !untracked.is_empty() {
            list_paths(
                &mut output,
                "error: The following untracked working tree files would be overwritten by merge:",
                untracked.into_iter(),
            );
            output.push_str("Please move or remove them before you merge.\n");
        }
        Ok((!output.is_empty()).then_some(output))
    }

    fn changes(&self, from: &str, to: &str) -> Result<Vec<Change>> {
        let args = ["diff-tree", "-r", "-z", "--raw", "--no-renames"];
        // The option also makes sure that no setting hides a submodule.
        let args = [&args[..], &[IGNORE_NESTED_EDITS, from, to]].concat();
        let output = checked("diff-tree", self.checkout.run(&args)?)?;
        let mut changes = Vec::new();
        let mut fields = nul_separated(&output);
        // `:<old mode> <new mode> <old object> <new object> <status>`
        while let (Some(entry), Some(path)) = (fields.next(), fields.next()) {
            let entry = String::from_utf8_lossy(entry);
            let mut modes = entry.trim_start_matches(':').split(' ');
            let mut mode = || modes.next().unwrap_or_default().to_owned();
            changes.push(Change {
                old_mode: mode(),
                new_mode: mode(),
                path: path.to_vec(),
            });
        }
        Ok(changes)
    }

    /// As with `git merge`, the files of a submodule stay as they are when it
    /// moves to another commit. A notice for each one that has files.
    fn moved_submodules(&self, changes: &[Change]) -> Result<Vec<String>> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let mut notices = Vec::new();
        for Change { path, .. } in changes
            .iter()
            .filter(|c| c.old_mode == SUBMODULE && c.new_mode == SUBMODULE)
        {
            let entry = root
                .entry(&path_from_git_bytes(path))
                .map_err(io_at(path))?;
            if matches!(entry, WorkTreeEntry::Directory { empty: false }) {
                notices.push(format!(
                    "{}: the merge records another commit for this submodule; its files were not changed. `git submodule update` in {} checks that commit out",
                    display(path),
                    self.checkout.root().display()
                ));
            }
        }
        Ok(notices)
    }

    /// Leave the checkout in a merge, as `git merge` does after a conflict.
    /// Without `message`, as `git merge --squash` does.
    fn leave_conflict(
        &self,
        computed: &Computed,
        message: Option<&str>,
        sink: &mut dyn GitFrontend,
    ) -> Result<Merged> {
        let state = self.conflict_state(computed, message)?;
        self.refresh()?;
        // Until the new index is complete, nobody can commit the files with
        // conflict markers as if they were resolved.
        let mut locked = Some(self.checkout.lock_index()?);
        let changes = self.changes(&self.head, &computed.tree)?;
        if let Some(refused) = self.outside_in_the_way(computed)? {
            return Ok(refused);
        }
        let kept = match self.apply(
            &computed.tree,
            2,
            &changes,
            &computed.unmerged,
            &mut locked,
            sink,
        )? {
            Ok(kept) => kept,
            Err(refused) => return Ok(refused),
        };
        let mut old = OldState::new();
        let result = self.write_conflict(computed, &kept, &state, &mut old);
        self.publish(locked, &kept, result)
            .inspect_err(|_| self.restore_state(&old))?;

        // The merge is complete now. What follows is for convenience.
        let _ = self.set_ref("AUTO_MERGE", &computed.tree);
        let mut output = computed.messages.clone();
        if message.is_none() {
            output.push_str("Squash commit -- not updating HEAD\n");
        }
        // Does nothing unless the user has switched rerere on.
        match self.live(&["rerere"]) {
            Ok(rerere) => {
                for part in [&rerere.stdout, &rerere.stderr] {
                    output.push_str(&String::from_utf8_lossy(part));
                }
            }
            Err(error) => warn(sink, error.to_string()),
        }
        output.push_str("Automatic merge failed; fix conflicts and then commit the result.");
        Ok(Merged::Conflict {
            output,
            paths: computed.unmerged.keys().cloned().collect(),
        })
    }

    /// The files of the Git directory that say what is being merged.
    fn conflict_state(
        &self,
        computed: &Computed,
        message: Option<&str>,
    ) -> Result<Vec<(&'static str, Vec<u8>)>> {
        let mut proposed = message.unwrap_or_default().as_bytes().to_vec();
        self.conflict_hint(&mut proposed, computed)?;
        let mut state = match message {
            Some(_) => vec![
                ("MERGE_HEAD", format!("{}\n", self.source).into_bytes()),
                ("MERGE_MODE", Vec::new()),
            ],
            None => vec![("SQUASH_MSG", self.squash_message()?)],
        };
        state.push(("MERGE_MSG", proposed));
        Ok(state)
    }

    /// Complete the private index and the files, and write `state`. `old` gets
    /// what `state` replaces.
    fn write_conflict(
        &self,
        computed: &Computed,
        kept: &Kept,
        state: &[(&'static str, Vec<u8>)],
        old: &mut OldState,
    ) -> Result<()> {
        self.write_marked_files(computed, kept)?;
        let mut entries = Vec::new();
        for (path, stages) in &computed.unmerged {
            let mut add = |value: &str| {
                entries.extend_from_slice(value.as_bytes());
                entries.push(b'\t');
                entries.extend_from_slice(path);
                entries.push(0);
            };
            // Mode 0 removes the merged entry.
            add(&format!("0 {}", "0".repeat(self.head.len())));
            stages.iter().for_each(|stage| add(stage));
        }
        if !entries.is_empty() {
            let args = ["update-index", "-z", "--index-info"];
            checked("update-index", self.checkout.run_on_files(&args, &entries)?)?;
        }
        if self.head_moved()? {
            return Err(EngineError::Git("HEAD changed meanwhile; retry".into()));
        }
        self.write_state(state, old)
    }

    /// Refuse a conflict outside a sparse checkout if there is a file in its
    /// place that is not the one of the index. Without a sparse checkout,
    /// `read-tree` finds an edit of a file with the skip-worktree mark.
    fn outside_in_the_way(&self, computed: &Computed) -> Result<Option<Merged>> {
        let boolean = ["config", "--type=bool", "--get", "core.sparseCheckout"];
        if self.checkout.text(&boolean)?.as_deref() != Some("true") {
            return Ok(None);
        }
        let marked = self.skip_worktree(computed)?;
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        for path in self.checkout.unequal(&slices(&marked))? {
            let relative = path_from_git_bytes(&path);
            if !root.is_missing(&relative).map_err(io_at(&path))? {
                let reason = format!(
                    "error: {} is outside the sparse checkout and has a conflict, but there is a \
                     file in its place. Move it out of the way, then merge again.",
                    display(&path)
                );
                return Ok(Some(refused(2, &reason)));
            }
        }
        Ok(None)
    }

    /// `read-tree` may leave out files with the skip-worktree mark, such as those
    /// outside a sparse checkout, but one with a conflict has to be there.
    fn write_marked_files(&self, computed: &Computed, kept: &Kept) -> Result<()> {
        let marked = self.skip_worktree(computed)?;
        let unwritten = self.checkout.unequal(&slices(&marked))?;
        if unwritten.is_empty() {
            return Ok(());
        }
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        for path in &unwritten {
            let relative = path_from_git_bytes(path);
            if root.is_missing(&relative).map_err(io_at(path))? {
                continue;
            }
            let now = look(&root, path)?;
            // Nobody has changed it since it was found equal to the index.
            let unchanged = kept.is(path, &now) && matches!(now, Seen::File(_) | Seen::Link(_));
            if !unchanged {
                return Err(EngineError::Git(format!(
                    "there is a file in the way of {}",
                    display(path)
                )));
            }
            root.remove_file(&relative).map_err(io_at(path))?;
        }
        let args = ["checkout-index", "--ignore-skip-worktree-bits"];
        let args = [&args[..], &["-z", "--stdin"]].concat();
        let unwritten: Vec<_> = unwritten.iter().map(Vec::as_slice).collect();
        let input = nul_joined(&unwritten);
        checked("checkout-index", self.checkout.run_on_files(&args, &input)?)?;
        Ok(())
    }

    /// The unmerged paths whose entry has the skip-worktree mark. A sparse
    /// checkout sets it, and `git update-index --skip-worktree`.
    fn skip_worktree(&self, computed: &Computed) -> Result<Vec<Vec<u8>>> {
        let listed = self.checkout.run_on_files(&["ls-files", "-t", "-z"], b"")?;
        let listed = checked("ls-files", listed)?;
        Ok(nul_separated(&listed)
            .filter_map(|entry| entry.strip_prefix(b"S "))
            .filter(|path| computed.unmerged.contains_key(*path))
            .map(<[u8]>::to_vec)
            .collect())
    }

    /// The comment that Git adds to the message of a merge with conflicts.
    fn conflict_hint(&self, message: &mut Vec<u8>, computed: &Computed) -> Result<()> {
        let mut comment = String::from("#");
        // Newer versions have the second name, which also allows a string.
        for key in ["core.commentChar", "core.commentString"] {
            if let Some(value) = self.config(key)?.filter(|value| !value.is_empty()) {
                if !value.eq_ignore_ascii_case("auto") {
                    comment = value;
                }
            }
        }
        message.push(b'\n');
        if self.config("commit.cleanup")?.as_deref() == Some("scissors") {
            message.extend_from_slice(
                format!(
                    "{comment} ------------------------ >8 ------------------------\n\
                     {comment} Do not modify or remove the line above.\n\
                     {comment} Everything below it will be ignored.\n\
                     {comment}\n"
                )
                .as_bytes(),
            );
        }
        message.extend_from_slice(format!("{comment} Conflicts:\n").as_bytes());
        for path in computed.unmerged.keys() {
            message.extend_from_slice(format!("{comment}\t").as_bytes());
            message.extend_from_slice(path);
            message.push(b'\n');
        }
        Ok(())
    }

    /// The message of a merge commit: `first`, or Git's own first line.
    fn message(&self, first: Option<&str>) -> Result<String> {
        let line = format!("{}\t\t{} of .\n", self.source, self.described);
        let file = self.checkout.private_file("merged", line.as_bytes())?;
        let file = file.to_string_lossy();
        let mut args = vec!["-c", "core.commentChar=#", "fmt-merge-msg", "-F", &file];
        if let Some(first) = first {
            args.extend(["-m", first]);
        }
        let message = checked("fmt-merge-msg", self.checkout.run(&args)?)?;
        // With `merge.log`, it also credits people in comments, which are for
        // an editor.
        Ok(String::from_utf8_lossy(&message)
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("# By ") && !line.starts_with("# Via "))
            .collect())
    }

    /// What `git merge --squash` proposes as the message of the next commit.
    fn squash_message(&self) -> Result<Vec<u8>> {
        let range = format!("{}..{}", self.head, self.source);
        let args = ["rev-list", "--pretty=medium", &range];
        let commits = checked("rev-list", self.checkout.run(&args)?)?;
        let mut message = b"Squashed commit of the following:\n\n".to_vec();
        message.extend_from_slice(commits.strip_suffix(b"\n").unwrap_or(&commits));
        Ok(message)
    }

    /// Replace files of the Git directory. `old` gets what each one had.
    fn write_state(&self, state: &[(&'static str, Vec<u8>)], old: &mut OldState) -> Result<()> {
        let directory = WorkTree::open(self.checkout.git_dir()).map_err(io)?;
        for (name, content) in state {
            let entry = directory.entry(Path::new(name));
            let before = match entry.map_err(io_at(name.as_bytes()))? {
                WorkTreeEntry::File { mut file, .. } => {
                    let mut content = Vec::new();
                    file.read_to_end(&mut content)
                        .map_err(io_at(name.as_bytes()))?;
                    Some(content)
                }
                _ => None,
            };
            self.replace_state(name, content)?;
            old.push((name, before));
        }
        Ok(())
    }

    /// Go back to what [`Self::write_state`] found. Only tidiness, as Git goes
    /// on from none of these files alone.
    fn restore_state(&self, old: &OldState) {
        for (name, before) in old {
            match before {
                Some(content) => {
                    let _ = self.replace_state(name, content);
                }
                None => self.remove_state(&[name]),
            }
        }
    }

    /// Replace a file of the Git directory, without following a link there.
    fn replace_state(&self, name: &str, content: &[u8]) -> Result<()> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // As Git: what the umask leaves of it.
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
        let mut file = builder
            .prefix("awman-merge-")
            .tempfile_in(self.checkout.git_dir())
            .map_err(io)?;
        file.write_all(content).map_err(io)?;
        file.persist(self.checkout.git_dir().join(name))
            .map_err(|error| io_at(name.as_bytes())(error.error))?;
        Ok(())
    }

    /// Remove files of the Git directory. One that stays does no harm.
    fn remove_state(&self, names: &[&str]) {
        for name in names {
            let _ = fs::remove_file(self.checkout.git_dir().join(name));
        }
    }

    fn delete_ref(&self, name: &str) -> Result<()> {
        let args = ["update-ref", "--no-deref", "-d", name];
        checked("update-ref", self.checkout.run(&args)?)?;
        Ok(())
    }

    fn set_ref(&self, name: &str, value: &str) -> Result<()> {
        let args = ["update-ref", "--no-deref", name, value];
        checked("update-ref", self.checkout.run(&args)?)?;
        Ok(())
    }

    fn tree_of(&self, commit: &str) -> Result<String> {
        let tree = format!("{commit}^{{tree}}");
        self.checkout
            .text(&["rev-parse", "--verify", "--quiet", &tree])?
            .ok_or_else(|| EngineError::Git(format!("{commit} has no tree")))
    }

    /// A best common ancestor. If one side has the other in its history, that
    /// is the only one.
    fn base(&self) -> Result<Option<String>> {
        let args = ["merge-base", &self.head, &self.source];
        let output = self.checkout.run(&args)?;
        match output.status.code() {
            Some(1) => Ok(None),
            _ => checked("merge-base", output).map(|base| Some(text(&base))),
        }
    }

    fn config(&self, key: &str) -> Result<Option<String>> {
        self.checkout.text(&["config", "--get", key])
    }

    /// Run Git in the checkout itself, with the user's current settings.
    fn live<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output> {
        let mut command = self.checkout.live_command()?;
        self.checkout.guard().output(command.args(args))
    }

    fn live_ok(&self, args: &[&str]) -> Result<Vec<u8>> {
        checked(args[0], self.checkout.run_live(args)?)
    }
}

/// `git merge` as `merge_branch` and `merge_branch_logged` report it.
pub(super) fn branch_command(branch: &str, squash: bool) -> Vec<String> {
    let message = format!("Merge {branch}");
    let args: &[&str] = match squash {
        true => &["merge", "--squash", branch],
        false => &["merge", "--no-edit", "-m", &message, branch],
    };
    args.iter().map(|arg| arg.to_string()).collect()
}

/// Tell the user what was merged into what, in one line.
pub(super) fn report(
    merge: &Merge<'_>,
    merged: &Merged,
    what: &str,
    sink: &mut dyn GitFrontend,
) -> Result<()> {
    let target = merge.target()?;
    let text = match merged {
        Merged::Done {
            commit,
            fast_forward,
        } => {
            let short = &commit[..commit.len().min(8)];
            match fast_forward {
                true => format!("merged {what} into {target} (fast-forward to {short})"),
                false => format!("merged {what} into {target} ({short})"),
            }
        }
        Merged::AlreadyUpToDate => format!("Already up to date: {target} has {what}"),
        Merged::Conflict { output, .. } | Merged::Refused { output, .. } => {
            for line in output.lines().filter(|line| !line.trim().is_empty()) {
                warn(sink, line.to_owned());
            }
            return Ok(());
        }
        Merged::Staged(_) | Merged::NoChanges => return Ok(()),
    };
    info(sink, text);
    Ok(())
}

/// The commit that each of these names, if there is one.
fn commits_of<const N: usize>(
    checkout: &Checkout<'_>,
    names: [&str; N],
) -> Result<[Option<String>; N]> {
    let commits = names.map(|name| format!("{name}^{{commit}}"));
    checkout.resolve(commits.each_ref().map(String::as_str))
}

/// `<tree>`, the unmerged entries, an empty field, and then for each message
/// the number of its paths, the paths, its kind and its text.
fn parse_merge_tree(output: &[u8], conflict: bool) -> Result<Computed> {
    let unreadable = || EngineError::Git("unreadable output of git merge-tree".into());
    let mut fields = output.split(|byte| *byte == 0);
    let tree = text(fields.next().unwrap_or_default());
    if !super::session_worktree::is_full_oid(&tree) {
        return Err(unreadable());
    }
    let mut unmerged: BTreeMap<Vec<u8>, Vec<String>> = BTreeMap::new();
    for entry in fields.by_ref().take_while(|field| !field.is_empty()) {
        let (value, path) = split_entry(entry)?;
        unmerged.entry(path.to_vec()).or_default().push(value);
    }
    let mut messages = String::new();
    while let Some(count) = fields.next().filter(|count| !count.is_empty()) {
        // The advice about submodules in conflict comes last, as plain text.
        let Ok(count) = text(count).parse::<usize>() else {
            messages.push_str(&String::from_utf8_lossy(count));
            continue;
        };
        // After the paths and the kind.
        let message = fields.by_ref().nth(count + 1).ok_or_else(unreadable)?;
        messages.push_str(&String::from_utf8_lossy(message));
    }
    Ok(Computed {
        tree,
        conflict,
        unmerged,
        messages,
    })
}

/// Whether the directory `path` is a repository: it has a `.git`, or is a bare
/// one. Links aren't followed.
fn is_repository(root: &WorkTree, path: &[u8]) -> Result<bool> {
    let entry = |name: &str| {
        let relative = path_from_git_bytes(path).join(name);
        root.entry(&relative).map_err(io_at(path))
    };
    // Git also takes a link to a directory for one of these.
    let is_there = |name: &str| {
        let entry = entry(name)?;
        let found = matches!(
            entry,
            WorkTreeEntry::Directory { .. } | WorkTreeEntry::Link(_)
        );
        Ok::<_, EngineError>(found)
    };
    Ok(!matches!(entry(".git")?, WorkTreeEntry::Absent)
        || !matches!(entry("HEAD")?, WorkTreeEntry::Absent)
            && is_there("objects")?
            && is_there("refs")?)
}

/// Whether the directory `path` or one below is a repository. Links aren't
/// followed. A bare one whose files are all in `removed` doesn't count: the
/// outer repository tracks them, so they are in its history.
fn has_repository(root: &Path, path: &[u8], removed: &HashSet<&[u8]>) -> Result<bool> {
    let open = WorkTree::open(root).map_err(io)?;
    let mut directories = vec![(path.to_vec(), false)];
    while let Some((directory, bare)) = directories.pop() {
        let bare = bare || is_repository(&open, &directory)?;
        let entries = fs::read_dir(root.join(path_from_git_bytes(&directory)));
        for entry in entries.map_err(io_at(&directory))? {
            let entry = entry.map_err(io_at(&directory))?;
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                return Ok(true);
            }
            let below = [&directory, &b"/"[..], &path_to_git_bytes(&name)].concat();
            if entry.file_type().map_err(io_at(&below))?.is_dir() {
                directories.push((below, bare));
            } else if bare && !removed.contains(below.as_slice()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn path_to_git_bytes(name: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    return std::os::unix::ffi::OsStrExt::as_bytes(name).to_vec();
    #[cfg(not(unix))]
    return name.to_string_lossy().into_owned().into_bytes();
}

fn slices(paths: &[Vec<u8>]) -> Vec<&[u8]> {
    paths.iter().map(Vec::as_slice).collect()
}

fn refused(exit_code: i32, output: &str) -> Merged {
    Merged::Refused {
        exit_code,
        output: output.trim().to_owned(),
    }
}

fn list_paths<'p>(output: &mut String, title: &str, paths: impl Iterator<Item = &'p [u8]>) {
    output.push_str(title);
    output.push('\n');
    for path in paths {
        output.push_str(&format!("\t{}\n", display(path)));
    }
}

fn checked(what: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "git {what} failed: {}",
            text(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

/// The text of an error that becomes a part of another one.
fn cause(error: &EngineError) -> String {
    match error {
        EngineError::Git(text) => text.clone(),
        other => other.to_string(),
    }
}

fn code(output: &Output) -> i32 {
    // A signal-terminated git has no exit code; report it as a failure.
    output.status.code().unwrap_or(1)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn warn(sink: &mut dyn GitFrontend, text: String) {
    sink.write_message(UserMessage {
        level: MessageLevel::Warning,
        text,
    });
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("merge: {error}"))
}

/// An error that names the path in the checkout.
fn io_at(path: &[u8]) -> impl Fn(std::io::Error) -> EngineError + '_ {
    move |error| EngineError::Git(format!("merge: {}: {error}", display(path)))
}
