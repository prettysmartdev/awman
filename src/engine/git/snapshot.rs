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
use std::path::{Path, PathBuf};

use super::remote_push::RemotePushGit;
use super::transport::{CredentialSource, HostGitTransport, StdinWriter, TransportGuard};
use super::{GitEngine, GitFrontend, FALLBACK_COMMIT_EMAIL, FALLBACK_COMMIT_NAME};
use crate::data::fs::git_metadata::GitMetadataCopy;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::git_transport::{GitTransportOp, SafeRemote};
use crate::data::workspace_snapshot::{SnapshotGap, SnapshotId, SnapshotKey};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// Files are kept byte for byte: no line-ending, encoding or keyword change
/// and no filter, whatever the repository's own attributes ask for.
const RAW_CONTENT: &str = "* -text -filter -ident !working-tree-encoding\n";

/// Far above what a real index needs. An agent can make a file of any size.
const MAX_INDEX_BYTES: u64 = 256 << 20;

/// Submodules in submodules. Each level is read by itself.
const MAX_SUBMODULE_DEPTH: usize = 8;

/// A command line has a limit, and so may a server.
const MAX_REFS_PER_PUSH: usize = 150;

/// Listing reads no file but ignore rules, so it is quick unless an agent put
/// a FIFO where Git expects one of those.
const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A snapshot, with what tells whether a workspace has changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub id: SnapshotId,
    pub tree: String,
    /// The commit that the agent was on.
    pub head: String,
}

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

    /// Remove the snapshots of `key` that [`SnapshotId::may_remove`] allows,
    /// and say which are gone. A `keep` that is not stored is
    /// [`EngineError::SnapshotNotFound`], and nothing is removed.
    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval>;
}

/// `git-refs`: each snapshot is a commit under a hidden ref of its own, in the
/// session's repository. A ref is only ever created or deleted, never moved.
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
        let name = id.ref_name();
        // An empty lease means "must not exist yet". Without it, a push could
        // still fast-forward a ref that is already there.
        let create_only = format!("--force-with-lease={name}:");
        let refspec = format!("{}:{name}", id.commit());
        source.run_transport(&["push", &create_only, "origin", &refspec], sink, guard)?;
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

    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        let list = |sink: &mut dyn GitFrontend| {
            let refs = self.engine.ls_remote_matching(
                &self.url,
                &["--refs"],
                &[&key.ref_pattern()],
                &self.transport,
                sink,
                guard,
            )?;
            self.answered(refs, GitTransportOp::LsRemote, guard)
        };
        let refs = list(sink)?;
        if let Some(keep) = keep {
            if refs.get(&keep.ref_name()).map(String::as_str) != Some(keep.commit()) {
                return Err(not_found(keep));
            }
        }
        let old: Vec<_> = refs
            .keys()
            .filter_map(|name| SnapshotId::from_ref(name))
            .filter(|id| id.key() == key && id.may_remove(epoch, keep))
            .collect();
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
        let left = list(sink)?;
        let (failed, removed): (Vec<_>, Vec<_>) = old
            .into_iter()
            .partition(|id| left.contains_key(&id.ref_name()));
        match refusal {
            Some(error) if removed.is_empty() => Err(error),
            _ => Ok(SnapshotRemoval { removed, failed }),
        }
    }
}

impl GitRefs {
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
    /// - Record each snapshot taken, stored or not, and pass the last one as
    ///   `previous`. Without it, the numbers of an epoch in use start again at
    ///   1, and removing what is older than a kept one could remove a newer.
    /// - After a failed store, store again from this same private directory.
    ///   Taking again gives `None` as long as nothing changes.
    /// - Use a private directory of its own for each snapshot.
    pub fn take_snapshot(
        &mut self,
        key: &SnapshotKey,
        epoch: u64,
        previous: Option<&WorkspaceSnapshot>,
        placed: &[String],
        guard: &TransportGuard,
    ) -> Result<Option<WorkspaceSnapshot>> {
        // LEASE FENCE: once leases exist, check here that `epoch` is current.
        guard.check()?;
        self.prepare_snapshot_metadata()?;
        let head = self
            .resolve_object("HEAD", guard)?
            .ok_or(EngineError::SnapshotEmptyRepository)?;
        // A command may be running, so one badly timed change is no surprise.
        let index = || self.index_workspace(placed, MAX_SUBMODULE_DEPTH, guard);
        match index() {
            Err(EngineError::SnapshotWorkspaceChanged { .. }) => index()?,
            result => result?,
        }
        let tree = self.snapshot_text(&["write-tree"], guard)?;
        let previous = previous.filter(|previous| previous.id.key() == key);
        if previous.is_some_and(|previous| previous.tree == tree && previous.head == head) {
            return Ok(None);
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
                "awman workspace snapshot",
            ],
            guard,
        )?;
        let number = previous
            .filter(|previous| previous.id.epoch() == epoch)
            .map_or(0, |previous| previous.id.number())
            .checked_add(1)
            .ok_or_else(|| EngineError::Git("no snapshot number is left in this epoch".into()))?;
        let id = SnapshotId::new(key.clone(), epoch, number, &commit)
            .map_err(|error| EngineError::Git(error.to_string()))?;
        Ok(Some(WorkspaceSnapshot { id, tree, head }))
    }

    /// Put a fetched snapshot into the clone: its files in the work tree, the
    /// agent's commit as `HEAD` of the checked-out branch, and the difference
    /// as changes that are not staged. Files that Git doesn't know are left.
    ///
    /// No agent may be running in the clone: this writes the work tree by path,
    /// and would follow a directory that is swapped for a link.
    pub fn restore_snapshot(
        &mut self,
        id: &SnapshotId,
        guard: &TransportGuard,
    ) -> Result<WorkspaceSnapshot> {
        self.prepare_snapshot_metadata()?;
        let resolve = |suffix: &str| {
            self.resolve_object(&format!("{}{suffix}", id.commit()), guard)?
                .ok_or_else(|| not_found(id))
        };
        let (tree, head) = (resolve("^{tree}")?, resolve("^1")?);
        // The first index lets Git remove what the snapshot no longer has.
        self.snapshot_git(&["read-tree", "HEAD"], None, guard)?;
        self.snapshot_git(&["read-tree", "--reset", "-u", id.commit()], None, guard)?;
        self.snapshot_git(&["reset", "--quiet", "--mixed", &head], None, guard)?;
        // A file added despite an ignore rule would vanish from Git's view,
        // and from the next snapshot. Keep it known, but not staged.
        let kept = self.snapshot_git(
            &["ls-tree", "-r", "-z", "--name-only", id.commit()],
            None,
            guard,
        )?;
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
        self.save_commit()?;
        Ok(WorkspaceSnapshot {
            id: id.clone(),
            tree,
            head,
        })
    }

    /// Make the private index hold the work tree as it is now. The agent may
    /// be changing it, so Git only lists the paths and awman reads the files:
    /// Git opens by path, and would follow a directory swapped for a link to
    /// somewhere else on the host.
    fn index_workspace(
        &self,
        placed: &[String],
        depth: usize,
        guard: &TransportGuard,
    ) -> Result<()> {
        let paths = self.list_workspace(placed, guard)?;
        let (mut entries, submodules) = self.store_files(&paths, guard)?;
        for (path, commit) in submodules {
            self.check_submodule(&path, &commit, depth, guard)?;
        }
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

    /// Fail unless the submodule at `path` is at `commit` and has nothing else
    /// but files that Git ignores. It is looked at as the clone is: in a private
    /// Git directory, so nothing that is configured in it can run. That compares
    /// raw bytes, and what can't be read that way counts as changed.
    fn check_submodule(
        &self,
        path: &[u8],
        commit: &str,
        depth: usize,
        guard: &TransportGuard,
    ) -> Result<()> {
        let name = String::from_utf8_lossy(path);
        let changed = || EngineError::SnapshotIncomplete {
            path: name.clone().into_owned(),
            reason: SnapshotGap::SubmoduleChanges,
        };
        match self.submodule_is_clean(path, commit, depth, guard) {
            Ok(true) => Ok(()),
            Ok(false) => Err(changed()),
            Err(EngineError::SnapshotIncomplete { path, reason }) => {
                Err(EngineError::SnapshotIncomplete {
                    path: format!("{name}/{path}"),
                    reason,
                })
            }
            Err(EngineError::SnapshotWorkspaceChanged { path }) => {
                Err(EngineError::SnapshotWorkspaceChanged {
                    path: format!("{name}/{path}"),
                })
            }
            Err(EngineError::Git(error)) => {
                guard.check()?;
                tracing::debug!(%error, submodule = %name, "could not read a submodule");
                Err(changed())
            }
            Err(error) => Err(error),
        }
    }

    fn submodule_is_clean(
        &self,
        path: &[u8],
        commit: &str,
        depth: usize,
        guard: &TransportGuard,
    ) -> Result<bool> {
        let (clone, tree) = self.clone_and_tree()?;
        let tree = tree.join(super::path_from_git_bytes(path));
        let metadata = match WorkTree::open(&clone)
            .and_then(|root| root.entry(&tree.join(".git")))
            .map_err(io)?
        {
            WorkTreeEntry::Directory { .. } => Some(tree.join(".git")),
            WorkTreeEntry::File { file, .. } => {
                let mut pointer = String::new();
                file.take(4096).read_to_string(&mut pointer).map_err(io)?;
                pointer
                    .strip_prefix("gitdir: ")
                    .and_then(|pointer| submodule_metadata(&tree, pointer.trim_end()))
            }
            _ => None,
        };
        let Some(metadata) = metadata.filter(|_| depth > 0) else {
            return Ok(false);
        };
        let metadata = clone.join(metadata);
        let private = tempfile::Builder::new()
            .prefix("awman-push-")
            .tempdir_in(self.parent())
            .map_err(io)?;
        // Nothing is fetched or pushed here, so the remote's URL is of no use.
        let mut git = GitEngine::with_env(self.env.clone()).isolate_into(
            private,
            &clone.join(&tree),
            &metadata,
            ".",
            HostGitTransport::user(CredentialSource::Ambient).allow_local(),
            Some(guard.clone()),
        )?;
        git.original = Some((metadata.clone(), metadata));
        if git.resolve_object("HEAD^{commit}", guard)?.as_deref() != Some(commit) {
            return Ok(false);
        }
        git.prepare_snapshot_metadata()?;
        git.index_workspace(&[], depth - 1, guard)?;
        let tree = git.snapshot_text(&["write-tree"], guard)?;
        Ok(git.resolve_object("HEAD^{tree}", guard)? == Some(tree))
    }

    /// The outermost clone, and this work tree relative to it. An agent can
    /// swap any directory below the clone, but not the clone itself.
    fn clone_and_tree(&self) -> Result<(PathBuf, PathBuf)> {
        let mut parts = self.repo_below_parent().components();
        let clone = parts
            .next()
            .ok_or_else(|| EngineError::Git("clone has no name".into()))?;
        Ok((self.parent().join(clone), parts.as_path().into()))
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
        let tracked = self.snapshot_git(&["ls-files", "-t", "--stage", "-z"], None, guard)?;
        let untracked = self.snapshot_git(
            &["ls-files", "-z", "--others", "--exclude-standard"],
            None,
            guard,
        )?;
        if index.exists() {
            fs::remove_file(&index).map_err(io)?;
        }
        // Git names a repository inside the work tree as one directory. Its
        // files can't be in the snapshot, and must not be missing silently.
        if let Some(nested) = nul_separated(&untracked).find(|path| path.ends_with(b"/")) {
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
        let (clone, _) = self.clone_and_tree()?;
        let source = WorkTree::open(&clone).map_err(io)?;
        let below = metadata.strip_prefix(&clone).map_err(|_| {
            EngineError::Git("workspace snapshot: the Git directory is outside the clone".into())
        })?;
        let copy = |name: &str| -> Result<Vec<u8>> {
            guard.check()?;
            let mut bytes = Vec::new();
            match source.entry(&below.join(name)).map_err(io)? {
                WorkTreeEntry::File { file, .. } => {
                    let length = file.metadata().map_err(io)?.len();
                    if length > MAX_INDEX_BYTES {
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
    fn store_files(
        &self,
        paths: &BTreeMap<Vec<u8>, Option<Tracked>>,
        guard: &TransportGuard,
    ) -> Result<(Vec<u8>, Submodules)> {
        let (clone, tree) = self.clone_and_tree()?;
        let root = WorkTree::open(&clone).map_err(io)?;
        let mut entries = Vec::new();
        let mut submodules = Vec::new();
        let mut stored: Vec<(&str, &[u8])> = Vec::new();
        let mut failure = None;
        let mut write = |git: &mut dyn Write| {
            for (path, known) in paths {
                let named = |error: std::io::Error| {
                    let path = String::from_utf8_lossy(path);
                    std::io::Error::new(error.kind(), format!("{path}: {error}"))
                };
                let relative = tree.join(super::path_from_git_bytes(path));
                let incomplete = |reason| EngineError::SnapshotIncomplete {
                    path: String::from_utf8_lossy(path).into_owned(),
                    reason,
                };
                let known = known.as_ref();
                match root.entry(&relative).map_err(named)? {
                    WorkTreeEntry::File { file, executable } => {
                        let known = || known.is_some_and(|k| k.entry.starts_with("100755"));
                        let mode = if executable.unwrap_or_else(known) {
                            "100755"
                        } else {
                            "100644"
                        };
                        let length = file.metadata().map_err(named)?.len();
                        write!(git, "blob\nmark :1\ndata {length}\n")?;
                        if std::io::copy(&mut file.take(length), git)? != length {
                            failure = Some(EngineError::SnapshotWorkspaceChanged {
                                path: String::from_utf8_lossy(path).into_owned(),
                            });
                            return Err(std::io::Error::other("the file became shorter"));
                        }
                        stored.push((mode, path));
                    }
                    WorkTreeEntry::Link(target) => {
                        write!(git, "blob\nmark :1\ndata {}\n", target.len())?;
                        git.write_all(&target)?;
                        stored.push(("120000", path));
                    }
                    WorkTreeEntry::Directory { empty } => {
                        // The commit of a submodule, as the agent's index has it.
                        if let Some(commit) = known.and_then(|k| k.entry.strip_prefix("160000 ")) {
                            // Git doesn't list files here, even when there is
                            // no submodule that they could belong to.
                            let git = root.entry(&relative.join(".git")).map_err(named)?;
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
        let args = ["fast-import", "--quiet", "--done"];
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
        for (object, (mode, path)) in objects.lines().zip(stored) {
            write_entry(&mut entries, &format!("{mode} {object}"), path);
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

    fn resolve_object(&self, name: &str, guard: &TransportGuard) -> Result<Option<String>> {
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
        let mut command = self.command_guarded(false, guard)?;
        command
            .args(["-c", "core.untrackedCache=false"])
            // Without it, Git applies the ignore file in the host user's HOME.
            .args(["-c", "core.excludesFile=/dev/null"])
            .args(args);
        let output = guard.output_with_input(&mut command, input)?;
        // The subcommand comes after any `-c key=value` and `--option`.
        let mut names = args
            .iter()
            .filter(|arg| !arg.starts_with('-') && !arg.contains('='));
        checked(names.next().unwrap_or(&""), output)
    }

    fn snapshot_text(&self, args: &[&str], guard: &TransportGuard) -> Result<String> {
        let output = self.snapshot_git(args, None, guard)?;
        Ok(String::from_utf8_lossy(&output).trim().into())
    }
}

/// The path and the recorded commit of each submodule with files.
type Submodules = Vec<(Vec<u8>, String)>;

/// A path as the agent's index has it.
struct Tracked {
    /// `<mode> <object>`
    entry: String,
    sparse: bool,
}

/// Where the `.git` file of the submodule at `tree` points to, both relative to
/// the clone. `None` for a path that leaves the clone: an agent can write any path
/// of the host into that file.
fn submodule_metadata(tree: &Path, pointer: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut at = tree.to_path_buf();
    for part in Path::new(pointer).components() {
        match part {
            Component::Normal(name) => at.push(name),
            Component::CurDir => {}
            Component::ParentDir if at.pop() => {}
            _ => return None,
        }
    }
    Some(at)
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
fn split_entry(entry: &[u8]) -> Result<(String, &[u8])> {
    let tab = entry.iter().position(|byte| *byte == b'\t');
    let tab = tab.ok_or_else(|| EngineError::Git("unreadable index entry".into()))?;
    let fields = String::from_utf8_lossy(&entry[..tab]);
    let known: Vec<_> = fields.split(' ').take(2).collect();
    Ok((known.join(" "), &entry[tab + 1..]))
}

fn write_entry(entries: &mut Vec<u8>, known: &str, path: &[u8]) {
    entries.extend_from_slice(known.as_bytes());
    entries.push(b'\t');
    entries.extend_from_slice(path);
    entries.push(0);
}

fn nul_separated(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
}

fn not_found(id: &SnapshotId) -> EngineError {
    EngineError::SnapshotNotFound { id: id.to_string() }
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("workspace snapshot: {error}"))
}
