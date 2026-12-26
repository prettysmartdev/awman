//! Workspace snapshots: taking one, putting one back, and the methods that
//! keep them away from this machine.
//!
//! Like push-back, all of it runs in the private Git directory of
//! [`RemotePushGit`], never with the clone's own configuration or hooks. The
//! clone may be written by an agent, so nothing here may start a process that
//! it can choose: the index is made with `ls-files` and `update-index`, which
//! start none.

use std::fs;
use std::path::Path;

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

/// A snapshot, with what tells whether a workspace has changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub id: SnapshotId,
    pub tree: String,
    /// The commit that the agent was on.
    pub head: String,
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
    /// and return them. A `keep` that is not stored is
    /// [`EngineError::SnapshotNotFound`], and nothing is removed.
    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Vec<SnapshotId>>;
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
        )?;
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
    ) -> Result<Vec<SnapshotId>> {
        let refs = self.engine.ls_remote_matching(
            &self.url,
            &["--refs"],
            &[&key.ref_pattern()],
            &self.transport,
            sink,
            guard,
        )?;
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
        if old.is_empty() {
            return Ok(old);
        }
        // There may be no clone here, and a deletion needs no objects.
        let scratch = tempfile::tempdir().map_err(io)?;
        let env = self.engine.env();
        let mut init =
            super::host_command::command_guarded(&env.for_lease_git(), scratch.path(), guard)?;
        init.args(["init", "--quiet", "--bare", "--template=", "."]);
        checked("init", guard.output(&mut init)?)?;
        let mut args = vec!["push".to_string(), "--".into(), self.url.clone()];
        args.extend(old.iter().map(|id| format!(":{}", id.ref_name())));
        self.transport.run(
            self.transport
                .command_guarded(env, scratch.path(), "origin", guard)?,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            GitTransportOp::Push,
            &SafeRemote::from_url(&self.url),
            sink,
            guard,
        )?;
        Ok(old)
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
    pub fn take_snapshot(
        &self,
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
        self.index_workspace(placed, guard)?;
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
            .map_or(1, |previous| previous.id.number() + 1);
        let id = SnapshotId::new(key.clone(), epoch, number, &commit)
            .map_err(|error| EngineError::Git(error.to_string()))?;
        Ok(Some(WorkspaceSnapshot { id, tree, head }))
    }

    /// Put a fetched snapshot into the clone: its files in the work tree, the
    /// agent's commit as `HEAD` of the checked-out branch, and the difference
    /// as changes that are not staged. Files that Git doesn't know are left.
    pub fn restore_snapshot(
        &self,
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
        let kept: std::collections::HashSet<_> = nul_separated(&kept).collect();
        let mut known = Vec::new();
        for path in nul_separated(&ignored).filter(|path| kept.contains(path)) {
            known.extend_from_slice(path);
            known.push(0);
        }
        if !known.is_empty() {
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

    /// Make the private index hold the work tree as it is now. It starts from
    /// the agent's index, because a file that was added despite an ignore rule
    /// is tracked only there. Only its entries are taken over, not its flags:
    /// they could hide changes.
    fn index_workspace(&self, placed: &[String], guard: &TransportGuard) -> Result<()> {
        let index = self.metadata_dir().join("index");
        GitMetadataCopy::mirror(&self.repo.join(".git/index"), &index).map_err(io)?;
        let entries = self.snapshot_git(&["ls-files", "--stage", "-z"], None, guard)?;
        if index.exists() {
            fs::remove_file(&index).map_err(io)?;
        }
        let mut tracked = Vec::new();
        let mut paths = Vec::new();
        for entry in nul_separated(&entries) {
            let path = entry.splitn(2, |byte| *byte == b'\t').nth(1);
            let path = path.ok_or_else(|| EngineError::Git("unreadable index entry".into()))?;
            // A directory that became a link: Git sees the link, not the file.
            let relative = super::path_from_git_bytes(path);
            let behind_link = relative
                .ancestors()
                .skip(1)
                .any(|parent| parent != Path::new("") && self.repo.join(parent).is_symlink());
            if !behind_link {
                tracked.extend_from_slice(entry);
                tracked.push(0);
                paths.extend_from_slice(path);
                paths.push(0);
            }
        }
        self.snapshot_git(
            &["update-index", "-z", "--index-info"],
            Some(&tracked),
            guard,
        )?;
        let untracked = self.snapshot_git(
            &["ls-files", "-z", "--others", "--exclude-standard"],
            None,
            guard,
        )?;
        // Git names a repository inside the work tree as one directory. Its
        // files can't be in the snapshot, and must not be missing silently.
        if let Some(nested) = nul_separated(&untracked).find(|path| path.ends_with(b"/")) {
            return Err(EngineError::SnapshotNestedRepository {
                path: String::from_utf8_lossy(nested).into_owned(),
            });
        }
        // Tracked paths come first, so that a file which became a directory
        // is gone before the files in that directory are added.
        paths.extend_from_slice(&untracked);
        self.snapshot_git(
            &[
                "update-index",
                "--add",
                "--remove",
                "--replace",
                "-z",
                "--stdin",
            ],
            Some(&paths),
            guard,
        )?;
        if !placed.is_empty() {
            let mut args = vec!["--literal-pathspecs", "reset", "--quiet", "HEAD", "--"];
            args.extend(placed.iter().map(String::as_str));
            self.snapshot_git(&args, None, guard)?;
        }
        Ok(())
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
        let mut command = self.command_guarded(false, guard)?;
        command.args(["-c", "core.untrackedCache=false"]).args(args);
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

fn checked(what: &str, output: std::process::Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "workspace snapshot: git {what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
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
