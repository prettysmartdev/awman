//! Stage and commit in a live checkout: the user's own, or a session worktree.
//!
//! The work tree can change at any time, and Git commands that look at it enter
//! each nested repository, with that repository's own configuration. So the
//! index is built from files that awman reads itself ([`super::file_list`]),
//! and `git commit` runs with an empty private directory as its work tree. It
//! finds no nested repository there, and still does everything else as usual:
//! merge state, messages, identity and reflog.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use super::file_list::{
    checked, nul_separated, parents, plain, split_entry, write_copy, write_new,
};
use super::file_list::{FileList, LeftOut, LeftOutKind, Updated};
use super::nested::{display, summary, IGNORE_NESTED_EDITS};
use super::remote_push::{left_out_warning, publish_error};
use super::transport::TransportGuard;
use super::{host_command, log_git_output, path_from_git_bytes, GitEngine, GitFrontend};
use crate::data::fs::git_metadata::{
    GitMetadataCopy, MetadataPublishError, PendingMetadataPublication,
};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// One Git command reads or writes at most this long. Large files take time.
pub(super) const TIMEOUT: Duration = Duration::from_secs(600);

/// What `git commit` is to do.
#[derive(Clone, Copy)]
pub(super) struct Commit<'a> {
    /// Stage the whole work tree first. Without it, the index is committed.
    pub stage_all: bool,
    /// `-c key=value` arguments.
    pub overrides: &'a [String],
    /// The arguments from `commit` on.
    pub args: &'a [&'a str],
    /// Conclude a merge also if the result equals `HEAD`.
    pub empty_merge: bool,
    /// Commit only on top of this commit.
    pub parent: Option<&'a str>,
}

pub(super) enum CommitResult {
    Committed,
    /// With `warned`, something was left out, and the warnings named it.
    Nothing {
        warned: bool,
    },
    /// `git commit` refused, and its output was reported.
    Failed(Output),
    /// `HEAD` is not [`Commit::parent`]. Nothing was changed.
    HeadMoved,
}

impl CommitResult {
    /// The error of the callers for which nothing to commit is one, too, but
    /// not when what they saw as a change was left out with a warning.
    pub(super) fn into_result(self) -> Result<()> {
        let reason = match &self {
            Self::Committed | Self::Nothing { warned: true } => return Ok(()),
            Self::Nothing { warned: false } => "nothing to commit".into(),
            Self::Failed(output) => String::from_utf8_lossy(&output.stderr),
            Self::HeadMoved => "HEAD changed meanwhile".into(),
        };
        Err(EngineError::Git(format!(
            "git commit failed: {}",
            reason.trim()
        )))
    }
}

/// For callers without a frontend.
pub(super) struct LogSink;

impl UserMessageSink for LogSink {
    fn write_message(&mut self, message: UserMessage) {
        match message.level {
            MessageLevel::Warning | MessageLevel::Error => tracing::warn!("{}", message.text),
            _ => tracing::debug!("{}", message.text),
        }
    }
    fn replay_queued(&mut self) {}
}

impl GitFrontend for LogSink {}

/// A checkout, and a private directory for everything that awman makes.
pub(super) struct Checkout<'a> {
    engine: &'a GitEngine,
    root: PathBuf,
    /// The repository's settings, read once. Every command uses this copy,
    /// except for those that [`Self::command`] makes.
    #[cfg(unix)]
    view: host_command::ConfigView,
    /// The overrides for the commands that read the live configuration.
    pins: host_command::KeptPins,
    git_dir: PathBuf,
    /// The directory of the live index. A linked worktree has its own.
    index_dir: PathBuf,
    private: PathBuf,
    guard: TransportGuard,
    _private: tempfile::TempDir,
}

/// An index and its time. Git compares that with the time of each file, to
/// notice a change made in the same clock tick, so every copy needs it.
pub(super) struct PrivateIndex {
    pub bytes: Vec<u8>,
    pub modified: std::time::SystemTime,
}

impl GitEngine {
    /// `git add` for exactly these paths, each a file or a directory.
    pub(super) fn stage_live(
        &self,
        root: &Path,
        paths: &[String],
        sink: &mut dyn GitFrontend,
    ) -> Result<()> {
        let checkout = Checkout::open(self, root)?;
        let (updated, pending) = checkout.stage(Some(paths))?;
        warn_left_out(&updated.left_out, sink);
        if updated.changed {
            pending.commit().map_err(index_error)?;
        }
        if updated.changed {
            info(sink, format!("staged {}", paths.join(", ")));
        }
        Ok(())
    }

    /// `git commit`, after `git add -A` if asked. The live index stays locked
    /// during the commit, and is only replaced after it.
    pub(super) fn commit_live(
        &self,
        root: &Path,
        commit: Commit<'_>,
        sink: &mut dyn GitFrontend,
    ) -> Result<CommitResult> {
        let checkout = Checkout::open(self, root)?;
        let (updated, pending) = if commit.stage_all {
            checkout.stage(None)?
        } else {
            let updated = checkout.files().copy_live_index(&checkout.guard)?;
            let pending = checkout.lock(&updated).map_err(index_error)?;
            (updated, pending)
        };
        warn_left_out(&updated.left_out, sink);
        let [parent, head, merge, stash] =
            checkout.resolve(["HEAD", "HEAD^{tree}", "MERGE_HEAD", "MERGE_AUTOSTASH"])?;
        if commit.parent.is_some() && commit.parent != parent.as_deref() {
            return Ok(CommitResult::HeadMoved);
        }
        let empty_merge = commit.empty_merge && merge.is_some();
        if !checkout.has_changes(head.as_deref())? && !empty_merge {
            if updated.changed {
                pending.commit().map_err(index_error)?;
            }
            let warned = !updated.left_out.is_empty();
            return Ok(CommitResult::Nothing { warned });
        }
        checkout.copy_resolved_files()?;
        if let Some(stash) = stash {
            checkout.keep_autostash(&stash, sink)?;
        }
        let mut args: Vec<&str> = commit.overrides.iter().map(String::as_str).collect();
        args.extend(commit.args);
        let output = checkout.run(&args)?;
        if !output.status.success() {
            log_git_output(&output, sink);
            return Ok(CommitResult::Failed(output));
        }
        if updated.changed {
            pending.commit().map_err(|error| {
                let error = index_error(error);
                EngineError::Git(format!("the commit was made, but not its index: {error}"))
            })?;
        }
        // `[<branch> <commit>] <subject>`; the changed files follow it.
        let text = String::from_utf8_lossy(&output.stdout);
        info(sink, text.lines().next().unwrap_or_default().into());
        Ok(CommitResult::Committed)
    }
}

impl<'a> Checkout<'a> {
    pub(super) fn open(engine: &'a GitEngine, root: &Path) -> Result<Self> {
        if !root.join(".git").exists() {
            return Err(EngineError::Git(format!(
                "{} is not the top directory of a Git checkout",
                root.display()
            )));
        }
        let root = root.canonicalize().map_err(io)?;
        let guard = TransportGuard {
            timeout: TIMEOUT,
            ..TransportGuard::new(Default::default())
        };
        #[cfg(unix)]
        let view = host_command::ConfigView::new(&engine.env, &root, &guard)?;
        #[cfg(unix)]
        let (git_dir, index) = (view.git_dir.clone(), view.git_dir.join("index"));
        #[cfg(not(unix))]
        let (git_dir, index) = layout(engine, &root, &guard)?;
        let git_dir = git_dir.canonicalize().map_err(io)?;
        let index_dir = index.parent().unwrap_or(&git_dir);
        let index_dir = index_dir.canonicalize().map_err(io)?;
        let private = tempfile::tempdir().map_err(io)?;
        let path = private.path().canonicalize().map_err(io)?;
        fs::create_dir(path.join("tree")).map_err(io)?;
        // Without the file, Git would take the one of `HEAD` or the index, and
        // find the repositories of submodules in the live Git directory.
        fs::File::create_new(path.join("tree/.gitmodules")).map_err(io)?;
        Ok(Self {
            engine,
            root,
            #[cfg(unix)]
            view,
            pins: host_command::KeptPins::new(plain(&git_dir)),
            git_dir,
            index_dir,
            private: path,
            guard,
            _private: private,
        })
    }

    fn files(&self) -> FileList<'_> {
        FileList {
            work_tree: &self.root,
            agent_index_dir: &self.index_dir,
            index: self.private.join("index"),
            scratch_parent: &self.private,
            command: Box::new(|guard| self.plumbing(&self.root, guard)),
            // The user's own files: a large checkout may take its time.
            listing_timeout: TIMEOUT,
            accept: |_| Ok(()),
        }
    }

    /// A command that reads or stores objects and changes the private index.
    /// On Unix it reads the settings of [`Self::view`].
    fn plumbing(&self, work_tree: &Path, guard: &TransportGuard) -> Result<Command> {
        Ok(self.placed(self.settled(guard)?, work_tree))
    }

    /// A command with the settings of [`Self::view`] on Unix.
    fn settled(&self, guard: &TransportGuard) -> Result<Command> {
        guard.check()?;
        #[cfg(unix)]
        return self.view.command(&self.engine.env, &self.root);
        #[cfg(not(unix))]
        self.live_command()
    }

    /// A command on the real files and the live index, with the live
    /// configuration.
    pub(super) fn live_command(&self) -> Result<Command> {
        let root = plain(&self.root);
        let mut command = self.pins.command(&self.engine.env, &root, &self.guard)?;
        command.env("GIT_WORK_TREE", root);
        Ok(command)
    }

    /// A command that may change the repository, with the live configuration.
    fn command(&self, work_tree: &Path) -> Result<Command> {
        let root = plain(&self.root);
        let command = self.pins.command(&self.engine.env, &root, &self.guard)?;
        Ok(self.placed(command, work_tree))
    }

    fn placed(&self, mut command: Command, work_tree: &Path) -> Command {
        // The shared part of a split index would go to the live Git directory.
        // The variables take precedence over `core.worktree`.
        command
            .args(["-c", "core.splitIndex=false"])
            .env("GIT_DIR", plain(&self.git_dir))
            .env("GIT_WORK_TREE", plain(work_tree))
            .env("GIT_INDEX_FILE", plain(&self.private.join("index")));
        command
    }

    /// The work tree for `git commit`: empty, but for a `.gitmodules` file
    /// without entries and [`Self::copy_resolved_files`].
    fn empty_tree(&self) -> PathBuf {
        self.private.join("tree")
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub(super) fn guard(&self) -> &TransportGuard {
        &self.guard
    }

    pub(super) fn private(&self) -> &Path {
        &self.private
    }

    /// Make a private directory, which must not exist.
    pub(super) fn private_directory(&self, name: &str) -> Result<PathBuf> {
        let path = self.private.join(name);
        fs::create_dir(&path).map_err(io)?;
        Ok(path)
    }

    pub(super) fn remove_private(&self, name: &str) {
        let _ = fs::remove_file(self.private.join(name));
    }

    /// Write a private file for Git to read, and return its path.
    pub(super) fn private_file(&self, name: &str, content: &[u8]) -> Result<PathBuf> {
        let path = plain(&self.private.join(name));
        write_new(&path, content, None).map_err(io)?;
        Ok(path)
    }

    /// Run Git where it can't see the real work tree.
    pub(super) fn run(&self, args: &[&str]) -> Result<Output> {
        self.run_with(args, b"")
    }

    pub(super) fn run_with(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        let tree = self.empty_tree();
        let mut command = self.command(&tree)?;
        command
            .current_dir(plain(&tree))
            .env("GIT_EDITOR", ":")
            .args(["-c", "status.submoduleSummary=false"])
            .args(args);
        self.feed(command, input)
    }

    /// Run Git on the real files, but with the private index. Only for commands
    /// that start no other.
    pub(super) fn run_on_files(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut command = self.plumbing(&self.root, &self.guard)?;
        command.args(args);
        self.feed(command, input)
    }

    /// As [`Self::run`], for a command that only reads and stores objects.
    pub(super) fn run_on_objects(&self, args: &[&str]) -> Result<Output> {
        let tree = self.empty_tree();
        let mut command = self.plumbing(&tree, &self.guard)?;
        command.current_dir(plain(&tree)).args(args);
        self.feed(command, b"")
    }

    /// Run Git on the real files and with the live index.
    pub(super) fn run_live(&self, args: &[&str]) -> Result<Output> {
        let mut command = self.settled(&self.guard)?;
        command.args(args);
        self.feed(command, b"")
    }

    fn feed(&self, mut command: Command, input: &[u8]) -> Result<Output> {
        if input.is_empty() {
            return self.guard.output(&mut command);
        }
        let mut write = |git: &mut dyn Write| git.write_all(input);
        self.guard.output_with_input(&mut command, Some(&mut write))
    }

    /// As [`Self::run`], for a command that prints one line, or fails.
    pub(super) fn text(&self, args: &[&str]) -> Result<Option<String>> {
        let output = self.run(args)?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok(output.status.success().then_some(text))
    }

    /// The object that each revision names, if there is one.
    pub(super) fn resolve<const N: usize>(
        &self,
        revisions: [&str; N],
    ) -> Result<[Option<String>; N]> {
        // Git reads one from each line, and no name has a line break.
        let line = |revision: &str| match revision.contains('\n') {
            true => "\n".into(),
            false => format!("{revision}\n"),
        };
        let input: String = revisions.into_iter().map(line).collect();
        let args = ["cat-file", "--batch-check=%(objectname)"];
        let output = self
            .files()
            .git(&args, Some(input.as_bytes()), &self.guard)?;
        let output = String::from_utf8_lossy(&output);
        // Without an object, the answer is `<revision> missing`.
        let mut objects = output.lines().map(|line| {
            let is_object = !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_hexdigit());
            is_object.then(|| line.to_owned())
        });
        Ok(revisions.map(|_| objects.next().flatten()))
    }

    /// Update a copy of the index, and lock the live one with it.
    fn stage(&self, only: Option<&[String]>) -> Result<(Updated, PendingMetadataPublication)> {
        let mut again = true;
        loop {
            let updated = self.files().update_index(only, &self.guard)?;
            match self.lock(&updated) {
                Ok(pending) => return Ok((updated, pending)),
                // An editor may run `git status` at any moment, which rewrites
                // the index. `git add` would have kept it from that.
                Err(MetadataPublishError::Changed(_)) if again => again = false,
                Err(error) => return Err(index_error(error)),
            }
        }
    }

    /// Lock the live index, and make the private one a copy of it.
    pub(super) fn lock_index(&self) -> Result<PendingMetadataPublication> {
        // The copy has the time of the original. Git compares it with the times of
        // the files, to notice a change made in the same clock tick.
        let updated = self.files().copy_live_index(&self.guard)?;
        self.lock(&updated).map_err(index_error)
    }

    /// Write a private index to the lock of the live one.
    pub(super) fn fill_lock(
        &self,
        pending: &mut PendingMetadataPublication,
        index: &PrivateIndex,
    ) -> Result<()> {
        let result = pending.replace(&index.bytes, index.modified);
        result.map_err(index_error)
    }

    /// Replace the live index by what [`Self::fill_lock`] has written.
    pub(super) fn publish_index(&self, pending: PendingMetadataPublication) -> Result<()> {
        match pending.commit() {
            // The new index is there.
            Err(error @ MetadataPublishError::Durability { .. }) => {
                tracing::warn!("{error}");
                Ok(())
            }
            result => result.map_err(index_error),
        }
    }

    /// Read the private index, or a saved one.
    pub(super) fn read_index(&self, name: &str) -> Result<PrivateIndex> {
        let private = WorkTree::open(&self.private).map_err(io)?;
        let WorkTreeEntry::File { mut file, .. } = private.entry(Path::new(name)).map_err(io)?
        else {
            return Err(io(std::io::ErrorKind::NotFound.into()));
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io)?;
        let modified = file.metadata().and_then(|m| m.modified()).map_err(io)?;
        Ok(PrivateIndex { bytes, modified })
    }

    pub(super) fn write_index(&self, name: &str, index: &PrivateIndex) -> Result<()> {
        let path = self.private.join(name);
        write_new(&path, &index.bytes, Some(index.modified)).map_err(io)
    }

    /// Keep a copy of the private index for [`Self::restore_index`].
    pub(super) fn save_index(&self, name: &str) -> Result<()> {
        self.write_index(name, &self.read_index("index")?)
    }

    /// Go back to a saved private index, also after a Git command that was
    /// killed while it changed the private one.
    pub(super) fn restore_index(&self, name: &str) -> Result<()> {
        match fs::remove_file(self.private.join("index.lock")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(io(error)),
            _ => {}
        }
        self.write_index("index", &self.read_index(name)?)
    }

    /// Run Git with the private index, on the files in another directory.
    pub(super) fn run_in(&self, tree: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut command = self.plumbing(tree, &self.guard)?;
        command.current_dir(plain(tree)).args(args);
        self.feed(command, input)
    }

    /// Which of these paths of the private index are missing in the work tree or
    /// have other content there, whatever marks the entries have.
    pub(super) fn unequal(&self, paths: &[&[u8]]) -> Result<BTreeSet<Vec<u8>>> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        self.save_index("unmarked")?;
        let input = nul_joined(paths);
        let result = (|| {
            for mark in ["--no-skip-worktree", "--no-assume-unchanged"] {
                let args = ["update-index", mark, "-z", "--stdin"];
                checked("update-index", self.run_on_files(&args, &input)?)?;
            }
            // Fails if a file differs, and `diff-files` says which.
            let args = ["update-index", "-q", "--ignore-submodules", "--refresh"];
            self.run_on_files(&args, b"")?;
            let args = ["diff-files", IGNORE_NESTED_EDITS, "--name-only", "-z"];
            checked("diff-files", self.run_on_files(&args, b"")?)
        })();
        self.restore_index("unmarked")?;
        let wanted: BTreeSet<_> = paths.iter().copied().collect();
        Ok(nul_separated(&result?)
            .filter(|path| wanted.contains(path))
            .map(<[u8]>::to_vec)
            .collect())
    }

    #[cfg(test)]
    pub(super) fn set_timeout(&mut self, timeout: Duration) {
        self.guard.timeout = timeout;
    }

    /// Take Git's lock of the live index, which has to be as it was read. While
    /// it is held, Git and awman replace other files next to the index, such as
    /// `ORIG_HEAD`, `MERGE_HEAD` or a detached `HEAD`.
    fn lock(
        &self,
        updated: &Updated,
    ) -> std::result::Result<PendingMetadataPublication, MetadataPublishError> {
        let live = self.index_dir.join("index");
        let index = self.private.join("index");
        let mut pending = if index.exists() {
            GitMetadataCopy::prepare(&index, &live, &updated.live)?
        } else {
            GitMetadataCopy::prepare_from(&mut std::io::empty(), &live, Some(&updated.live))?
        };
        pending.release_directories();
        Ok(pending)
    }

    /// Whether the index differs from the tree `head`.
    fn has_changes(&self, head: Option<&str>) -> Result<bool> {
        // In a partial clone, Git has to know from the live configuration that
        // blobs may be missing.
        let tree = checked("write-tree", self.run(&["write-tree"])?)?;
        let tree = String::from_utf8_lossy(&tree);
        Ok(match head {
            Some(head) => tree.trim() != head,
            // No commit yet: the empty tree.
            None => {
                let args = ["hash-object", "-t", "tree", "--stdin"];
                tree.trim() != self.files().text(&args, &self.guard)?
            }
        })
    }

    /// `git commit` tells rerere how conflicts were resolved, and rerere reads
    /// the files that it recorded. Put copies where it looks. Only paths with
    /// a file in the index, and none below a submodule, so that this never
    /// makes a nested repository.
    fn copy_resolved_files(&self) -> Result<()> {
        let metadata = WorkTree::open(&self.index_dir).map_err(io)?;
        let WorkTreeEntry::File { file, .. } = metadata.entry(Path::new("MERGE_RR")).map_err(io)?
        else {
            return Ok(());
        };
        let mut recorded = Vec::new();
        file.take(1 << 20).read_to_end(&mut recorded).map_err(io)?;
        if recorded.is_empty() {
            return Ok(());
        }
        let listed = self
            .files()
            .git(&["ls-files", "--stage", "-z"], None, &self.guard)?;
        let (mut files, mut submodules) = (Vec::new(), Vec::new());
        for entry in nul_separated(&listed) {
            let (fields, path) = split_entry(entry)?;
            match fields.starts_with("160000") {
                true => submodules.push(path),
                false => files.push(path),
            }
        }
        let root = WorkTree::open(&self.root).map_err(io)?;
        for entry in nul_separated(&recorded) {
            let Ok((_, path)) = split_entry(entry) else {
                continue;
            };
            if files.contains(&path) && !parents(path).any(|parent| submodules.contains(&parent)) {
                let path = path_from_git_bytes(path);
                if let WorkTreeEntry::File { file, .. } = root.entry(&path).map_err(io)? {
                    write_copy(file, &self.empty_tree(), &path, &self.guard)?;
                }
            }
        }
        Ok(())
    }

    /// Git applies the changes that `merge.autoStash` set aside when the merge
    /// is concluded. In the empty work tree they would be lost, so they go to
    /// the stash list, where Git puts them if it can't apply them.
    fn keep_autostash(&self, stash: &str, sink: &mut dyn GitFrontend) -> Result<()> {
        let store = self.run(&["stash", "store", "-m", "autostash", stash])?;
        if !store.status.success() {
            return Err(EngineError::Git(format!(
                "git stash store failed: {}",
                String::from_utf8_lossy(&store.stderr).trim()
            )));
        }
        let delete = self.run(&["update-ref", "-d", "MERGE_AUTOSTASH", stash])?;
        if !delete.status.success() {
            return Err(EngineError::Git(format!(
                "git update-ref failed: {}",
                String::from_utf8_lossy(&delete.stderr).trim()
            )));
        }
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: "the changes that Git set aside before the merge (merge.autoStash) are in the \
                   stash list; run `git stash pop` to restore them"
                .into(),
        });
        Ok(())
    }
}

/// The checkout's Git directory and its index. A configuration view, which
/// knows both, needs links, and those need a privilege on Windows.
#[cfg(not(unix))]
fn layout(engine: &GitEngine, root: &Path, guard: &TransportGuard) -> Result<(PathBuf, PathBuf)> {
    let mut command = host_command::observation_command(&engine.env, &plain(root))?;
    command
        .args(["rev-parse", "--git-dir", "--git-path", "index"])
        .env_remove("GIT_INDEX_FILE");
    let output = guard.output(&mut command)?;
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut lines = output.stdout.split(|byte| *byte == b'\n');
    // Relative answers are relative to `root`.
    let mut next = || {
        let line = lines.next().unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        root.join(path_from_git_bytes(line))
    };
    Ok((next(), next()))
}

fn warn_left_out(items: &[LeftOut], sink: &mut dyn GitFrontend) {
    let (outside, others): (Vec<_>, Vec<_>) = items
        .iter()
        .partition(|item| item.kind == LeftOutKind::OutsideSparse);
    let mut texts: Vec<_> = others.into_iter().map(left_out_warning).collect();
    if !outside.is_empty() {
        let paths: Vec<_> = outside.iter().map(|item| display(&item.path)).collect();
        texts.push(format!(
            "not in this commit, because they are outside the sparse checkout (they stay in the \
             workspace; `git add --sparse` stages them): {}",
            summary(&paths)
        ));
    }
    for text in texts {
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text,
        });
    }
}

pub(super) fn info(sink: &mut dyn GitFrontend, text: String) {
    sink.write_message(UserMessage {
        level: MessageLevel::Info,
        text,
    });
}

/// Paths as Git reads them with `-z --stdin`.
pub(super) fn nul_joined(paths: &[&[u8]]) -> Vec<u8> {
    let mut joined = Vec::new();
    for path in paths {
        joined.extend_from_slice(path);
        joined.push(0);
    }
    joined
}

fn index_error(error: MetadataPublishError) -> EngineError {
    publish_error("Git index", error)
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("commit: {error}"))
}
