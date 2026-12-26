//! Workspace snapshots: taking one, putting one back, and the methods that
//! keep them away from this machine.
//!
//! Like push-back, all of it runs in the private Git directory of
//! [`RemotePushGit`], never with the clone's own configuration or hooks. The
//! clone may be written by an agent, so nothing here may start a process that
//! it can choose, and no file of a running agent may be opened by its path.

use std::collections::HashSet;
use std::fs;
use std::ops::Bound;

use super::file_list::{checked, nul_separated, Content, LeftOut, LeftOutKind};
use super::remote_push::RemotePushGit;
use super::transport::{HostGitTransport, TransportGuard};
use super::{GitEngine, GitFrontend, FALLBACK_COMMIT_EMAIL, FALLBACK_COMMIT_NAME};
use crate::data::fs::git_metadata::GitMetadataCopy;
use crate::data::git_transport::{GitTransportOp, SafeRemote};
use crate::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// Files are kept byte for byte: no line-ending, encoding or keyword change
/// and no filter, whatever the repository's own attributes ask for.
const RAW_CONTENT: &str = "* -text -filter -ident !working-tree-encoding\n";

/// A command line has a limit, and so may a server.
const MAX_REFS_PER_PUSH: usize = 150;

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
    /// Of a submodule, only the commit in the agent's index is kept.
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
        self.file_list(accept)
            .build_index(placed, Content::Raw, guard)
            .map_err(|error| match error {
                EngineError::WorkspaceChanged { path } => {
                    EngineError::SnapshotWorkspaceChanged { path }
                }
                error => error,
            })?;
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

    fn prepare_snapshot_metadata(&self) -> Result<()> {
        let info = self.metadata_dir().join("info");
        fs::create_dir_all(&info).map_err(io)?;
        fs::write(info.join("attributes"), RAW_CONTENT).map_err(io)?;
        // Only patterns, and they decide what Git ignores in this clone.
        GitMetadataCopy::mirror(&self.repo.join(".git/info/exclude"), &info.join("exclude"))
            .map_err(io)?;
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
        self.file_list(accept).git(args, input, guard)
    }

    fn snapshot_text(&self, args: &[&str], guard: &TransportGuard) -> Result<String> {
        self.file_list(accept).text(args, guard)
    }
}

/// A snapshot has to hold every file of the agent, except for a submodule's.
fn accept(item: &LeftOut) -> Result<()> {
    match item.kind {
        LeftOutKind::NestedRepository | LeftOutKind::FilesWithoutSubmodule => {
            Err(EngineError::SnapshotNestedRepository {
                path: String::from_utf8_lossy(&item.path).into_owned(),
            })
        }
        LeftOutKind::Submodule { .. }
        | LeftOutKind::UnmergedSubmodule { .. }
        | LeftOutKind::UnmergedSubmoduleGone
        | LeftOutKind::RepositoryInsteadOfFile
        | LeftOutKind::OutsideSparse => Ok(()),
    }
}

fn not_found(id: &SnapshotId) -> EngineError {
    EngineError::SnapshotNotFound { id: id.to_string() }
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("workspace snapshot: {error}"))
}
