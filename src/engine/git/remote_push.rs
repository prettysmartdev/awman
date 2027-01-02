//! Host push-back never runs Git against agent-controlled configuration or index.
//! Only inert objects/refs are imported into a private Git directory. Work-tree
//! operations use no system/global config; transport alone uses host credentials.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::file_list::{FileList, LeftOut, LeftOutKind, LISTING_TIMEOUT};
use super::transport::{CredentialSource, HostGitTransport, TransportGuard};
use super::{CommitIdentity, GitCommand, GitEngine, GitFrontend};
use crate::data::fs::git_metadata::{GitMetadataCopy, MetadataPublishError, MetadataSnapshot};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::git_transport::{GitTransportOp, SafeRemote};
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// Guest destination kept outside the workspace and the scratch `/tmp` tmpfs.
pub const CONTAINER_WORKFLOW_GIT_DIR: &str = "/awman/git-transport";

/// Authority for exactly the private metadata owned by a publication helper.
/// A directory overlay cannot construct this authority. Retaining the helper
/// keeps its temporary directory alive through execution.
#[derive(Clone)]
pub struct PrivateGitMount {
    owner: std::sync::Arc<RemotePushGit>,
    identity: Option<crate::data::mount_authority::SourceIdentity>,
}

impl std::fmt::Debug for PrivateGitMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PrivateGitMount")
            .field(&self.owner.metadata_dir())
            .finish()
    }
}

impl PartialEq for PrivateGitMount {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.owner, &other.owner) && self.identity == other.identity
    }
}

impl PrivateGitMount {
    pub(crate) fn host_path(&self) -> &Path {
        self.owner.metadata_dir()
    }

    pub(crate) fn preserve_for_unconfirmed_guest(&self) {
        self.owner
            .preserve_private
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn overlay(&self) -> crate::engine::container::OverlaySpec {
        let path = self.owner.metadata_dir().to_path_buf();
        crate::engine::container::OverlaySpec {
            host_path: path.clone(),
            container_path: CONTAINER_WORKFLOW_GIT_DIR.into(),
            permission: crate::engine::container::OverlayPermission::ReadWrite,
        }
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let path = self.owner.metadata_dir();
        let metadata = fs::symlink_metadata(path).map_err(io)?;
        let identity = crate::data::mount_authority::SourceIdentity::of(path)
            .map_err(|error| EngineError::Git(error.to_string()))?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || self.identity.is_none()
            || identity != self.identity
        {
            return Err(EngineError::Git(
                "private publication metadata changed before launch".into(),
            ));
        }
        Ok(())
    }
}

/// The names of private directories, which are beside the clone.
pub(super) const PRIVATE_PREFIX: &str = "awman-push-";

pub struct RemotePushGit {
    env: crate::data::config::env::EnvSnapshot,
    private: tempfile::TempDir,
    private_identity: Option<crate::data::mount_authority::SourceIdentity>,
    preserve_private: std::sync::atomic::AtomicBool,
    pub(super) repo: PathBuf,
    original: Option<(PathBuf, PathBuf)>,
    /// Where the agent's Git keeps the index of this work tree.
    index_dir: PathBuf,
    transport: HostGitTransport,
    remote: SafeRemote,
    local_guard: Option<TransportGuard>,
    /// What the destination `HEAD` and `index` held when the private copy
    /// was taken; publication refuses to replace anything newer.
    baseline: std::sync::Mutex<MetadataBaseline>,
    /// Only for snapshots.
    pub(super) files: super::snapshot_record::FileRecord,
}

impl Drop for RemotePushGit {
    fn drop(&mut self) {
        if self
            .preserve_private
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.private.disable_cleanup(true);
        }
    }
}

/// Destination identities recorded at private-snapshot time.
#[derive(Debug, Clone, Default)]
struct MetadataBaseline {
    head: Option<MetadataSnapshot>,
    index: Option<MetadataSnapshot>,
}

/// Checked before and throughout every host Git operation of a lease.
#[derive(Clone)]
pub struct LeaseGitGuard {
    pub cancel: tokio_util::sync::CancellationToken,
    pub expiry: Option<tokio::sync::watch::Receiver<awman_time::DateTime<awman_time::Utc>>>,
    pub deadline: awman_time::DateTime<awman_time::Utc>,
}
impl LeaseGitGuard {
    pub fn check(&self) -> Result<()> {
        let deadline = self
            .expiry
            .as_ref()
            .map_or(self.deadline, |expiry| *expiry.borrow());
        if self.cancel.is_cancelled() || awman_time::Utc::now() >= deadline {
            return Err(EngineError::Git("lease Git cancelled or expired".into()));
        }
        Ok(())
    }
}

/// Repository metadata locations captured before any workflow agent runs.
/// Later transport never rediscovers them through a writable `.git` pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowGitSource {
    repo: PathBuf,
    common: PathBuf,
    admin: PathBuf,
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("isolating push-back metadata: {error}"))
}

fn io_at(path: &Path, error: std::io::Error) -> EngineError {
    EngineError::Git(format!(
        "isolating push-back metadata at {}: {error}",
        path.display()
    ))
}

// Reject symlinks and special files, including directory symlinks. In particular,
// never import objects/info/alternates, config, hooks, attributes or split indexes.
fn copy_regular(source: &Path, dest: &Path) -> Result<()> {
    crate::data::fs::git_metadata::GitMetadataCopy::copy(source, dest).map_err(|error| {
        EngineError::Git(format!(
            "isolating push-back metadata copying {} to {}: {error}",
            source.display(),
            dest.display()
        ))
    })
}

/// A loose ref is one line. More than this is none.
const MAX_REF_BYTES: u64 = 64 << 10;

/// Copy the loose refs. An agent can put files of any size and number there,
/// so each is limited, and so are all together.
fn copy_refs(metadata: &Path, to: &Path) -> Result<()> {
    const MAX_REFS: usize = 200_000;
    let root = WorkTree::open(metadata).map_err(io)?;
    let mut left = MAX_REFS;
    let mut todo = vec![PathBuf::from("refs")];
    while let Some(directory) = todo.pop() {
        // A ref that Git is packing at this moment is in `packed-refs` then.
        let Some(names) = root.list(&directory, left).map_err(io)? else {
            continue;
        };
        left -= names.len();
        fs::create_dir_all(to.join(&directory)).map_err(io)?;
        for name in names {
            let at = directory.join(&name);
            match root.entry(&at).map_err(io)? {
                WorkTreeEntry::Directory { .. } => todo.push(at),
                WorkTreeEntry::Absent => {}
                _ if name.as_encoded_bytes().ends_with(b".lock") => {}
                WorkTreeEntry::File { file, .. } => {
                    let mut bytes = Vec::new();
                    file.take(MAX_REF_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map_err(io)?;
                    if bytes.len() as u64 > MAX_REF_BYTES {
                        return Err(EngineError::Git("a Git ref is too large".into()));
                    }
                    fs::write(to.join(&at), bytes).map_err(io)?;
                }
                WorkTreeEntry::Link(_) => {
                    return Err(EngineError::Git("a Git ref is a link".into()));
                }
            }
        }
    }
    Ok(())
}

/// All but `info`, which can name objects elsewhere on the host.
fn copy_objects(metadata: &Path, to: &Path) -> Result<()> {
    let objects = metadata.join("objects");
    let at = |error| io_at(&objects, error);
    if !fs::symlink_metadata(&objects).map_err(at)?.is_dir() {
        return Err(EngineError::Git("unsafe Git objects directory".into()));
    }
    for entry in fs::read_dir(&objects).map_err(at)? {
        let entry = entry.map_err(at)?;
        if entry.file_name() != "info" {
            copy_regular(&entry.path(), &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Mirror one destination file privately and return the snapshot of exactly
/// the bytes mirrored, so publication can later prove nothing changed since.
fn mirror(source: &Path, dest: &Path) -> Result<MetadataSnapshot> {
    GitMetadataCopy::mirror(source, dest).map_err(|error| {
        EngineError::Git(format!(
            "isolating push-back metadata copying {} to {}: {error}",
            source.display(),
            dest.display()
        ))
    })
}

fn snapshot(path: &Path) -> Result<MetadataSnapshot> {
    GitMetadataCopy::snapshot(path).map_err(|error| io_at(path, error))
}

/// Surface a refused or failed publication, including a directory-sync failure
/// after a complete replacement. awman never resets or rebuilds the index.
pub(super) fn publish_error(what: &str, error: MetadataPublishError) -> EngineError {
    let hint = match &error {
        MetadataPublishError::Locked(_) => {
            " (wait for the other Git command to finish; if none is running, \
             remove the stale lock yourself)"
        }
        MetadataPublishError::Changed(_) => {
            " (the repository was modified outside this operation; awman left \
             the newer state in place)"
        }
        _ => "",
    };
    EngineError::Git(format!("publishing {what}: {error}{hint}"))
}

impl GitEngine {
    pub fn ensure_workflow_git_source_unchanged(&self, source: &WorkflowGitSource) -> Result<()> {
        if self.capture_workflow_git_source(&source.repo)? != *source {
            return Err(EngineError::Git(
                "workflow Git metadata layout changed after agent execution".into(),
            ));
        }
        Ok(())
    }

    pub fn capture_workflow_git_source(&self, repo: &Path) -> Result<WorkflowGitSource> {
        let common = fs::canonicalize(self.git_common_dir(repo)?).map_err(io)?;
        let output = super::host_command::command(self.env(), repo)?
            .args(["rev-parse", "--absolute-git-dir"])
            .current_dir(repo)
            .output()
            .map_err(io)?;
        if !output.status.success() {
            return Err(EngineError::Git("cannot locate worktree metadata".into()));
        }
        let admin = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        Ok(WorkflowGitSource {
            repo: fs::canonicalize(repo).map_err(io)?,
            common,
            admin: fs::canonicalize(admin).map_err(io)?,
        })
    }

    /// Snapshot inert metadata using the layout pinned before agents ran.
    pub fn isolate_workflow_transport(
        &self,
        source: &WorkflowGitSource,
        url: &str,
    ) -> Result<RemotePushGit> {
        let mut isolated = self.isolate_transport(&source.repo, &source.common, url)?;
        isolated.original = Some((source.common.clone(), source.admin.clone()));
        isolated.index_dir = source.admin.clone();
        // A linked worktree has a distinct HEAD and index.
        isolated.mirror_admin()?;
        Ok(isolated)
    }

    /// Delete the private directories beside `clone` that are left there. None
    /// of them may be in use. One that can't be deleted is only logged.
    pub fn delete_private_directories(&self, clone: &Path) -> Result<()> {
        let Some(parent) = clone.parent().filter(|parent| parent.is_dir()) else {
            return Ok(());
        };
        for entry in fs::read_dir(parent).map_err(|error| io_at(parent, error))? {
            let entry = entry.map_err(|error| io_at(parent, error))?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(PRIVATE_PREFIX) {
                let path = entry.path();
                if let Err(error) = self.delete_directory(&path) {
                    tracing::warn!(path = %path.display(), %error, "Failed to delete a private Git directory");
                }
            }
        }
        Ok(())
    }

    pub fn isolate_remote_push(&self, repo: &Path, url: &str) -> Result<RemotePushGit> {
        let metadata = repo.join(".git");
        if !fs::symlink_metadata(&metadata).map_err(io)?.is_dir() {
            return Err(EngineError::Git(
                "remote clone must have a real .git directory".into(),
            ));
        }
        self.isolate_transport(repo, &metadata, url)
    }

    fn isolate_transport(&self, repo: &Path, metadata: &Path, url: &str) -> Result<RemotePushGit> {
        self.isolate_transport_with(
            repo,
            metadata,
            url,
            HostGitTransport::user(CredentialSource::Ambient).allow_local(),
        )
    }

    pub fn isolate_remote_push_with_transport(
        &self,
        repo: &Path,
        url: &str,
        transport: HostGitTransport,
    ) -> Result<RemotePushGit> {
        let metadata = repo.join(".git");
        if !fs::symlink_metadata(&metadata).map_err(io)?.is_dir() {
            return Err(EngineError::Git(
                "remote clone must have a real .git directory".into(),
            ));
        }
        self.isolate_transport_with(repo, &metadata, url, transport)
    }

    pub fn isolate_remote_push_guarded(
        &self,
        repo: &Path,
        url: &str,
        transport: HostGitTransport,
        guard: TransportGuard,
    ) -> Result<RemotePushGit> {
        let objects = |to: &Path| copy_objects(&repo.join(".git"), to);
        self.isolate_with_objects(repo, url, transport, guard, &objects)
    }

    /// `objects` puts the clone's objects into the directory that it is given.
    pub(super) fn isolate_with_objects(
        &self,
        repo: &Path,
        url: &str,
        transport: HostGitTransport,
        guard: TransportGuard,
        objects: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<RemotePushGit> {
        let metadata = repo.join(".git");
        if !fs::symlink_metadata(&metadata).map_err(io)?.is_dir() {
            return Err(EngineError::Git(
                "remote clone must have a real .git directory".into(),
            ));
        }
        self.isolate_transport_with_guard(repo, &metadata, url, transport, Some(guard), objects)
    }

    fn isolate_transport_with(
        &self,
        repo: &Path,
        metadata: &Path,
        url: &str,
        transport: HostGitTransport,
    ) -> Result<RemotePushGit> {
        let objects = |to: &Path| copy_objects(metadata, to);
        self.isolate_transport_with_guard(repo, metadata, url, transport, None, &objects)
    }
    fn isolate_transport_with_guard(
        &self,
        repo: &Path,
        metadata: &Path,
        url: &str,
        transport: HostGitTransport,
        local_guard: Option<TransportGuard>,
        objects: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<RemotePushGit> {
        if let Some(guard) = &local_guard {
            guard.check()?;
        }
        transport.check_url(url)?;
        let repo = fs::canonicalize(repo).map_err(io)?;
        // A sibling of the clone is outside its bind mount even when the
        // server's TMPDIR was configured inside the repository.
        let parent = repo
            .parent()
            .ok_or_else(|| EngineError::Git("clone has no parent directory".into()))?;
        let private = tempfile::Builder::new()
            .prefix(PRIVATE_PREFIX)
            .tempdir_in(parent)
            .map_err(|error| io_at(parent, error))?;
        let git = RemotePushGit {
            env: self.env().clone(),
            private_identity: crate::data::mount_authority::SourceIdentity::of(private.path())
                .map_err(|error| EngineError::Git(error.to_string()))?,
            private,
            preserve_private: std::sync::atomic::AtomicBool::new(false),
            repo: repo.to_path_buf(),
            original: None,
            index_dir: repo.join(".git"),
            transport,
            remote: SafeRemote::from_url(url),
            local_guard,
            baseline: Default::default(),
            files: Default::default(),
        };
        let dir = git.private.path();
        fs::create_dir_all(dir.join("objects"))
            .map_err(|error| io_at(&dir.join("objects"), error))?;
        fs::create_dir_all(dir.join("refs")).map_err(|error| io_at(&dir.join("refs"), error))?;
        // The private index is rebuilt before any commit; only the
        // destination's identity is recorded so copy-back cannot clobber it.
        let head = mirror(&metadata.join("HEAD"), &dir.join("HEAD"))?;
        if head.is_absent() {
            return Err(EngineError::Git("repository has no HEAD".into()));
        }
        *git.baseline.lock().expect("baseline lock") = MetadataBaseline {
            head: Some(head),
            index: Some(snapshot(&metadata.join("index"))?),
        };
        copy_refs(metadata, dir)?;
        for name in ["packed-refs", "shallow"] {
            let source = metadata.join(name);
            if source.try_exists().map_err(|error| io_at(&source, error))? {
                copy_regular(&source, &dir.join(name))?;
            }
        }
        objects(&dir.join("objects"))?;
        // Config is authored here, never copied from the writable clone.
        fs::write(
            dir.join("config"),
            "[core]\nrepositoryformatversion = 0\nbare = false\n",
        )
        .map_err(|error| io_at(&dir.join("config"), error))?;
        let mut sink = crate::data::message::RecordingMessageSink::new();
        git.run(&["config", "remote.origin.url", url], false, &mut sink)?;
        git.run(
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            false,
            &mut sink,
        )?;
        // Preserve only identity and object-format values from local config, without includes.
        let local = dir.join("source-config");
        // Git must parse a private snapshot, never reopen an agent-swappable
        // pathname after a separate symlink check.
        copy_regular(&metadata.join("config"), &local)?;
        {
            for key in ["user.name", "user.email", "extensions.objectformat"] {
                let mut probe = crate::engine::host_cli::command(&self.env.for_lease_git(), "git");
                probe
                    .args(["config", "--no-includes", "--file"])
                    // Keep Git's path parser away from Windows verbatim paths.
                    .arg("source-config")
                    .args(["--get", key])
                    .current_dir(dir);
                let output = git
                    .local_guard
                    .clone()
                    .unwrap_or_else(|| {
                        TransportGuard::new(tokio_util::sync::CancellationToken::new())
                    })
                    .output(&mut probe)?;
                if output.status.success() {
                    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if key == "extensions.objectformat" {
                        // Object format is inert metadata needed to interpret
                        // SHA-256 repositories, not an executable setting.
                        if value != "sha1" && value != "sha256" {
                            return Err(EngineError::Git("unsupported Git object format".into()));
                        }
                        git.run(
                            &["config", "core.repositoryformatversion", "1"],
                            false,
                            &mut sink,
                        )?;
                    }
                    git.run(&["config", key, &value], false, &mut sink)?;
                } else if output.status.code() != Some(1) {
                    // Exit 1 means the key is absent. A read/parse error must
                    // not silently discard identity or the object format.
                    return Err(EngineError::Git(format!(
                        "read isolated Git config: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
            }
        }
        fs::remove_file(&local).map_err(|error| io_at(&local, error))?;
        Ok(git)
    }
}

impl RemotePushGit {
    /// Bind this helper's owned metadata at its fixed guest destination.
    pub fn container_mount(self: &std::sync::Arc<Self>) -> Result<PrivateGitMount> {
        let mount = PrivateGitMount {
            owner: self.clone(),
            identity: self.private_identity,
        };
        mount.verify()?;
        Ok(mount)
    }

    /// Use the lease transport for this push-back's `ls-remote` and push.
    pub fn with_lease_transport(
        mut self,
        transport: super::lease_transport::LeaseTransport,
    ) -> Self {
        self.env = self.env.for_lease_git();
        self.transport = transport.host_transport();
        self
    }

    pub fn metadata_dir(&self) -> &Path {
        self.private.path()
    }

    pub fn refresh_workflow_metadata(&self) -> Result<()> {
        let Some((common, _)) = &self.original else {
            return Ok(());
        };
        for name in ["objects", "refs", "packed-refs", "shallow"] {
            let source = common.join(name);
            if name == "objects" {
                for entry in fs::read_dir(&source).map_err(io)? {
                    let entry = entry.map_err(io)?;
                    if entry.file_name() != "info" {
                        copy_regular(
                            &entry.path(),
                            &self.private.path().join("objects").join(entry.file_name()),
                        )?;
                    }
                }
            } else if source.exists() {
                copy_regular(&source, &self.private.path().join(name))?;
            }
        }
        self.mirror_admin()
    }

    /// Mirror the pinned admin `HEAD` and `index` into the private metadata
    /// and record exactly what was mirrored as the publication baseline.
    fn mirror_admin(&self) -> Result<()> {
        let Some((_, admin)) = &self.original else {
            return Ok(());
        };
        let head = mirror(&admin.join("HEAD"), &self.private.path().join("HEAD"))?;
        if head.is_absent() {
            return Err(EngineError::Git("worktree metadata has no HEAD".into()));
        }
        let index = mirror(&admin.join("index"), &self.private.path().join("index"))?;
        *self.baseline.lock().expect("baseline lock") = MetadataBaseline {
            head: Some(head),
            index: Some(index),
        };
        Ok(())
    }

    /// Publish only inert Git state after an isolated setup fetch/pull.
    ///
    /// `HEAD` and `index` are published only when the setup step changed
    /// them, and only while the live files still match the snapshot taken
    /// before the step: both `<name>.lock` files are held and verified before
    /// either is renamed into place. A live index staged meanwhile is
    /// reported, never overwritten.
    pub fn sync_workflow_metadata(&self) -> Result<()> {
        let Some((common, admin)) = &self.original else {
            return Ok(());
        };
        let mut baseline = self.baseline.lock().expect("baseline lock");
        let mut pending = Vec::new();
        let mut published = baseline.clone();
        for (name, expected, slot) in [
            ("index", &baseline.index, &mut published.index),
            ("HEAD", &baseline.head, &mut published.head),
        ] {
            let source = self.private.path().join(name);
            let current = snapshot(&source)?;
            // Unchanged by the step, or removed by it: nothing to publish
            // (awman never deletes a live index or HEAD).
            let changed = Some(&current) != expected.as_ref();
            if current.is_absent() || (name == "index" && !changed) {
                continue;
            }
            let expected = expected.as_ref().ok_or_else(|| {
                EngineError::Git(format!(
                    "workflow Git {name} has no pre-step snapshot; refusing to publish it"
                ))
            })?;
            let what = format!("workflow setup Git {name}");
            pending.push((
                GitMetadataCopy::prepare(&source, &admin.join(name), expected)
                    .map_err(|error| publish_error(&what, error))?,
                what,
                changed,
            ));
            *slot = Some(current);
        }
        // Refuse an index/HEAD conflict before exposing any setup refs. Even
        // an unchanged symbolic HEAD is locked and checked: an identical-tree
        // branch switch can leave index bytes unchanged.
        for name in ["objects", "refs", "packed-refs", "shallow"] {
            let source = self.private.path().join(name);
            if source.try_exists().map_err(io)? {
                if name == "objects" {
                    copy_new_objects(&source, &common.join(name))?;
                } else {
                    copy_regular(&source, &common.join(name))?;
                }
            }
        }
        for (publication, what, changed) in pending {
            if changed {
                publication
                    .commit()
                    .map_err(|error| publish_error(&what, error))?;
            }
        }
        *baseline = published;
        Ok(())
    }
    fn run(&self, args: &[&str], transport: bool, sink: &mut dyn GitFrontend) -> Result<Output> {
        self.run_guarded(args, transport, sink, None)
    }

    /// The Git command (before subcommand arguments) for one operation on
    /// the private metadata. Every transport call (`ls-remote`, `push`) is
    /// built by [`HostGitTransport::command`], exactly like clone and
    /// setup fetch for that session or lease; everything else uses the
    /// local hardening below. Public so its isolation (environment, pinned
    /// settings, helper) can be inspected without running it.
    pub fn command(&self, transport: bool) -> Result<Command> {
        self.command_guarded(
            transport,
            &self
                .local_guard
                .clone()
                .unwrap_or_else(|| TransportGuard::new(tokio_util::sync::CancellationToken::new())),
        )
    }
    pub(super) fn command_guarded(
        &self,
        transport: bool,
        guard: &TransportGuard,
    ) -> Result<Command> {
        const PUSH_SETTINGS: [&str; 4] = [
            "-c",
            "push.followTags=false",
            "-c",
            "push.recurseSubmodules=no",
        ];
        let mut command = if transport {
            self.transport
                .command_guarded(&self.env, self.private.path(), "origin", guard)?
        } else {
            super::host_command::command_guarded(
                &self.env.for_lease_git(),
                self.private.path(),
                guard,
            )?
        };
        command.args(PUSH_SETTINGS);
        command
            .current_dir(self.private.path())
            // Git parses these paths itself; Rust's Windows canonical paths
            // use the verbatim prefix, which Git's repository discovery does
            // not accept here. Both locations are siblings, so relative paths
            // avoid translating or weakening the pinned filesystem paths.
            .env("GIT_DIR", ".")
            .env(
                "GIT_WORK_TREE",
                Path::new("..").join(self.repo.file_name().expect("clone has a parent")),
            )
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        if !transport {
            command
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
        }
        Ok(command)
    }
    fn run_guarded(
        &self,
        args: &[&str],
        transport: bool,
        sink: &mut dyn GitFrontend,
        guard: Option<&LeaseGitGuard>,
    ) -> Result<Output> {
        if let Some(guard) = guard {
            guard.check()?;
        }
        if transport {
            let mut transport_guard = guard
                .map(TransportGuard::from)
                .unwrap_or_else(|| TransportGuard::new(tokio_util::sync::CancellationToken::new()));
            transport_guard.timeout = super::push_retry::PUSH_FIRST_ATTEMPT_TIMEOUT;
            return self.run_transport(args, sink, &transport_guard);
        }
        let display = GitCommand::new(args);
        sink.command_started(&display);
        let mut command = self.command(false)?;
        command.args(args);
        let output = if let Some(local) = &self.local_guard {
            local.output(&mut command)?
        } else {
            bounded_output_guarded(&mut command, std::time::Duration::from_secs(120), guard)?
        };
        if let Some(guard) = guard {
            guard.check()?;
        }
        for line in String::from_utf8_lossy(&output.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&output.stderr).lines())
        {
            if !line.trim().is_empty() {
                sink.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: line.into(),
                });
            }
        }
        if !output.status.success() {
            return Err(EngineError::Git(format!(
                "{display} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(output)
    }

    /// One `ls-remote`, `fetch` or `push` through the shared transport runner.
    pub(super) fn run_transport(
        &self,
        args: &[&str],
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Output> {
        let op = match args.first().copied() {
            Some("ls-remote") => GitTransportOp::LsRemote,
            Some("fetch") => GitTransportOp::Fetch,
            Some("push") => GitTransportOp::Push,
            _ => {
                return Err(EngineError::Git(
                    "unsupported push transport operation".into(),
                ));
            }
        };
        self.transport.run(
            self.command_guarded(true, guard)?,
            args,
            op,
            &self.remote,
            sink,
            guard,
        )
    }

    /// The remote identifier this push-back publishes to (never a credential).
    pub fn remote(&self) -> &SafeRemote {
        &self.remote
    }

    /// Head check: where `refs/heads/<branch>` points on the remote now,
    /// bounded by `guard` (cancellation, deadline/expiry, process timeout).
    pub fn remote_head(
        &self,
        branch: &str,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}");
        let output = self.run_transport(&["ls-remote", "--refs", "origin", &name], sink, guard)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| {
                let (sha, reference) = line.split_once('\t')?;
                (reference == name).then(|| sha.to_string())
            }))
    }

    /// One push of `HEAD` to `refs/heads/<branch>`: never forced, never
    /// repeated by this method. Retry and the head check between attempts
    /// belong to [`super::push_publish::PushPublisher`].
    pub fn push_head(
        &self,
        branch: &str,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()> {
        let refspec = format!("HEAD:refs/heads/{branch}");
        self.run_transport(&["push", "origin", &refspec], sink, guard)?;
        guard.check()
    }

    /// Whether `branch` of the remote has `sha`, at its head or below it.
    /// Fetches the branch if it points elsewhere.
    pub fn remote_contains(&self, branch: &str, sha: &str, guard: &TransportGuard) -> Result<bool> {
        let mut sink = crate::data::message::RecordingMessageSink::new();
        let Some(head) = self.remote_head(branch, &mut sink, guard)? else {
            return Ok(false);
        };
        if head == sha {
            return Ok(true);
        }
        let name = format!("refs/heads/{branch}");
        let fetch = ["fetch", "--no-tags", "origin", &name];
        self.run_transport(&fetch, &mut sink, guard)?;
        let mut command = self.command_guarded(false, guard)?;
        command.args(["merge-base", "--is-ancestor", sha, &head]);
        Ok(guard.output(&mut command)?.status.success())
    }

    /// Mirror a publication of `sha` to `branch` into the clone: its
    /// upstream configuration and remote-tracking ref. Used after a push
    /// and after a head check found the push had already landed (its
    /// response was lost), so both leave the clone in the same state.
    pub fn record_published(&self, branch: &str, sha: &str) -> Result<()> {
        let mut sink = crate::data::message::RecordingMessageSink::new();
        let reference = format!("refs/remotes/origin/{branch}");
        self.run(&["update-ref", &reference, sha], false, &mut sink)?;
        self.mirror_upstream(branch)
    }

    fn text(&self, args: &[&str], transport: bool, sink: &mut dyn GitFrontend) -> Result<String> {
        Ok(
            String::from_utf8_lossy(&self.run(args, transport, sink)?.stdout)
                .trim()
                .into(),
        )
    }

    pub fn head(&self, sink: &mut dyn GitFrontend) -> Result<String> {
        self.text(&["rev-parse", "--verify", "HEAD^{commit}"], false, sink)
    }
    pub fn head_guarded(&self, guard: &TransportGuard) -> Result<String> {
        let mut command = self.command_guarded(false, guard)?;
        command.args(["rev-parse", "--verify", "HEAD^{commit}"]);
        let output = guard.output(&mut command)?;
        if !output.status.success() {
            return Err(EngineError::Git("cannot resolve intended HEAD".into()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    }

    pub fn origin_sha(&self, branch: &str, sink: &mut dyn GitFrontend) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}");
        let output = self.text(&["ls-remote", "--refs", "origin", &name], true, sink)?;
        Ok(output.lines().find_map(|line| {
            let (sha, reference) = line.split_once('\t')?;
            (reference == name).then(|| sha.to_string())
        }))
    }

    pub fn origin_sha_guarded(
        &self,
        branch: &str,
        sink: &mut dyn GitFrontend,
        guard: &LeaseGitGuard,
    ) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}");
        let output = self.run_guarded(
            &["ls-remote", "--refs", "origin", &name],
            true,
            sink,
            Some(guard),
        )?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| {
                let (sha, reference) = line.split_once('\t')?;
                (reference == name).then(|| sha.to_string())
            }))
    }
    pub fn push_guarded(
        &self,
        branch: &str,
        sink: &mut dyn GitFrontend,
        guard: &LeaseGitGuard,
    ) -> Result<String> {
        let refspec = format!("HEAD:refs/heads/{branch}");
        self.run_guarded(&["push", "origin", &refspec], true, sink, Some(guard))?;
        guard.check()?;
        self.head(sink)
    }

    pub fn has_unpublished_commits(&self, sink: &mut dyn GitFrontend) -> Result<bool> {
        Ok(self.text(
            &[
                "rev-list",
                "--count",
                "HEAD",
                "--not",
                "--remotes=origin",
                "--tags",
            ],
            false,
            sink,
        )? != "0")
    }

    pub fn commit_leftovers(&self, message: &str, sink: &mut dyn GitFrontend) -> Result<()> {
        self.commit_leftovers_impl(message, sink, None, None)
    }
    /// Commit leftovers under a lease guard. `identity` is an already
    /// validated fixed `(name, email)` (non-empty, no control characters):
    /// when given it authors and commits, and neither the clone's nor the
    /// host's identity is consulted or written.
    pub fn commit_leftovers_guarded(
        &self,
        message: &str,
        sink: &mut dyn GitFrontend,
        guard: &LeaseGitGuard,
        identity: Option<(&str, &str)>,
    ) -> Result<()> {
        self.commit_leftovers_impl(message, sink, Some(guard), identity)
    }
    fn text_guarded(
        &self,
        args: &[&str],
        transport: bool,
        sink: &mut dyn GitFrontend,
        guard: Option<&LeaseGitGuard>,
    ) -> Result<String> {
        Ok(
            String::from_utf8_lossy(&self.run_guarded(args, transport, sink, guard)?.stdout)
                .trim()
                .into(),
        )
    }
    fn commit_leftovers_impl(
        &self,
        message: &str,
        sink: &mut dyn GitFrontend,
        guard: Option<&LeaseGitGuard>,
        fixed: Option<(&str, &str)>,
    ) -> Result<()> {
        // Use host identity when local identity is absent, but never import other
        // global config (filters, signing, etc.) into work-tree operations.
        let mut fallback_used = false;
        let keys: &[&str] = if fixed.is_some() {
            &[]
        } else {
            &["user.name", "user.email"]
        };
        for &key in keys {
            let configured = self
                .text_guarded(&["config", "--get", key], false, sink, guard)
                .ok();
            if configured.as_deref().is_none_or(str::is_empty) {
                let mut probe = crate::engine::host_cli::command(&self.env, "git");
                probe
                    .args(["config", "--get", key])
                    .current_dir(self.private.path())
                    .env("GIT_DIR", ".");
                let host = self.plumbing_guard(guard).output(&mut probe)?;
                let value = String::from_utf8_lossy(&host.stdout).trim().to_string();
                fallback_used |= value.is_empty();
                let fallback = if key == "user.name" {
                    super::FALLBACK_COMMIT_NAME
                } else {
                    super::FALLBACK_COMMIT_EMAIL
                };
                self.run_guarded(
                    &[
                        "config",
                        key,
                        if value.is_empty() { fallback } else { &value },
                    ],
                    false,
                    sink,
                    guard,
                )?;
            }
        }
        let (identity, text) = match fixed {
            // `-c key=value` keeps each value a single argument even when it
            // starts with `-`, and writes nothing into the clone's config.
            Some((name, email)) => (
                CommitIdentity {
                    name: name.into(),
                    email: email.into(),
                    fallback: false,
                    overrides: vec![
                        "-c".into(),
                        format!("user.name={name}"),
                        "-c".into(),
                        format!("user.email={email}"),
                    ],
                },
                format!("committing as {name} <{email}> (workflow prerequisites)"),
            ),
            None => {
                let identity = CommitIdentity {
                    name: self.text_guarded(
                        &["config", "--get", "user.name"],
                        false,
                        sink,
                        guard,
                    )?,
                    email: self.text_guarded(
                        &["config", "--get", "user.email"],
                        false,
                        sink,
                        guard,
                    )?,
                    fallback: fallback_used,
                    overrides: Vec::new(),
                };
                let text = identity.describe();
                (identity, text)
            }
        };
        sink.write_message(UserMessage {
            level: MessageLevel::Info,
            text,
        });
        // Only a snapshot writes this file, and it switches conversion off.
        let attributes = self.private.path().join("info/attributes");
        if attributes.exists() {
            fs::remove_file(&attributes).map_err(io)?;
        }
        let guard = &self.plumbing_guard(guard);
        let head = self
            .resolve_object("HEAD^{commit}", guard)?
            .ok_or_else(|| {
                EngineError::Git(
                    "cannot commit leftover files: the repository has no commit to add them to"
                        .into(),
                )
            })?;
        let files = self.file_list();
        for item in files.build_index(guard)? {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: left_out_warning(&item),
            });
        }
        if let Some(commit) = files.commit_index(&head, message, &identity.overrides, guard)? {
            self.save_commit()?;
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("committed leftover files as {commit}"),
            });
        }
        Ok(())
    }

    /// The guard of the lease or of this helper, for local Git commands.
    fn plumbing_guard(&self, lease: Option<&LeaseGitGuard>) -> TransportGuard {
        match (lease, &self.local_guard) {
            (Some(lease), _) => lease.into(),
            (None, Some(local)) => local.clone(),
            (None, None) => TransportGuard {
                timeout: std::time::Duration::from_secs(120),
                ..TransportGuard::new(tokio_util::sync::CancellationToken::new())
            },
        }
    }

    /// The files of the clone, with an index in the private directory.
    pub(super) fn file_list(&self) -> FileList<'_> {
        FileList {
            work_tree: &self.repo,
            agent_index_dir: &self.index_dir,
            index: self.private.path().join("index"),
            // A sibling of the clone, like the private directory. That one can
            // be mounted in a container.
            scratch_parent: self.repo.parent().expect("clone has a parent"),
            command: Box::new(|guard| {
                let mut command = self.command_guarded(false, guard)?;
                // Without it, Git applies the ignore file in the host user's HOME.
                command.args(["-c", "core.excludesFile=/dev/null"]);
                Ok(command)
            }),
            listing_timeout: LISTING_TIMEOUT,
        }
    }

    /// Where the work tree's own `HEAD` and `index` are.
    pub(super) fn source_metadata(&self) -> &Path {
        &self.index_dir
    }

    pub(super) fn save_commit(&self) -> Result<()> {
        // Copy inert commit objects/index back even if the subsequent push fails.
        // The original metadata is never used as a Git execution context.
        let metadata = self.repo.join(".git");
        let (common, admin) = self
            .original
            .as_ref()
            .map(|(common, admin)| (common.as_path(), admin.as_path()))
            .unwrap_or((&metadata, &metadata));
        ensure_no_links(common)?;
        ensure_no_links(admin)?;
        copy_new_objects(
            &self.private.path().join("objects"),
            &common.join("objects"),
        )?;
        let mut baseline = self.baseline.lock().expect("baseline lock");
        let no_baseline = |name: &str| {
            EngineError::Git(format!(
                "push-back Git {name} has no pre-commit snapshot; refusing to publish it"
            ))
        };
        // Hold and verify every lock before renaming anything, so a refused
        // index leaves HEAD, its branch ref and the index all unchanged.
        let index_source = self.private.path().join("index");
        let published_index = snapshot(&index_source)?;
        let index = GitMetadataCopy::prepare(
            &index_source,
            &admin.join("index"),
            baseline
                .index
                .as_ref()
                .ok_or_else(|| no_baseline("index"))?,
        )
        .map_err(|error| publish_error("push-back Git index", error))?;
        let head_source = self.private.path().join("HEAD");
        let published_head = snapshot(&head_source)?;
        // Keep this guard through branch-ref and index publication even for
        // symbolic HEAD; dropping an unchanged guard does not replace HEAD.
        let head_guard = GitMetadataCopy::prepare(
            &head_source,
            &admin.join("HEAD"),
            baseline.head.as_ref().ok_or_else(|| no_baseline("HEAD"))?,
        )
        .map_err(|error| publish_error("push-back Git HEAD", error))?;
        let head = fs::read_to_string(self.private.path().join("HEAD")).map_err(io)?;
        let symbolic = head.trim().starts_with("ref: ");
        if let Some(reference) = head.trim().strip_prefix("ref: ") {
            if !reference.starts_with("refs/heads/")
                || reference.split('/').any(|s| s == ".." || s.is_empty())
            {
                return Err(EngineError::Git("unsafe HEAD ref".into()));
            }
            // Branch refs go through Git's own `<ref>.lock` and a rename. A ref
            // that is still packed has not moved since the private copy.
            let source = self.private.path().join(reference);
            if source.try_exists().map_err(io)? {
                copy_regular(&source, &common.join(reference))?;
            }
        }
        index
            .commit()
            .map_err(|error| publish_error("push-back Git index", error))?;
        if symbolic {
            drop(head_guard);
        } else {
            head_guard
                .commit()
                .map_err(|error| publish_error("push-back Git HEAD", error))?;
        }
        baseline.index = Some(published_index);
        baseline.head = Some(published_head);
        Ok(())
    }

    pub fn push(&self, branch: &str, sink: &mut dyn GitFrontend) -> Result<String> {
        let refspec = format!("HEAD:refs/heads/{branch}");
        self.run(&["push", "-u", "origin", &refspec], true, sink)?;
        self.mirror_upstream(branch)?;
        self.head(sink)
    }

    fn mirror_upstream(&self, branch: &str) -> Result<()> {
        // Mirror the new upstream in the clone using config-file-only operations.
        // Parsing that file does not run its hooks, helpers or includes.
        let fallback = self.repo.join(".git");
        let metadata = self
            .original
            .as_ref()
            .map(|(common, _)| common.as_path())
            .unwrap_or(&fallback);
        ensure_no_links(metadata)?;
        for (key, value) in [
            (format!("branch.{branch}.remote"), "origin".to_string()),
            (
                format!("branch.{branch}.merge"),
                format!("refs/heads/{branch}"),
            ),
        ] {
            let mut probe = crate::engine::host_cli::command(&self.env.for_lease_git(), "git");
            probe
                .args(["config", "--no-includes", "--file"])
                .arg("config")
                .args([&key, &value])
                // This is an explicit file-only config edit, never a worktree
                // or transport operation against the original repository.
                .current_dir(metadata);
            let output = self
                .local_guard
                .clone()
                .unwrap_or_else(|| TransportGuard::new(tokio_util::sync::CancellationToken::new()))
                .output(&mut probe)?;
            if !output.status.success() {
                return Err(EngineError::Git(
                    "cannot record published branch configuration".into(),
                ));
            }
        }
        let reference = format!("refs/remotes/origin/{branch}");
        let source = self.private.path().join(&reference);
        if !source.exists() {
            // An up-to-date push can leave this ref packed. Materialize the
            // resolved hash in our private metadata before the safe copy.
            let sha = self.text(
                &["rev-parse", "--verify", &reference],
                false,
                &mut crate::data::message::RecordingMessageSink::new(),
            )?;
            fs::create_dir_all(source.parent().expect("ref parent")).map_err(io)?;
            fs::write(&source, format!("{sha}\n")).map_err(io)?;
        }
        copy_regular(&source, &metadata.join(reference))
    }
}

/// What the user has to know about work that a commit doesn't hold.
/// The agent chose the path, so control characters in it are escaped.
pub(super) fn left_out_warning(item: &LeftOut) -> String {
    let path = String::from_utf8_lossy(&item.path);
    let path = path.escape_debug();
    match item.kind {
        LeftOutKind::Submodule { unread: None } => format!(
            "submodule {path}: awman did not look inside it; only the commit that is checked out \
             there is recorded, and work that was not committed in the submodule stays in the \
             workspace"
        ),
        LeftOutKind::Submodule {
            unread: Some(reason),
        } => format!(
            "submodule {path}: awman could not read which commit is checked out there ({reason}) \
             and kept the one that the index has for it; record another one with `git add {path}`. \
             awman did not look inside it for other work"
        ),
        LeftOutKind::UnmergedSubmodule { unread: None } => format!(
            "submodule {path} was in a merge conflict: awman did not look inside it and recorded \
             the commit that is checked out there; record another one with `git add {path}`"
        ),
        LeftOutKind::UnmergedSubmodule {
            unread: Some(reason),
        } => format!(
            "submodule {path} was in a merge conflict: awman could not read which commit is \
             checked out there ({reason}) and kept the commit that this side of the merge has for \
             it, or the other side's if there is none; record another one with `git add {path}`"
        ),
        LeftOutKind::UnmergedSubmoduleGone => format!(
            "submodule {path} was in a merge conflict and its directory is missing: awman recorded \
             it as removed; to keep it, record its commit with `git update-index --add --cacheinfo \
             160000,<commit>,{path}`"
        ),
        LeftOutKind::NestedRepository | LeftOutKind::RepositoryInsteadOfFile => format!(
            "{path} is a Git repository of its own; awman did not look inside it, and nothing of \
             it is in this commit; it stays in the workspace"
        ),
        LeftOutKind::FilesWithoutSubmodule => format!(
            "{path} is recorded as a submodule, but it has files and is no Git repository; these \
             files are not in this commit and stay in the workspace"
        ),
        LeftOutKind::OutsideSparse => format!(
            "{path} is outside the sparse checkout; it is not in this commit and stays in the \
             workspace"
        ),
    }
}

fn ensure_no_links(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(io)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(io)? {
            ensure_no_links(&entry.map_err(io)?.path())?;
        }
    } else if !meta.is_file() {
        return Err(EngineError::Git(format!(
            "unsafe Git metadata: {}",
            path.display()
        )));
    }
    Ok(())
}

// Object files are immutable and normally mode 0444. Do not overwrite objects
// already in the clone when returning the newly created commit's objects.
fn copy_new_objects(source: &Path, dest: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(source).map_err(io)?;
    if meta.is_dir() {
        fs::create_dir_all(dest).map_err(io)?;
        for entry in fs::read_dir(source).map_err(io)? {
            let entry = entry.map_err(io)?;
            copy_new_objects(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else if !dest.try_exists().map_err(io)? {
        copy_regular(source, dest)?;
    }
    Ok(())
}

/// File-backed capture avoids hanging on descendant-held stdout/stderr pipes.
fn bounded_output_guarded(
    command: &mut Command,
    timeout: std::time::Duration,
    guard: Option<&LeaseGitGuard>,
) -> Result<Output> {
    if let Some(guard) = guard {
        guard.check()?;
    }
    use std::io::{Read, Seek};
    let mut stdout = tempfile::tempfile().map_err(io)?;
    let mut stderr = tempfile::tempfile().map_err(io)?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().map_err(io)?)
        .stderr(stderr.try_clone().map_err(io)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(io)?;
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io)? {
            break status;
        }
        if start.elapsed() >= timeout || guard.is_some_and(|guard| guard.check().is_err()) {
            #[cfg(unix)]
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = child.kill();
            let _ = child.wait();
            if let Some(guard) = guard {
                guard.check()?;
            }
            return Err(EngineError::Git(
                "host push-back Git operation timed out".into(),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout
        .rewind()
        .and_then(|_| stdout.read_to_end(&mut out))
        .map_err(io)?;
    stderr
        .rewind()
        .and_then(|_| stderr.read_to_end(&mut err))
        .map_err(io)?;
    Ok(Output {
        status,
        stdout: out,
        stderr: err,
    })
}

// Unit tier: the lease guard decision. Every behaviour that runs `git`
// (isolation, leftovers, push, cancellation of a stalled push) is in
// `tests/component/engine/git.rs`.
