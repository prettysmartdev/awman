//! Workspace snapshots: taking one, putting one back, and the methods that
//! keep them away from this machine.
//!
//! Like push-back, all of it runs in the private Git directory of
//! [`RemotePushGit`], never with the clone's own configuration or hooks. The
//! clone may be written by an agent, so nothing here may start a process that
//! it can choose, and no file of a running agent may be opened by its path.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::ops::Bound;
use std::path::Path;
use std::time::SystemTime;

use super::remote_push::RemotePushGit;
use super::snapshot_record::{FileRecord, FileStamp, MAX_NAMES};
use super::transport::{HostGitTransport, StdinWriter, TransportGuard, NO_ATOMIC_PUSH};
use super::{GitEngine, GitFrontend, FALLBACK_COMMIT_EMAIL, FALLBACK_COMMIT_NAME};
use crate::data::fs::git_metadata::{GitMetadataCopy, MAX_FILE_BYTES};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::git_transport::{GitTransportOp, SafeRemote};
use crate::data::message::RecordingMessageSink;
use crate::data::workspace_snapshot::{SnapshotGap, SnapshotId, SnapshotKey, WorkspaceSnapshot};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// Files are kept byte for byte: no line-ending, encoding or keyword change
/// and no filter, whatever the repository's own attributes ask for.
const RAW_CONTENT: &str = "* -text -filter -ident !working-tree-encoding\n";

/// The option and the refspec that create the ref of `id`. An empty lease means
/// "must not exist yet". Without it, a push could still fast-forward a ref that
/// is already there.
fn create_only(id: &SnapshotId) -> [String; 2] {
    let name = id.ref_name();
    let refspec = format!("{}:{name}", id.commit());
    [format!("--force-with-lease={name}:"), refspec]
}

const SNAPSHOT_MESSAGE: &str = "awman workspace snapshot";

/// A command line has a limit, and so may a server.
const MAX_REFS_PER_PUSH: usize = 150;

/// Listing reads no file but ignore rules, so it is quick unless an agent put
/// a FIFO where Git expects one of those.
const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What a clean-up did with the snapshots that it was allowed to remove.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotRemoval {
    /// Gone from the store, whoever removed them.
    pub removed: Vec<SnapshotId>,
    /// Still there. The next clean-up tries again.
    pub failed: Vec<SnapshotId>,
}

/// Where snapshots are kept.
pub trait SnapshotMethod: Send + Sync {
    /// Store the snapshot that was taken in `source`. Storing it again is
    /// fine; another one under the same name is refused.
    fn store(
        &self,
        source: &RemotePushGit,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()>;

    fn is_stored(
        &self,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<bool>;

    /// Bring exactly the snapshot that `id` names into `target`'s private
    /// objects, or fail with [`EngineError::SnapshotNotFound`].
    fn fetch(
        &self,
        id: &SnapshotId,
        target: &RemotePushGit,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()>;

    /// Every snapshot of `key`, and every commit that awman noted as pushed.
    fn list(
        &self,
        key: &SnapshotKey,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Vec<SnapshotId>>;

    /// Remove the snapshots of `key` that [`SnapshotId::may_remove`] allows,
    /// and say which are gone. `going` gets them first, and may leave out
    /// some. A `keep` that is not stored is
    /// [`EngineError::SnapshotNotFound`], and nothing is removed.
    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        going: &mut dyn FnMut(&mut Vec<SnapshotId>) -> Result<()>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval>;
}

/// `git-refs`: each snapshot is a commit under a hidden ref of its own, in the
/// session's repository. A ref is only ever created or deleted, never moved.
#[derive(Clone)]
pub struct GitRefs {
    pub engine: GitEngine,
    pub url: String,
    pub transport: HostGitTransport,
}

impl SnapshotMethod for GitRefs {
    fn store(
        &self,
        source: &RemotePushGit,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()> {
        let [lease, refspec] = create_only(id);
        source.run_transport(&["push", &lease, "origin", &refspec], sink, guard)?;
        Ok(())
    }

    fn is_stored(
        &self,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<bool> {
        let name = id.ref_name();
        let refs = self.engine.ls_remote_matching(
            &self.url,
            &["--refs"],
            &[&name],
            &self.transport,
            sink,
            guard,
        )??;
        Ok(refs.get(&name).is_some_and(|commit| commit == id.commit()))
    }

    fn fetch(
        &self,
        id: &SnapshotId,
        target: &RemotePushGit,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()> {
        let args = [
            "fetch",
            "--progress",
            "--no-tags",
            "--no-recurse-submodules",
            "origin",
            &id.ref_name(),
        ];
        match target.run_transport(&args, sink, guard) {
            Ok(_) => {}
            Err(error @ (EngineError::GitAuth { .. } | EngineError::GitTransport { .. })) => {
                return Err(error)
            }
            // Git has no distinct answer for a ref that isn't there.
            Err(_) if !self.is_stored(id, sink, guard)? => return Err(not_found(id)),
            Err(error) => return Err(error),
        }
        if target.resolve_object("FETCH_HEAD", guard)?.as_deref() != Some(id.commit()) {
            return Err(not_found(id));
        }
        Ok(())
    }

    fn list(
        &self,
        key: &SnapshotKey,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Vec<SnapshotId>> {
        let refs = self.refs_of(key, sink, guard)?;
        let ids = refs.keys().filter_map(|name| SnapshotId::from_ref(name));
        Ok(ids.filter(|id| id.key() == key).collect())
    }

    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        going: &mut dyn FnMut(&mut Vec<SnapshotId>) -> Result<()>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        let refs = self.refs_of(key, sink, guard)?;
        if let Some(keep) = keep {
            if refs.get(&keep.ref_name()).map(String::as_str) != Some(keep.commit()) {
                return Err(not_found(keep));
            }
        }
        let mut old: Vec<_> = refs
            .keys()
            .filter_map(|name| SnapshotId::from_ref(name))
            .filter(|id| id.key() == key && id.may_remove(epoch, keep))
            .collect();
        going(&mut old)?;
        self.remove(key, &refs, old, sink, guard)
    }
}

impl GitRefs {
    /// The commit that the branch has on the remote now, brought into `target`'s
    /// private objects. `None` if the remote doesn't have the branch.
    pub fn fetch_branch(
        &self,
        branch: &str,
        target: &RemotePushGit,
        guard: &TransportGuard,
    ) -> Result<Option<String>> {
        let sink = &mut RecordingMessageSink::new();
        let name = format!("refs/heads/{branch}");
        let refs = self.engine.ls_remote_matching(
            &self.url,
            &["--refs"],
            &[&name],
            &self.transport,
            sink,
            guard,
        )??;
        if !refs.contains_key(&name) {
            return Ok(None);
        }
        let args = [
            "fetch",
            "--progress",
            "--no-tags",
            "--no-recurse-submodules",
            "origin",
            &name,
        ];
        target.run_transport(&args, sink, guard)?;
        target.resolve_object("FETCH_HEAD", guard)
    }

    /// Remove the refs of `key` that note an earlier push than `noted` does. A
    /// snapshot's commit is never in the history of a pushed one.
    pub fn remove_earlier_pushes(
        &self,
        git: &RemotePushGit,
        noted: &SnapshotId,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        let sink = &mut RecordingMessageSink::new();
        let refs = self.refs_of(noted.key(), sink, guard)?;
        let mut old = Vec::new();
        // Nothing may go before the new one is there.
        if refs.contains_key(&noted.ref_name()) {
            for id in refs.keys().filter_map(|name| SnapshotId::from_ref(name)) {
                if id.key() == noted.key()
                    && id.may_remove(noted.epoch(), Some(noted))
                    && git.is_ancestor(id.commit(), noted.commit(), guard)?
                {
                    old.push(id);
                }
            }
        }
        self.remove(noted.key(), &refs, old, sink, guard)
    }

    /// `refs` is what the remote has for the key, and `old` are those to go.
    fn remove(
        &self,
        key: &SnapshotKey,
        refs: &BTreeMap<String, String>,
        old: Vec<SnapshotId>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        // Over HTTP, Git refuses a whole push if a branch or tag has the full
        // name of one of its refs, such as `refs/heads/refs/awman/…`.
        let ambiguous: HashSet<_> = refs
            .keys()
            .filter_map(|name| Some(&name[name.find("/refs/awman/")? + 1..]))
            .collect();
        let names: Vec<_> = old
            .iter()
            .map(SnapshotId::ref_name)
            .filter(|name| !ambiguous.contains(name.as_str()))
            // The pattern below would match a longer name too.
            .filter(|name| {
                let after = (Bound::Excluded(name.as_str()), Bound::Unbounded);
                let mut next = refs.range::<str, _>(after);
                !next
                    .next()
                    .is_some_and(|(other, _)| other.starts_with(name.as_str()))
            })
            .collect();
        if names.is_empty() {
            return Ok(SnapshotRemoval {
                removed: Vec::new(),
                failed: old,
            });
        }
        // There may be no clone here, and a deletion needs no objects.
        let scratch = tempfile::tempdir().map_err(io)?;
        let env = self.engine.env();
        let mut init =
            super::host_command::command_guarded(&env.for_lease_git(), scratch.path(), guard)?;
        init.args(["init", "--quiet", "--bare", "--template="]);
        // Git pushes only between repositories with the same kind of hash. The
        // remote's own IDs tell which; a ref can have any name.
        if refs.values().any(|object| object.len() == 64) {
            init.arg("--object-format=sha256");
        }
        init.arg(".");
        checked("init", guard.output(&mut init)?)?;
        let mut refusal = None;
        for names in names.chunks(MAX_REFS_PER_PUSH) {
            // Git looks up the name in `:<name>` as it does any short name: if
            // the ref is already gone, that deletes `refs/heads/<name>`. Only a
            // pattern is matched against full names, and `--prune` deletes what
            // it matches, because this repository has no refs.
            let mut args = vec!["push".to_string(), "--prune".into(), "--".into()];
            args.push(self.url.clone());
            args.extend(names.iter().map(|name| format!("*:{name}*")));
            let pushed = self.transport.run_to_end(
                self.transport
                    .command_guarded(env, scratch.path(), "origin", guard)?,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
                GitTransportOp::Push,
                &SafeRemote::from_url(&self.url),
                sink,
                guard,
            )?;
            match self.answered(pushed, GitTransportOp::Push, guard) {
                // The list below tells what a refusal left, or another clean-up
                // at the same time removed first.
                Ok(_) => {}
                Err(error @ EngineError::GitRejected { .. }) => refusal = Some(error),
                Err(error) => return Err(error),
            }
        }
        guard.check()?;
        // A remote may also keep a ref without saying so.
        let left = self.refs_of(key, sink, guard)?;
        let (failed, removed): (Vec<_>, Vec<_>) = old
            .into_iter()
            .partition(|id| left.contains_key(&id.ref_name()));
        match refusal {
            Some(error) if removed.is_empty() => Err(error),
            _ => Ok(SnapshotRemoval { removed, failed }),
        }
    }

    /// All refs that `ls-remote` lists for the key, also ones that only look so.
    fn refs_of(
        &self,
        key: &SnapshotKey,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<BTreeMap<String, String>> {
        let refs = self.engine.ls_remote_matching(
            &self.url,
            &["--refs"],
            &[&key.ref_pattern()],
            &self.transport,
            sink,
            guard,
        )?;
        self.answered(refs, GitTransportOp::LsRemote, guard)
    }

    /// What Git ended with, for a clean-up. Not every refusal has a class of its
    /// own: a missing repository over SSH, or a server that isn't Git, is only
    /// a failed Git process. Running out of time is no refusal.
    fn answered<T>(
        &self,
        result: Result<T>,
        op: GitTransportOp,
        guard: &TransportGuard,
    ) -> Result<T> {
        match result {
            Err(EngineError::Git(message)) if !guard.remaining_timeout().is_zero() => {
                Err(EngineError::GitRejected {
                    operation: op.as_str().into(),
                    remote: SafeRemote::from_url(&self.url).to_string(),
                    message,
                })
            }
            result => result,
        }
    }
}

impl RemotePushGit {
    /// [`Self::push_head`], which in the same push also creates the ref that
    /// notes it. `false` if the remote refuses that ref: the branch matters
    /// more, so it is pushed alone.
    pub fn push_head_noted(
        &self,
        branch: &str,
        noted: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<bool> {
        let head = format!("HEAD:refs/heads/{branch}");
        let [lease, note] = create_only(noted);
        let refused = |error: &EngineError| {
            !matches!(
                error,
                EngineError::GitAuth { .. } | EngineError::GitTransport { .. }
            ) && guard.check().is_ok()
        };
        let args = ["push", "--atomic", &lease, "origin", &head, &note];
        let noted = match self.run_transport(&args, sink, guard) {
            Ok(_) => return guard.check().map(|()| true),
            // The ref first: its commit changes nothing without the branch.
            Err(error) if error.to_string().contains(NO_ATOMIC_PUSH) => {
                match self.run_transport(&["push", &lease, "origin", &note], sink, guard) {
                    Ok(_) => true,
                    Err(error) if refused(&error) => false,
                    Err(error) => return Err(error),
                }
            }
            Err(error) if refused(&error) => false,
            Err(error) => return Err(error),
        };
        self.push_head(branch, sink, guard)?;
        Ok(noted)
    }

    /// Save every tracked and untracked file that Git doesn't ignore as one
    /// commit on top of the agent's `HEAD`, or return `None` when neither the
    /// files nor `HEAD` changed since `previous`. The commit exists only in
    /// this private directory, so the clone stays as it is and the directory
    /// has to live until the snapshot is stored.
    ///
    /// `placed` are paths, relative to the root, that awman itself put in the
    /// clone. They stay as they are in `HEAD`, which normally means absent.
    ///
    /// Of a submodule, only the commit in the agent's index is kept. So one
    /// with anything else in it fails the snapshot, like all that would leave
    /// out files: [`EngineError::SnapshotIncomplete`].
    ///
    /// The caller has to keep to this:
    /// - `number` is higher than any that `epoch` has had. Otherwise removing
    ///   what is older than a kept one could remove a newer.
    /// - After a failed store, store again from this same private directory.
    ///   Taking again gives `None` as long as nothing changes.
    /// - Use a private directory of its own for each snapshot.
    pub fn take_snapshot(
        &mut self,
        key: &SnapshotKey,
        epoch: u64,
        number: u64,
        previous: Option<&WorkspaceSnapshot>,
        placed: &[String],
        guard: &TransportGuard,
    ) -> Result<Option<WorkspaceSnapshot>> {
        guard.check()?;
        self.prepare_snapshot_metadata()?;
        let head = self
            .resolve_object("HEAD", guard)?
            .ok_or(EngineError::SnapshotEmptyRepository)?;
        self.index_twice(placed, guard)?;
        // A file that didn't change since it was read needs no content here if
        // the tree is the same as before. Only a new commit has to hold it.
        let mut tree = self.snapshot_text(&["write-tree", "--missing-ok"], guard)?;
        let previous = previous.filter(|previous| previous.id.key() == key);
        if previous.is_some_and(|previous| previous.tree == tree && previous.head == head) {
            return Ok(None);
        }
        if self.forget_missing(guard)? {
            self.index_twice(placed, guard)?;
            tree = self.snapshot_text(&["write-tree"], guard)?;
        }
        // The parent is never the previous snapshot: that would keep every
        // older one alive on the remote.
        let commit = self.snapshot_text(
            &[
                "-c",
                &format!("user.name={FALLBACK_COMMIT_NAME}"),
                "-c",
                &format!("user.email={FALLBACK_COMMIT_EMAIL}"),
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                SNAPSHOT_MESSAGE,
            ],
            guard,
        )?;
        let id = SnapshotId::new(key.clone(), epoch, number, &commit)
            .map_err(|error| EngineError::Git(error.to_string()))?;
        Ok(Some(WorkspaceSnapshot { id, tree, head }))
    }

    /// Put a fetched snapshot into the clone, with the agent's commit as `HEAD`.
    pub fn restore_snapshot(
        &mut self,
        id: &SnapshotId,
        guard: &TransportGuard,
    ) -> Result<WorkspaceSnapshot> {
        let snapshot = self.read_snapshot(id, guard)?;
        self.put_into_clone(&snapshot.tree, &snapshot.head, guard)?;
        Ok(snapshot)
    }

    /// What a fetched snapshot holds.
    pub fn read_snapshot(
        &self,
        id: &SnapshotId,
        guard: &TransportGuard,
    ) -> Result<WorkspaceSnapshot> {
        let resolve = |suffix: &str| {
            self.resolve_object(&format!("{}{suffix}", id.commit()), guard)?
                .ok_or_else(|| not_found(id))
        };
        Ok(WorkspaceSnapshot {
            id: id.clone(),
            tree: resolve("^{tree}")?,
            head: resolve("^1")?,
        })
    }

    /// Whether a fetched commit is a snapshot, and not one that was pushed.
    pub fn is_snapshot_commit(&self, commit: &str, guard: &TransportGuard) -> Result<bool> {
        let args = ["log", "-1", "--format=%ae%n%B", commit, "--"];
        let author = format!("{FALLBACK_COMMIT_EMAIL}\n{SNAPSHOT_MESSAGE}");
        Ok(self.snapshot_text(&args, guard)? == author)
    }

    /// The commit of a branch that the clone fetched from its origin.
    pub fn fetched_branch(&self, branch: &str, guard: &TransportGuard) -> Result<Option<String>> {
        self.resolve_object(&format!("refs/remotes/origin/{branch}^{{commit}}"), guard)
    }

    /// `None` if the commit isn't here.
    pub fn resolve_commit(&self, commit: &str, guard: &TransportGuard) -> Result<Option<String>> {
        self.resolve_object(&format!("{commit}^{{commit}}"), guard)
    }

    /// `false` also if `commit` isn't here.
    pub fn is_ancestor(&self, commit: &str, of: &str, guard: &TransportGuard) -> Result<bool> {
        if self.resolve_commit(commit, guard)?.is_none() {
            return Ok(false);
        }
        let args = ["merge-base", "--is-ancestor", commit, of];
        let output = self.snapshot_output(&args, None, guard)?;
        // Anything but 0 and 1 is a Git that could not tell.
        if output.status.code() == Some(1) {
            return Ok(false);
        }
        checked("merge-base", output).map(|_| true)
    }

    /// The tree with the snapshot's changes to its own `HEAD` applied to `tip`.
    /// `None` if they are in conflict, or if this Git can't tell (before 2.38).
    ///
    /// The snapshot's `HEAD` must be an ancestor of `tip`. It is the only parent
    /// of the snapshot's commit, so it is the base that Git finds by itself, and
    /// `--merge-base`, which only Git 2.40 knows, is not needed.
    pub fn merge_onto(
        &self,
        snapshot: &WorkspaceSnapshot,
        tip: &str,
        guard: &TransportGuard,
    ) -> Result<Option<String>> {
        self.prepare_snapshot_metadata()?;
        let args = ["merge-tree", "--write-tree", tip, snapshot.id.commit()];
        let output = self.snapshot_output(&args, None, guard)?;
        // 1 is a conflict, and 129 a Git that doesn't know the option.
        if matches!(output.status.code(), Some(1 | 129)) {
            return Ok(None);
        }
        let tree = checked("merge-tree", output)?;
        Ok(Some(String::from_utf8_lossy(&tree).trim().to_owned()))
    }

    /// Make the clone hold the files of `tree`: `head` becomes `HEAD` of the
    /// checked-out branch, and the difference stays as changes that are not
    /// staged. Only another commit of a submodule is a staged change, because
    /// nothing else can hold it. Files that Git doesn't know are left.
    ///
    /// No agent may be running in the clone: this writes the work tree by path,
    /// and would follow a directory that is swapped for a link.
    pub fn put_into_clone(&mut self, tree: &str, head: &str, guard: &TransportGuard) -> Result<()> {
        self.prepare_snapshot_metadata()?;
        // The first index lets Git remove what the snapshot no longer has.
        self.snapshot_git(&["read-tree", "HEAD"], None, guard)?;
        self.snapshot_git(&["read-tree", "--reset", "-u", tree], None, guard)?;
        self.snapshot_git(&["reset", "--quiet", "--mixed", head], None, guard)?;
        // A file added despite an ignore rule would vanish from Git's view,
        // and from the next snapshot. Keep it known, but not staged.
        let kept = self.snapshot_git(&["ls-tree", "-r", "-z", "--name-only", tree], None, guard)?;
        let ignored = self.snapshot_git(
            &[
                "ls-files",
                "-z",
                "--others",
                "--ignored",
                "--exclude-standard",
            ],
            None,
            guard,
        )?;
        let kept: HashSet<_> = nul_separated(&kept).collect();
        let mut known = Vec::new();
        for path in nul_separated(&ignored).filter(|path| kept.contains(path)) {
            known.extend_from_slice(path);
            known.push(0);
        }
        if !known.is_empty() {
            // `add` starts Git in a submodule that it is given. It never gets
            // one here: `--others` lists it as `path/`, `ls-tree` as `path`.
            self.snapshot_git(
                &[
                    "--literal-pathspecs",
                    "add",
                    "--intent-to-add",
                    "--force",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                Some(&known),
                guard,
            )?;
        }
        // The commit of a submodule is nowhere on the disk, only in the index.
        let of_submodules = |commit: &str| -> Result<HashSet<Vec<u8>>> {
            let entries = self.snapshot_git(&["ls-tree", "-r", "-z", commit], None, guard)?;
            Ok(nul_separated(&entries)
                .filter(|entry| entry.starts_with(b"160000 "))
                .map(<[u8]>::to_vec)
                .collect())
        };
        let (kept, committed) = (of_submodules(tree)?, of_submodules(head)?);
        let mut moved = kept.difference(&committed).cloned().collect::<Vec<_>>();
        if !moved.is_empty() {
            moved.push(Vec::new());
            let entries = moved.join(&0);
            let args = ["update-index", "-z", "--index-info"];
            self.snapshot_git(&args, Some(&entries), guard)?;
        }
        self.save_commit()
    }

    /// A command may be running, so one badly timed change is no surprise.
    fn index_twice(&mut self, placed: &[String], guard: &TransportGuard) -> Result<()> {
        match self.index_workspace(placed, guard) {
            Err(EngineError::SnapshotWorkspaceChanged { .. }) => {
                self.index_workspace(placed, guard)
            }
            result => result,
        }
    }

    /// Make the private index hold the work tree as it is now. The agent may
    /// be changing it, so Git only lists the paths and awman reads the files:
    /// Git opens by path, and would follow a directory swapped for a link to
    /// somewhere else on the host.
    fn index_workspace(&mut self, placed: &[String], guard: &TransportGuard) -> Result<()> {
        let paths = self.list_workspace(placed, guard)?;
        let mut files = std::mem::take(&mut self.files);
        files.keep_only(&paths);
        let reading = Reading::Recorded(&mut files);
        let stored = self.store_files(Path::new(""), &[], &paths, reading, guard);
        self.files = files;
        let (mut entries, submodules) = stored?;
        self.check_submodules(submodules, guard)?;
        if !placed.is_empty() {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "HEAD", "--"];
            args.extend(placed.iter().map(String::as_str));
            entries.extend_from_slice(&self.snapshot_git(&args, None, guard)?);
        }
        let paths = nul_separated(&entries)
            .map(|entry| Ok(split_entry(entry)?.1))
            .collect::<Result<HashSet<_>>>()?;
        for path in &paths {
            // Read as a file first, and then as a directory.
            let mut parents = (0..path.len()).filter(|end| path[*end] == b'/');
            if parents.any(|end| paths.contains(&path[..end])) {
                return Err(EngineError::SnapshotWorkspaceChanged {
                    path: String::from_utf8_lossy(path).into_owned(),
                });
            }
        }
        self.snapshot_git(
            &["update-index", "-z", "--index-info"],
            Some(&entries),
            guard,
        )?;
        // Git skips a path that it doesn't allow, such as `git~1`, and still
        // reports success.
        let indexed = self.snapshot_git(&["ls-files", "-z"], None, guard)?;
        let indexed: HashSet<_> = nul_separated(&indexed).collect();
        if let Some(path) = paths.difference(&indexed).next() {
            return Err(EngineError::Git(format!(
                "workspace snapshot: Git can't hold the path {}",
                String::from_utf8_lossy(path)
            )));
        }
        Ok(())
    }

    /// Every path that belongs in a snapshot, with its `<mode> <object>` if
    /// the agent's index has it: a file that was added despite an ignore rule
    /// is known only there. No index flag may hide a file that is on the disk.
    fn list_workspace(
        &self,
        placed: &[String],
        guard: &TransportGuard,
    ) -> Result<BTreeMap<Vec<u8>, Option<Tracked>>> {
        let index = self.metadata_dir().join("index");
        self.copy_index(guard)?;
        let guard = &TransportGuard {
            timeout: guard.timeout.min(LISTING_TIMEOUT),
            ..guard.clone()
        };
        let list = |args: &[&str]| {
            let output = self.snapshot_output(args, None, guard)?;
            // Git walks the work tree by path, so what it says can name
            // directories of the host.
            output
                .status
                .success()
                .then_some(output.stdout)
                .ok_or_else(|| {
                    EngineError::Git("workspace snapshot: Git could not list the files".into())
                })
        };
        let tracked = list(&["ls-files", "-t", "--stage", "-z"])?;
        let untracked = list(&["ls-files", "-z", "--others", "--exclude-standard"])?;
        if index.exists() {
            fs::remove_file(&index).map_err(io)?;
        }
        // Git names a repository inside the work tree as one directory. Its
        // files can't be in the snapshot, and must not be missing silently.
        if let Some(nested) = nul_separated(&untracked).find(|path| path.ends_with(b"/")) {
            let root = WorkTree::open(&self.repo).map_err(io)?;
            let git = super::path_from_git_bytes(nested).join(".git");
            if matches!(root.entry(&git), Ok(WorkTreeEntry::Absent) | Err(_)) {
                return Err(unnamed_change());
            }
            return Err(EngineError::SnapshotIncomplete {
                path: String::from_utf8_lossy(nested).into_owned(),
                reason: SnapshotGap::NestedRepository,
            });
        }
        let mut paths: BTreeMap<Vec<u8>, Option<Tracked>> = nul_separated(&untracked)
            .map(|path| (path.to_vec(), None))
            .collect();
        for line in nul_separated(&tracked) {
            // `S ` is what `sparse-checkout` marks: not expected on the disk.
            let sparse = line.starts_with(b"S ");
            let (entry, path) = split_entry(line.get(2..).unwrap_or_default())?;
            paths.insert(path.to_vec(), Some(Tracked { entry, sparse }));
        }
        paths.retain(|path, _| {
            !placed.iter().any(|placed| {
                path.strip_prefix(placed.as_bytes())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            })
        });
        Ok(paths)
    }

    /// Copy the agent's index, and the shared part that a split index names.
    /// The index comes first: the agent may write a new pair at any moment,
    /// and Git keeps the shared part of the old one.
    fn copy_index(&self, guard: &TransportGuard) -> Result<()> {
        let metadata = self.source_metadata();
        let source = WorkTree::open(&self.repo).map_err(io)?;
        let below = metadata.strip_prefix(&self.repo).map_err(|_| {
            EngineError::Git("workspace snapshot: the Git directory is outside the clone".into())
        })?;
        let copy = |name: &str| -> Result<Vec<u8>> {
            guard.check()?;
            let mut bytes = Vec::new();
            match source.entry(&below.join(name)).map_err(io)? {
                WorkTreeEntry::File { file, .. } => {
                    let length = file.metadata().map_err(io)?.len();
                    if length > MAX_FILE_BYTES {
                        return Err(EngineError::Git(format!(
                            "workspace snapshot: the Git index file {name} is too large"
                        )));
                    }
                    file.take(length).read_to_end(&mut bytes).map_err(io)?;
                    fs::write(self.metadata_dir().join(name), &bytes).map_err(io)?;
                }
                WorkTreeEntry::Absent if name == "index" => {}
                _ => {
                    return Err(EngineError::Git(format!(
                        "workspace snapshot: the Git index file {name} is not a file"
                    )))
                }
            }
            Ok(bytes)
        };
        let index = self.metadata_dir().join("index");
        if index.exists() {
            fs::remove_file(&index).map_err(io)?;
        }
        // The `link` extension: its name, its length, and the shared part's ID.
        let index = copy("index")?;
        let named = index.windows(4).enumerate();
        for (at, _) in named.filter(|(_, name)| name == b"link") {
            for length in [20, 32] {
                let Some(id) = index.get(at + 8..at + 8 + length) else {
                    continue;
                };
                let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
                let name = format!("sharedindex.{id}");
                if metadata.join(&name).is_file() {
                    copy(&name)?;
                }
            }
        }
        Ok(())
    }

    /// Store what is at each path now, all through one Git process, and return
    /// the index entries, and the submodules with their commits as the agent's
    /// index has them. A path with nothing that Git can track counts as
    /// deleted, also when it is a FIFO or a device.
    ///
    /// The paths are below `tree`, a directory of the clone. `place` may name
    /// another Git directory to store in. A file that can't be read is
    /// [`EngineError::Io`].
    pub(super) fn store_files(
        &self,
        tree: &Path,
        place: &[&str],
        paths: &BTreeMap<Vec<u8>, Option<Tracked>>,
        mut reading: Reading<'_>,
        guard: &TransportGuard,
    ) -> Result<(Vec<u8>, Submodules)> {
        let root = WorkTree::open(&self.repo).map_err(io)?;
        let mut entries = Vec::new();
        let mut submodules = Vec::new();
        let mut stored: Vec<(&str, &[u8], Option<FileStamp>)> = Vec::new();
        let now = SystemTime::now();
        let mut failure = None;
        let mut write = |git: &mut dyn Write| {
            for (path, known) in paths {
                let relative = tree.join(super::path_from_git_bytes(path));
                let unreadable = |error| EngineError::io(&relative, error);
                let incomplete = |reason| EngineError::SnapshotIncomplete {
                    path: String::from_utf8_lossy(path).into_owned(),
                    reason,
                };
                let known = known.as_ref();
                let entry = match root.entry(&relative) {
                    Ok(entry) => entry,
                    Err(error) => {
                        // A path that only the work tree has may be the host's.
                        let named = known.is_some() || is_listed(&root, &relative);
                        failure = Some(if named {
                            unreadable(error)
                        } else {
                            unnamed_change()
                        });
                        return Err(std::io::Error::other("unreadable"));
                    }
                };
                match entry {
                    WorkTreeEntry::File { file, executable } => {
                        let known = || known.is_some_and(|k| k.entry.starts_with("100755"));
                        let mode = if executable.unwrap_or_else(known) {
                            "100755"
                        } else {
                            "100644"
                        };
                        let metadata = file.metadata()?;
                        let length = metadata.len();
                        let mut stamp = None;
                        match &mut reading {
                            Reading::Recorded(record) => {
                                stamp = record.stamp(&file, &metadata);
                                let known = stamp.as_ref().and_then(|s| record.known(path, s));
                                if let Some(entry) = known {
                                    write_entry(&mut entries, entry, path);
                                    continue;
                                }
                            }
                            Reading::Limited(left) if length > **left => {
                                failure = Some(incomplete(SnapshotGap::SubmoduleChanges));
                                return Err(std::io::Error::other("too large"));
                            }
                            Reading::Limited(left) => **left -= length,
                        }
                        write!(git, "blob\nmark :1\ndata {length}\n")?;
                        if std::io::copy(&mut file.take(length), git)? != length {
                            failure = Some(EngineError::SnapshotWorkspaceChanged {
                                path: String::from_utf8_lossy(path).into_owned(),
                            });
                            return Err(std::io::Error::other("the file became shorter"));
                        }
                        stored.push((mode, path, stamp));
                    }
                    WorkTreeEntry::Link(target) => {
                        write!(git, "blob\nmark :1\ndata {}\n", target.len())?;
                        git.write_all(&target)?;
                        stored.push(("120000", path, None));
                    }
                    WorkTreeEntry::Directory { empty } => {
                        // The commit of a submodule, as the agent's index has it.
                        if let Some(commit) = known.and_then(|k| k.entry.strip_prefix("160000 ")) {
                            // Git doesn't list files here, even when there is
                            // no submodule that they could belong to.
                            let git = root.entry(&relative.join(".git"))?;
                            if !empty && matches!(git, WorkTreeEntry::Absent) {
                                failure = Some(incomplete(SnapshotGap::NestedRepository));
                                return Err(std::io::Error::other("not a submodule"));
                            }
                            if !empty {
                                submodules.push((path.clone(), commit.to_string()));
                            }
                            write_entry(&mut entries, &format!("160000 {commit}"), path);
                        }
                        continue;
                    }
                    WorkTreeEntry::Absent if known.is_some_and(|k| k.sparse) => {
                        failure = Some(incomplete(SnapshotGap::SparseCheckout));
                        return Err(std::io::Error::other("not on the disk"));
                    }
                    WorkTreeEntry::Absent => continue,
                }
                git.write_all(b"\nget-mark :1\n")?;
            }
            git.write_all(b"done\n")
        };
        let args = [place, &["fast-import", "--quiet", "--done"]].concat();
        let objects = self.snapshot_git_fed(&args, Some(&mut write), guard);
        if let Some(failure) = failure {
            return Err(failure);
        }
        let objects = objects?;
        let objects = String::from_utf8_lossy(&objects);
        if objects.lines().count() != stored.len() {
            return Err(EngineError::Git(
                "workspace snapshot: git fast-import did not answer for every file".into(),
            ));
        }
        for (object, (mode, path, stamp)) in objects.lines().zip(stored) {
            let entry = format!("{mode} {object}");
            write_entry(&mut entries, &entry, path);
            if let (Reading::Recorded(record), Some(stamp)) = (&mut reading, stamp) {
                record.note(path, stamp, now, entry);
            }
        }
        Ok((entries, submodules))
    }

    fn prepare_snapshot_metadata(&self) -> Result<()> {
        let info = self.metadata_dir().join("info");
        fs::create_dir_all(&info).map_err(io)?;
        fs::write(info.join("attributes"), RAW_CONTENT).map_err(io)?;
        // Only patterns, and they decide what Git ignores in this clone.
        let exclude = self.source_metadata().join("info/exclude");
        GitMetadataCopy::mirror(&exclude, &info.join("exclude")).map_err(io)?;
        Ok(())
    }

    pub(super) fn resolve_object(
        &self,
        name: &str,
        guard: &TransportGuard,
    ) -> Result<Option<String>> {
        let mut command = self.command_guarded(false, guard)?;
        command.args(["rev-parse", "--verify", "--quiet", name]);
        let output = guard.output(&mut command)?;
        // Exit 1 means that there is no such object.
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        let object = checked("rev-parse", output)?;
        Ok(Some(String::from_utf8_lossy(&object).trim().into()))
    }

    fn snapshot_git(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        guard: &TransportGuard,
    ) -> Result<Vec<u8>> {
        match input {
            Some(bytes) => {
                self.snapshot_git_fed(args, Some(&mut |git| git.write_all(bytes)), guard)
            }
            None => self.snapshot_git_fed(args, None, guard),
        }
    }

    fn snapshot_git_fed(
        &self,
        args: &[&str],
        input: Option<StdinWriter<'_>>,
        guard: &TransportGuard,
    ) -> Result<Vec<u8>> {
        let output = self.snapshot_output(args, input, guard)?;
        // The subcommand comes after any `-c key=value` and `--option`.
        let mut names = args
            .iter()
            .filter(|arg| !arg.starts_with('-') && !arg.contains('='));
        checked(names.next().unwrap_or(&""), output)
    }

    pub(super) fn snapshot_output(
        &self,
        args: &[&str],
        input: Option<StdinWriter<'_>>,
        guard: &TransportGuard,
    ) -> Result<std::process::Output> {
        let mut command = self.command_guarded(false, guard)?;
        command
            .args(["-c", "core.untrackedCache=false"])
            // Without it, Git applies the ignore file in the host user's HOME.
            .args(["-c", "core.excludesFile=/dev/null"])
            .args(args);
        guard.output_with_input(&mut command, input)
    }

    fn snapshot_text(&self, args: &[&str], guard: &TransportGuard) -> Result<String> {
        let output = self.snapshot_git(args, None, guard)?;
        Ok(String::from_utf8_lossy(&output).trim().into())
    }
}

/// How [`RemotePushGit::store_files`] reads files.
pub(super) enum Reading<'a> {
    /// Not those that the record knows.
    Recorded(&'a mut FileRecord),
    /// At most so many bytes. More is [`SnapshotGap::SubmoduleChanges`].
    Limited(&'a mut u64),
}

/// The path and the recorded commit of each submodule with files.
pub(super) type Submodules = Vec<(Vec<u8>, String)>;

/// A path as the agent's index has it.
pub(super) struct Tracked {
    /// `<mode> <object>`
    pub(super) entry: String,
    pub(super) sparse: bool,
}

/// A change at a path that may not be the workspace's own.
fn unnamed_change() -> EngineError {
    EngineError::SnapshotWorkspaceChanged {
        path: "a directory".into(),
    }
}

/// Whether the work tree itself has something at this path, readable or not.
fn is_listed(root: &WorkTree, path: &Path) -> bool {
    let parent = path.parent().unwrap_or(Path::new(""));
    let names = root.list(parent, MAX_NAMES).ok().flatten();
    names.is_some_and(|names| names.iter().any(|name| Some(&**name) == path.file_name()))
}

fn checked(what: &str, output: std::process::Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "workspace snapshot: git {what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// Split an entry of `ls-files --stage` into `<mode> <object>` and the path.
/// Of any other entry, only the path is of use.
pub(super) fn split_entry(entry: &[u8]) -> Result<(String, &[u8])> {
    let tab = entry.iter().position(|byte| *byte == b'\t');
    let tab = tab.ok_or_else(|| EngineError::Git("unreadable index entry".into()))?;
    let fields = String::from_utf8_lossy(&entry[..tab]);
    let known: Vec<_> = fields.split(' ').take(2).collect();
    Ok((known.join(" "), &entry[tab + 1..]))
}

pub(super) fn write_entry(entries: &mut Vec<u8>, known: &str, path: &[u8]) {
    entries.extend_from_slice(known.as_bytes());
    entries.push(b'\t');
    entries.extend_from_slice(path);
    entries.push(0);
}

pub(super) fn nul_separated(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
}

fn not_found(id: &SnapshotId) -> EngineError {
    EngineError::SnapshotNotFound { id: id.to_string() }
}

pub(super) fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("workspace snapshot: {error}"))
}
