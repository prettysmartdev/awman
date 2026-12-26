//! Merges that awman makes in a checkout, computed without its work tree.
//!
//! `git merge` starts other Git commands in the work tree, and those enter each
//! nested repository, with that repository's own configuration. So awman takes
//! the steps itself: `git merge-tree` computes the result from commits alone,
//! `git commit-tree` records it, `git read-tree -m -u` brings the index and the
//! files there, and `git update-ref` moves the branch. `read-tree` is also what
//! keeps local changes: it changes nothing if one is in the way.
//!
//! A conflict is left as `git merge` leaves it: marker files, unmerged index
//! entries, and the files in the Git directory that say what is being merged.
//! So `git status`, `git merge --abort` and `git commit` go on from there. The
//! index of a conflict is built aside and replaces the live one, which is locked
//! meanwhile, only when everything else is in place.
//!
//! `read-tree` would delete a submodule's directory to put a file there, and an
//! ignored repository in the way of a file. [`Merge::nested_in_the_way`] refuses
//! those merges first.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;

use super::file_list::{nul_separated, parents, split_entry};
use super::live_commit::{info, Checkout};
use super::nested::{display, IGNORE_NESTED_EDITS};
use super::session_worktree::observe;
use super::{host_command, path_from_git_bytes, GitEngine, GitFrontend};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::error::EngineError;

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
    Staged {
        tree: String,
    },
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

/// The index that `read-tree` changes along with the files.
#[derive(Clone, Copy)]
enum Index {
    Live,
    /// The private copy, while the live one is locked.
    Private,
}

/// A checkout in which something is merged.
pub(super) struct Merge<'a> {
    engine: &'a GitEngine,
    checkout: Checkout<'a>,
    /// The merged revision as conflict markers and the reflog name it.
    name: String,
    /// How a merge message names it: `branch 'x'`.
    described: String,
    head: String,
    source: String,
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

    /// The unmerged paths that more than one side has, each with the entry
    /// `<mode> <object>` that this side has for it, if any.
    pub fn unmerged_ours(&self, root: &Path) -> Result<BTreeMap<String, Option<String>>> {
        let mut sides: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, entry) in self.index_entries(root, "--unmerged")? {
            sides.entry(path).or_default().push(entry);
        }
        let ours = |entries: Vec<String>| {
            let mut entries = entries.iter();
            entries.find_map(|entry| entry.strip_suffix(" 2").map(str::to_owned))
        };
        Ok(sides
            .into_iter()
            .filter(|(_, entries)| entries.len() > 1)
            .map(|(path, entries)| (path, ours(entries)))
            .collect())
    }

    /// Which of these paths, from [`Self::unmerged_ours`], are staged just as
    /// this side had them, without the other side's change.
    pub fn staged_as_ours(
        &self,
        root: &Path,
        ours: &BTreeMap<String, Option<String>>,
    ) -> Result<Vec<String>> {
        let staged: BTreeMap<_, _> = self.index_entries(root, "--stage")?.into_iter().collect();
        Ok(ours
            .iter()
            .filter(|(path, ours)| {
                let staged = staged.get(*path).map(|entry| entry.strip_suffix(" 0"));
                staged == ours.as_deref().map(Some)
            })
            .map(|(path, _)| path.clone())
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
        let head = commit_of(&checkout, "HEAD")?.ok_or_else(|| {
            EngineError::Git(format!("{} has no commit to merge into", root.display()))
        })?;
        let mut name = name.to_owned();
        let mut source = commit_of(&checkout, &name)?;
        if kind == "branch" {
            // Git prefers a tag with the same name.
            let full = format!("refs/heads/{name}");
            let branch = commit_of(&checkout, &full)?;
            if branch.is_some() && branch != source {
                name = full;
                source = branch;
            }
        }
        let described = format!("{kind} '{name}'");
        Ok(source.map(|source| Self {
            engine,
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
        if self.is_ancestor(&self.source, &self.head)? {
            self.remove_state(&MERGE_STATE);
            return Ok(Merged::AlreadyUpToDate);
        }
        let mut make_commit = fast_forward == FastForward::Never;
        if !make_commit {
            if self.is_ancestor(&self.head, &self.source)? {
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
        if self.is_ancestor(&self.source, &self.head)? {
            self.remove_state(&MERGE_STATE);
            return Ok(Merged::NoChanges);
        }
        let (tree, exit_code) = if self.is_ancestor(&self.head, &self.source)? {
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
        if let Some(refused) = self.apply(&tree, exit_code, Index::Live, sink)? {
            return Ok(refused);
        }
        match self.write_state("SQUASH_MSG", &message) {
            Ok(()) => Ok(Merged::Staged { tree }),
            Err(error) => Err(self.undo_squash(&tree, &cause(&error))),
        }
    }

    /// Take the files and the index of [`Merged::Staged`] back, because of
    /// `reason`.
    pub(super) fn undo_squash(&self, tree: &str, reason: &str) -> EngineError {
        self.remove_state(&["SQUASH_MSG"]);
        self.take_back(tree, Index::Live, reason)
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
        for (name, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick")] {
            if commit_of(&self.checkout, name)?.is_some() {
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
        let output = self.checkout.run(&[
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
        let source = commit_of(&self.checkout, &self.name)?;
        if self.head_moved()? || source.as_ref() != Some(&self.source) {
            return Err(EngineError::Git(format!(
                "nothing was merged: HEAD or {} changed meanwhile; retry",
                self.described
            )));
        }
        Ok(Ok(computed))
    }

    fn head_moved(&self) -> Result<bool> {
        Ok(commit_of(&self.checkout, "HEAD")?.as_ref() != Some(&self.head))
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
        checked("checkout-index", self.checkout.run(&args)?)?;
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
        if let Some(refused) = self.apply(commit, exit_code, Index::Live, sink)? {
            return Ok(Some(refused));
        }
        let log = format!("merge {}: {how}", self.name);
        let args = ["update-ref", "-m", &log, "HEAD", commit, &self.head];
        let moved = self.checkout.run(&args);
        if let Err(error) = moved.and_then(|output| checked("update-ref", output)) {
            // Another program moved the branch, or has it locked.
            return Err(self.take_back(commit, Index::Live, &cause(&error)));
        }
        self.remove_state(&MERGE_STATE);
        Ok(None)
    }

    /// Change the files and an index from `HEAD` to `tree`, or nothing if
    /// something is in the way. As with Git, `ORIG_HEAD` says before where
    /// `HEAD` is, and so nothing changes if that can't be written.
    fn apply(
        &self,
        tree: &str,
        exit_code: i32,
        index: Index,
        sink: &mut dyn GitFrontend,
    ) -> Result<Option<Merged>> {
        let changes = self.changes(&self.head, tree)?;
        if let Some(reason) = self.nested_in_the_way(&changes)? {
            return Ok(Some(refused(exit_code, &reason)));
        }
        let moved_submodules = self.moved_submodules(&changes)?;
        let before = commit_of(&self.checkout, "ORIG_HEAD")?;
        self.set_ref("ORIG_HEAD", &self.head)
            .map_err(|error| EngineError::Git(format!("nothing was merged: {}", cause(&error))))?;
        let result = self.read_tree(&self.head, tree, index);
        if !matches!(&result, Ok(output) if output.status.success()) {
            // Only tidiness: a leftover `ORIG_HEAD` does no harm.
            let _ = match &before {
                Some(before) => self.set_ref("ORIG_HEAD", before),
                None => self.delete_ref("ORIG_HEAD"),
            };
        }
        let output = result?;
        let reason = text(&output.stderr);
        if !output.status.success() {
            let reason = self.in_the_way(&changes)?.unwrap_or(reason);
            return Ok(Some(refused(exit_code, &reason)));
        }
        for line in reason.lines().map(str::to_owned).chain(moved_submodules) {
            warn(sink, line);
        }
        Ok(None)
    }

    fn read_tree(&self, from: &str, to: &str, index: Index) -> Result<Output> {
        let args = ["read-tree", "-m", "-u", from, to];
        match index {
            Index::Live => {
                self.refresh()?;
                self.live(&args)
            }
            Index::Private => self.checkout.run_on_files(&args, b""),
        }
    }

    /// Let the live index know that a file with other times but the same content
    /// is no local change. The command fails if there is a local change, and
    /// `read-tree` decides about those.
    fn refresh(&self) -> Result<()> {
        self.live(&["update-index", "-q", "--ignore-submodules", "--refresh"])?;
        Ok(())
    }

    /// Change the files and the index from `tree` back to `HEAD` as it was, and
    /// say that nothing was merged because of `reason`.
    fn take_back(&self, tree: &str, index: Index, reason: &str) -> EngineError {
        let undone = self.read_tree(tree, &self.head, index);
        let files = match undone {
            Ok(output) if output.status.success() => {
                "the tracked files are as they were (an ignored file that the merge replaced is \
                 not restored)"
                    .to_owned()
            }
            _ => format!(
                "the files in {} still have the result of the merge or a part of it",
                self.checkout.root().display()
            ),
        };
        EngineError::Git(format!("nothing was merged, and {files}: {reason}"))
    }

    /// Why a file of the merge can't be written without deleting a submodule's
    /// files or something of another repository, if there is such a file.
    fn nested_in_the_way(&self, changes: &[Change]) -> Result<Option<String>> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        let mut output = String::new();
        for change in changes {
            let was_submodule = change.old_mode == SUBMODULE;
            if [NOTHING, SUBMODULE].contains(&change.new_mode.as_str())
                || !(was_submodule || change.old_mode == NOTHING)
            {
                continue;
            }
            let Some(Obstacle { path, repository }) = self.obstacle(&root, &change.path)? else {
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
            output.push_str(&format!(
                "error: {shown} {what}, and the merge would replace it by {}. Move it out of the \
                 way, then merge again.\n",
                display(&change.path)
            ));
        }
        Ok((!output.is_empty()).then_some(output))
    }

    /// What is in the way of a new file at `path`: a file there or in place of a
    /// directory above, or a directory with something in it.
    fn obstacle<'p>(&self, root: &WorkTree, path: &'p [u8]) -> Result<Option<Obstacle<'p>>> {
        let mut repository = None;
        for parent in parents(path).chain([path]) {
            let relative = path_from_git_bytes(parent);
            match root.entry(&relative).map_err(io)? {
                WorkTreeEntry::File { .. } | WorkTreeEntry::Link(_) => {
                    return Ok(Some(Obstacle {
                        path: parent,
                        repository,
                    }))
                }
                WorkTreeEntry::Directory { empty: false } if parent == path => {
                    if repository.is_none() && has_repository(&self.checkout.root().join(relative))?
                    {
                        repository = Some(path);
                    }
                    return Ok(Some(Obstacle { path, repository }));
                }
                WorkTreeEntry::Directory { empty: false } => {
                    let dot_git = root.entry(&relative.join(".git")).map_err(io)?;
                    if !matches!(dot_git, WorkTreeEntry::Absent) {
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
            let entry = root.entry(&path_from_git_bytes(path)).map_err(io)?;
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
        let locked = self.checkout.lock_index()?;
        let outside = self.outside_sparse(computed)?;
        if let Some(path) = self.first_existing(&outside)? {
            let reason = format!(
                "error: {} is outside the sparse checkout and has a conflict, but there is a \
                 file in its place. Move it out of the way, then merge again.",
                display(path)
            );
            return Ok(refused(2, &reason));
        }
        if let Some(refused) = self.apply(&computed.tree, 2, Index::Private, sink)? {
            return Ok(refused);
        }
        let mut written = Vec::new();
        let result = self
            .write_conflict(computed, &state, &mut written)
            .and_then(|()| self.checkout.publish_index(locked));
        if let Err(error) = result {
            self.remove_state(&state.iter().map(|(name, _)| *name).collect::<Vec<_>>());
            for path in written {
                let _ = fs::remove_file(path);
            }
            let reason = match self.checkout.restore_index() {
                Ok(()) => cause(&error),
                Err(also) => format!("{}; {}", cause(&error), cause(&also)),
            };
            return Err(self.take_back(&computed.tree, Index::Private, &reason));
        }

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

    /// Complete the private index and the files, and write `state`. `written`
    /// gets the files that `read-tree` can't take back.
    fn write_conflict(
        &self,
        computed: &Computed,
        state: &[(&str, Vec<u8>)],
        written: &mut Vec<PathBuf>,
    ) -> Result<()> {
        self.checkout.save_index()?;
        self.write_sparse_files(computed, written)?;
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
        for (name, content) in state {
            self.write_state(name, content)?;
        }
        Ok(())
    }

    /// `read-tree` writes no file outside a sparse checkout, but one with a
    /// conflict has to be there.
    fn write_sparse_files(&self, computed: &Computed, written: &mut Vec<PathBuf>) -> Result<()> {
        let outside = self.outside_sparse(computed)?;
        if outside.is_empty() {
            return Ok(());
        }
        if let Some(path) = self.first_existing(&outside)? {
            return Err(EngineError::Git(format!(
                "there is a file in the way of {}",
                display(path)
            )));
        }
        let root = self.checkout.root();
        written.extend(
            outside
                .iter()
                .map(|path| root.join(path_from_git_bytes(path))),
        );
        let mut input = Vec::new();
        for path in &outside {
            input.extend_from_slice(path);
            input.push(0);
        }
        let args = ["checkout-index", "--ignore-skip-worktree-bits"];
        let args = [&args[..], &["-z", "--stdin"]].concat();
        checked("checkout-index", self.checkout.run_on_files(&args, &input)?)?;
        Ok(())
    }

    /// The unmerged paths that the sparse checkout leaves out of the files.
    fn outside_sparse(&self, computed: &Computed) -> Result<Vec<Vec<u8>>> {
        let listed = self.checkout.run_on_files(&["ls-files", "-t", "-z"], b"")?;
        let listed = checked("ls-files", listed)?;
        Ok(nul_separated(&listed)
            .filter_map(|entry| entry.strip_prefix(b"S "))
            .filter(|path| computed.unmerged.contains_key(*path))
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn first_existing<'p>(&self, paths: &'p [Vec<u8>]) -> Result<Option<&'p [u8]>> {
        let root = WorkTree::open(self.checkout.root()).map_err(io)?;
        for path in paths {
            if !root.is_missing(&path_from_git_bytes(path)).map_err(io)? {
                return Ok(Some(path));
            }
        }
        Ok(None)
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

    /// Replace a file of the Git directory, without following a link there.
    fn write_state(&self, name: &str, content: &[u8]) -> Result<()> {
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
            .map_err(|error| io(error.error))?;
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

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        let output = self.checkout.run(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => checked("merge-base", output).map(|_| false),
        }
    }

    fn config(&self, key: &str) -> Result<Option<String>> {
        self.checkout.text(&["config", "--get", key])
    }

    /// Run Git in the checkout itself. Only for commands that start no other.
    fn live<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output> {
        let guard = self.checkout.guard();
        let root = self.checkout.root();
        let mut command = host_command::command_guarded(self.engine.env(), root, guard)?;
        guard.output(command.args(args))
    }

    fn live_ok<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Vec<u8>> {
        let what = args[0].as_ref().to_string_lossy().into_owned();
        checked(&what, self.live(args)?)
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
        Merged::Staged { .. } | Merged::NoChanges => return Ok(()),
    };
    info(sink, text);
    Ok(())
}

fn commit_of(checkout: &Checkout<'_>, name: &str) -> Result<Option<String>> {
    let commit = format!("{name}^{{commit}}");
    checkout.text(&["rev-parse", "--verify", "--quiet", &commit])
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

/// Whether there is a `.git` in this directory or below. Links aren't followed.
fn has_repository(directory: &Path) -> Result<bool> {
    let mut directories = vec![directory.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                return Ok(true);
            }
            if entry.file_type().map_err(io)?.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(false)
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
