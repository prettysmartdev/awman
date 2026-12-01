//! Decision flow for retained chat and exec-prompt worktrees.
//!
//! All git/GitHub operations run in one blocking worker. Selection itself never
//! removes a worktree or branch, including when refresh fails, and a Default
//! session's worktree is retained whatever happens to its launch. A named
//! project's preparation returns a [`PrelaunchWorktreeGuard`]: if the launch
//! fails or is cancelled before a container owns the checkouts, it removes
//! only the clean, unused worktrees this invocation created and names the rest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::worktree_lifecycle::{add_unadopted_worktree, adopt_existing_worktree, PrimaryWorktree};
use crate::command::commands::launch_policy::{AgentPolicyRequest, LaunchPolicy, ModeRequest};
use crate::command::dispatch::catalogue::SessionWorktreeTarget;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::project::worktree_guard::{CreatedWorktree, PrelaunchWorktreeGuard};
use crate::data::checkout_paths::{
    branch_worktree_dir_name, pull_request_worktree_dir_name, WorktreePaths,
};
use crate::data::fs::remote_slug::RemoteSlug;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::engine::git::pull_request::{
    match_pull_request_remote, parse_pull_request_input, PullRequestClient, PullRequestState,
};
use crate::engine::git::{FetchLocalOutcome, GitEngine, WorktreeEntry, WorktreeUpdate};

#[derive(Debug, Clone)]
pub(crate) struct SessionWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    /// The first worktree-list entry, which owns paths and image identity.
    pub invoker_root: PathBuf,
    /// What this resolution added; `None` when it reused a worktree.
    pub created: Option<CreatedWorktree>,
}

impl SessionWorktree {
    /// Revalidate immediately before building launch options. Ownership checks
    /// invoke host git, so this bridge also stays off the async runtime.
    pub(crate) async fn git_directory_overlay(
        &self,
        git: Arc<GitEngine>,
    ) -> Result<Option<crate::engine::overlay::DirectorySpec>, CommandError> {
        let root = self.invoker_root.clone();
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            super::worktree_overlay::worktree_git_overlay(&git, &root, &path).map(|overlay| {
                overlay.map(|overlay| crate::engine::overlay::DirectorySpec {
                    host: overlay.host_path.display().to_string(),
                    container: overlay.container_path.display().to_string(),
                    permission: overlay.permission,
                })
            })
        })
        .await
        .map_err(|e| CommandError::Other(format!("worktree mount validation failed: {e}")))?
        .map_err(CommandError::from)
    }
}

pub(crate) async fn resolve_session_worktree(
    target: &SessionWorktreeTarget,
    invoker: &Session,
    git: Arc<GitEngine>,
    sink: &mut dyn UserMessageSink,
) -> Result<SessionWorktree, CommandError> {
    resolve_session_worktree_with_client(target, invoker, git, PullRequestClient::default(), sink)
        .await
}

pub(crate) async fn resolve_session_worktree_with_client(
    target: &SessionWorktreeTarget,
    invoker: &Session,
    git: Arc<GitEngine>,
    client: PullRequestClient,
    sink: &mut dyn UserMessageSink,
) -> Result<SessionWorktree, CommandError> {
    let target = target.clone();
    let invoker = invoker.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let worker = tokio::task::spawn_blocking(move || {
        let mut sink = BlockingMessageSink(tx);
        resolve_blocking(&target, &invoker, &git, &client, &mut sink)
    });
    while let Some(message) = rx.recv().await {
        sink.write_message(message);
    }
    worker
        .await
        .map_err(|e| CommandError::Other(format!("worktree resolution failed: {e}")))?
}

struct BlockingMessageSink(tokio::sync::mpsc::UnboundedSender<UserMessage>);

impl UserMessageSink for BlockingMessageSink {
    fn write_message(&mut self, message: UserMessage) {
        let _ = self.0.send(message);
    }
    fn replay_queued(&mut self) {}
}

fn message(sink: &mut dyn UserMessageSink, level: MessageLevel, text: impl Into<String>) {
    sink.write_message(UserMessage {
        level,
        text: text.into(),
    });
}

pub(crate) fn report_kept_session_worktree(
    worktree: &SessionWorktree,
    sink: &mut dyn UserMessageSink,
) {
    message(
        sink,
        MessageLevel::Info,
        format!(
            "Worktree kept at {} ({}).",
            worktree.path.display(),
            worktree.branch.as_deref().unwrap_or("detached HEAD")
        ),
    );
}

fn resolve_blocking(
    target: &SessionWorktreeTarget,
    invoker: &Session,
    git: &GitEngine,
    client: &PullRequestClient,
    sink: &mut dyn UserMessageSink,
) -> Result<SessionWorktree, CommandError> {
    if !invoker.is_git_repo() {
        return Err(CommandError::Other(
            "session worktrees require a Git repository".into(),
        ));
    }
    git.ensure_committed_worktree(invoker.git_root())?;
    let paths = git.list_worktrees(invoker.git_root())?;
    let root = paths
        .first()
        .ok_or_else(|| CommandError::Other("Git listed no main checkout".into()))?;
    let root = canonicalize(root)?;
    git.ensure_committed_worktree(&root)?;
    let mut resolver = Resolver {
        invoker,
        root: &root,
        git,
        sink,
    };
    match target {
        SessionWorktreeTarget::Existing(value) => resolver.resolve_existing(value),
        SessionWorktreeTarget::Branch(branch) => {
            git.validate_branch_name(&root, branch)?;
            let remotes = git.remote_names(&root)?;
            let remote = remotes.iter().find(|name| name.as_str() == "origin");
            if remote.is_none() {
                resolver.warn("No origin remote; treating the branch as absent from the remote.");
            }
            resolver.resolve_branch(
                branch,
                remote.map(String::as_str),
                &branch_worktree_dir_name(branch),
                true,
            )
        }
        SessionWorktreeTarget::PullRequest(value) => resolver.resolve_pull_request(value, client),
    }
}

/// How a reused worktree is brought up to date.
enum Refresh<'r> {
    /// No remote copy of the branch: nothing to fetch.
    Nothing,
    /// `refs/heads/<branch>` on this remote.
    Branch(&'r str),
    /// `refs/pull/<N>/head` on this remote.
    PullRequest(&'r str, u32),
}

/// Shared repository context keeps the branch and PR paths on the same policy.
struct Resolver<'a> {
    invoker: &'a Session,
    root: &'a Path,
    git: &'a GitEngine,
    sink: &'a mut dyn UserMessageSink,
}

impl Resolver<'_> {
    fn warn(&mut self, text: impl Into<String>) {
        message(self.sink, MessageLevel::Warning, text);
    }

    fn info(&mut self, text: impl Into<String>) {
        message(self.sink, MessageLevel::Info, text);
    }

    fn result(&self, path: PathBuf, branch: Option<String>) -> SessionWorktree {
        SessionWorktree {
            path,
            branch,
            invoker_root: self.root.to_path_buf(),
            created: None,
        }
    }

    /// Ownership precedes all target-state reads and mounts.
    fn owned_path(&self, path: &Path) -> Result<PathBuf, CommandError> {
        let path = canonicalize(path)?;
        self.git
            .validate_worktree_owner(self.root, &path)
            .map_err(|e| {
                CommandError::Other(format!(
                    "{} is not a linked worktree of this repository: {e}",
                    path.display()
                ))
            })?;
        // Read-only rev-parse checks also catch a broken/unborn target HEAD;
        // do not use status here, since --worktree must not refresh its index.
        self.git.ensure_committed_worktree(&path)?;
        Ok(path)
    }

    fn checked_out(&self, branch: &str) -> Result<Option<SessionWorktree>, CommandError> {
        let entries = self.git.list_worktree_entries(self.root)?;
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.branch.as_deref() == Some(branch))
        else {
            return Ok(None);
        };
        if entry.path == self.root
            || entry
                .path
                .canonicalize()
                .is_ok_and(|path| path == self.root)
        {
            return Err(CommandError::Other(format!(
                "Branch '{branch}' is checked out in the main checkout at {}. Switch that checkout to another branch or run without the worktree selector.",
                self.root.display()
            )));
        }
        if entry.prunable || !entry.path.exists() {
            return Err(CommandError::Other(format!(
                "Branch '{branch}' has a stale worktree registration at {}. Inspect it and run `git worktree prune` manually before retrying.",
                entry.path.display()
            )));
        }
        let path = self.owned_path(&entry.path)?;
        Ok(Some(self.result(path, Some(branch.to_string()))))
    }

    fn announce_reuse(&mut self, worktree: &SessionWorktree) -> Result<(), CommandError> {
        self.adopt(worktree)?;
        self.info(format!(
            "Reusing worktree {} ({}).",
            worktree.path.display(),
            worktree.branch.as_deref().unwrap_or("detached HEAD")
        ));
        Ok(())
    }

    /// A reused worktree may belong to a launch that is still preparing it;
    /// record the use so that launch never removes it as unused. Its cleanup
    /// may have finished just before, so the path must still be there.
    fn adopt(&mut self, worktree: &SessionWorktree) -> Result<(), CommandError> {
        adopt_existing_worktree(self.git, &worktree.path)?;
        if !worktree.path.exists() {
            return Err(CommandError::Other(format!(
                "Worktree {} was removed while this launch was selecting it; retry",
                worktree.path.display()
            )));
        }
        Ok(())
    }

    fn refresh(&mut self, worktree: &SessionWorktree, commit: &str) -> Result<(), CommandError> {
        let branch = worktree
            .branch
            .as_deref()
            .expect("branch flow has a branch");
        match self
            .git
            .fast_forward_worktree(&worktree.path, branch, commit)?
        {
            WorktreeUpdate::FastForwarded => {
                self.info(format!("Fast-forwarded '{branch}' to the fetched commit."))
            }
            WorktreeUpdate::Unchanged => {}
            WorktreeUpdate::Dirty => self.warn(format!(
                "Worktree {} has uncommitted changes; leaving it unchanged.",
                worktree.path.display()
            )),
            WorktreeUpdate::Ahead => self.warn(format!(
                "Local branch '{branch}' is ahead of the remote; keeping local commits."
            )),
            WorktreeUpdate::Diverged => self.warn(format!(
                "Local branch '{branch}' has diverged from the remote; keeping local commits."
            )),
        }
        Ok(())
    }

    /// Fetch whatever the reused worktree's branch follows and apply the
    /// clean/strictly-behind fast-forward rule.
    fn refresh_reused(
        &mut self,
        worktree: &SessionWorktree,
        how: &Refresh<'_>,
    ) -> Result<(), CommandError> {
        let branch = worktree
            .branch
            .as_deref()
            .expect("branch flow has a branch");
        let commit = match how {
            Refresh::Nothing => return Ok(()),
            Refresh::Branch(remote) => self.git.fetch_branch_tracking(self.root, remote, branch)?,
            Refresh::PullRequest(remote, number) => self
                .git
                .fetch_pull_request_head(self.root, remote, *number)?,
        };
        self.refresh(worktree, &commit)
    }

    /// A concurrent launch can win between our first lookup and our own path
    /// check or fetch. Look the branch up once more: a valid linked worktree
    /// is reused; otherwise the original error stands. Nothing is overwritten
    /// and no second add is attempted.
    fn reuse_after_collision(
        &mut self,
        branch: &str,
        error: CommandError,
        how: &Refresh<'_>,
    ) -> Result<SessionWorktree, CommandError> {
        match self.checked_out(branch)? {
            Some(worktree) => {
                self.announce_reuse(&worktree)?;
                self.refresh_reused(&worktree, how)?;
                Ok(worktree)
            }
            None => Err(error),
        }
    }

    fn warn_kept_local(&mut self, outcome: FetchLocalOutcome, branch: &str) {
        if let FetchLocalOutcome::KeptLocal { detail } = outcome {
            self.warn(format!(
                "Keeping local commits on '{branch}'; the remote cannot fast-forward it: {detail}"
            ));
        }
    }

    fn available_path(&self, name: &str) -> Result<PathBuf, CommandError> {
        let path = self.git.worktree_path_by_name(self.root, name)?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                let entries = self.git.list_worktree_entries(self.root)?;
                let branch = entries
                    .iter()
                    .find(|entry| entry.path == path)
                    .and_then(|entry| entry.branch.as_deref());
                Err(CommandError::Other(format!(
                    "Worktree path {} is already occupied{}; it will not be overwritten.",
                    path.display(),
                    branch
                        .map(|b| format!(" by branch '{b}'"))
                        .unwrap_or_default()
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
            Err(e) => Err(CommandError::Other(format!(
                "Cannot inspect worktree path {}: {e}",
                path.display()
            ))),
        }
    }

    /// Only a failed add is retried, with one fresh registration lookup. No
    /// cleanup or additional add is attempted: a concurrent launch may own it.
    fn finish_add(
        &mut self,
        path: &Path,
        branch: &str,
        branch_created: bool,
        added: Result<(), crate::engine::error::EngineError>,
    ) -> Result<(SessionWorktree, bool), CommandError> {
        if let Err(error) = added {
            if let Some(worktree) = self.checked_out(branch)? {
                // A failed checkout/config write can leave our own partially
                // prepared registration behind. Only collision errors prove
                // the other-launcher case; do not hide an unrelated failure.
                if concurrent_add_failure(&error) {
                    self.announce_reuse(&worktree)?;
                    return Ok((worktree, true));
                }
            }
            return Err(CommandError::Other(format!(
                "Could not add worktree at {}: {error}. If Git reports a stale registration, inspect it and run `git worktree prune` manually.", path.display()
            )));
        }
        let path = self.owned_path(path)?;
        let entries = self.git.list_worktree_entries(self.root)?;
        if !entries.iter().any(|entry| {
            entry.branch.as_deref() == Some(branch)
                && entry.path.canonicalize().is_ok_and(|p| p == path)
        }) {
            return Err(CommandError::Other(format!(
                "Worktree {} is not registered on branch '{branch}'",
                path.display()
            )));
        }
        let mut worktree = self.result(path, Some(branch.to_string()));
        worktree.created = Some(CreatedWorktree {
            branch: branch.to_string(),
            commit: self.git.head_sha(&worktree.path).ok(),
            branch_created,
        });
        Ok((worktree, false))
    }

    fn resolve_branch(
        &mut self,
        branch: &str,
        remote: Option<&str>,
        directory_name: &str,
        allow_head_creation: bool,
    ) -> Result<SessionWorktree, CommandError> {
        self.git.validate_branch_name(self.root, branch)?;
        let base = self.git.head_sha(self.invoker.git_root())?;
        let on_remote = match remote {
            Some(remote) => self.git.remote_branch_exists(self.root, remote, branch)?,
            None => false,
        };
        if !on_remote && !allow_head_creation {
            return Err(CommandError::Other(format!("PR head branch '{branch}' disappeared from the remote; retry to use the PR head ref.")));
        }
        let how = match remote {
            Some(remote) if on_remote => Refresh::Branch(remote),
            _ => Refresh::Nothing,
        };
        if let Some(worktree) = self.checked_out(branch)? {
            self.announce_reuse(&worktree)?;
            self.refresh_reused(&worktree, &how)?;
            return Ok(worktree);
        };
        let path = match self.available_path(directory_name) {
            Ok(path) => path,
            Err(error) => return self.reuse_after_collision(branch, error, &how),
        };
        let local = self.git.local_branch_exists(self.root, branch)?;
        let added = match (on_remote, local) {
            (true, false) => {
                let remote = remote.expect("remote exists");
                self.git.fetch_branch_tracking(self.root, remote, branch)?;
                self.info(format!(
                    "Checking out '{branch}' tracking {remote}/{branch}."
                ));
                let git = self.git;
                add_unadopted_worktree(git, &path, || {
                    git.create_worktree_tracking(self.root, &path, branch, remote)
                })
            }
            (true, true) => {
                let outcome = match self.git.fetch_local_branch_ff(
                    self.root,
                    remote.expect("remote exists"),
                    &format!("refs/heads/{branch}"),
                    branch,
                ) {
                    Ok(outcome) => outcome,
                    Err(error) if concurrent_add_failure(&error) => {
                        return self.reuse_after_collision(branch, error.into(), &how)
                    }
                    Err(error) => return Err(error.into()),
                };
                self.warn_kept_local(outcome, branch);
                add_unadopted_worktree(self.git, &path, || {
                    self.git.add_worktree_existing(self.root, &path, branch)
                })
            }
            (false, true) => add_unadopted_worktree(self.git, &path, || {
                self.git.add_worktree_existing(self.root, &path, branch)
            }),
            (false, false) => {
                self.info(format!("Creating branch '{branch}' from invoking HEAD {base}. Uncommitted changes in the invoking checkout are not carried into the worktree."));
                add_unadopted_worktree(self.git, &path, || {
                    self.git
                        .create_worktree_from_commit(self.root, &path, branch, &base)
                })
            }
        };
        let (worktree, reused) = self.finish_add(&path, branch, !local, added)?;
        // A concurrent launcher may have checked out a different local tip.
        // Apply the same clean/strictly-behind rule as any other reuse.
        if reused {
            self.refresh_reused(&worktree, &how)?;
        }
        Ok(worktree)
    }

    fn resolve_pull_request(
        &mut self,
        value: &str,
        client: &PullRequestClient,
    ) -> Result<SessionWorktree, CommandError> {
        let origin = if value.trim().bytes().all(|c| c.is_ascii_digit()) && !value.trim().is_empty()
        {
            if self
                .git
                .remote_names(self.root)?
                .iter()
                .any(|r| r == "origin")
            {
                RemoteSlug::parse(&self.git.remote_url(self.root, "origin")?)
            } else {
                None
            }
        } else {
            None
        };
        let pr = parse_pull_request_input(value, origin.as_ref())?;
        let remote = match_pull_request_remote(self.git, self.root, &pr)?;
        let info = client.fetch(&pr, self.invoker.env().github_token(), self.sink)?;
        // Even a fork's unused head name must be validated before branching.
        self.git
            .validate_branch_name(self.root, &info.head_ref_name)?;
        match info.state {
            PullRequestState::Open => {}
            PullRequestState::Closed => self.warn(format!(
                "PR #{} is closed; continuing with its code.",
                pr.number
            )),
            PullRequestState::Merged => self.warn(format!(
                "PR #{} is merged; continuing with its code.",
                pr.number
            )),
        }
        let name = pull_request_worktree_dir_name(pr.number);
        if !info.is_cross_repository
            && self
                .git
                .remote_branch_exists(self.root, &remote, &info.head_ref_name)?
        {
            return self.resolve_branch(&info.head_ref_name, Some(&remote), &name, false);
        }
        let branch = crate::data::checkout_paths::pull_request_branch_name(pr.number);
        self.git.validate_branch_name(self.root, &branch)?;
        if info.is_cross_repository {
            self.warn(format!("Fork PR #{} uses local branch '{branch}' without tracking the fork branch. Pushing to origin will not update the PR; configure the fork's remote explicitly.", pr.number));
        } else {
            self.warn(format!("PR #{} head branch was deleted; using its pull ref on '{branch}' with no new upstream.", pr.number));
        }
        let how = Refresh::PullRequest(&remote, pr.number);
        if let Some(worktree) = self.checked_out(&branch)? {
            self.announce_reuse(&worktree)?;
            self.refresh_reused(&worktree, &how)?;
            return Ok(worktree);
        }
        let path = match self.available_path(&name) {
            Ok(path) => path,
            Err(error) => return self.reuse_after_collision(&branch, error, &how),
        };
        let local = self.git.local_branch_exists(self.root, &branch)?;
        let added = if local {
            let outcome = match self.git.fetch_local_branch_ff(
                self.root,
                &remote,
                &format!("refs/pull/{}/head", pr.number),
                &branch,
            ) {
                Ok(outcome) => outcome,
                Err(error) if concurrent_add_failure(&error) => {
                    return self.reuse_after_collision(&branch, error.into(), &how)
                }
                Err(error) => return Err(error.into()),
            };
            self.warn_kept_local(outcome, &branch);
            add_unadopted_worktree(self.git, &path, || {
                self.git.add_worktree_existing(self.root, &path, &branch)
            })
        } else {
            let commit = self
                .git
                .fetch_pull_request_head(self.root, &remote, pr.number)?;
            self.git
                .create_worktree_from_commit(self.root, &path, &branch, &commit)
        };
        let (worktree, reused) = self.finish_add(&path, &branch, !local, added)?;
        if reused {
            self.refresh_reused(&worktree, &how)?;
        }
        Ok(worktree)
    }

    fn resolve_existing(&mut self, value: &str) -> Result<SessionWorktree, CommandError> {
        let path = match parse_existing_worktree_input(value)? {
            ExistingWorktreeInput::Path(path) => {
                if path.is_absolute() {
                    path
                } else {
                    self.invoker.working_dir().join(path)
                }
            }
            ExistingWorktreeInput::Name(name) => {
                let mut found = None;
                for name in worktree_name_candidates(&name) {
                    let path = self.git.worktree_path_by_name(self.root, &name)?;
                    match std::fs::symlink_metadata(&path) {
                        Ok(_) => {
                            found = Some(path);
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(CommandError::Other(format!(
                                "Cannot inspect {}: {e}",
                                path.display()
                            )))
                        }
                    }
                }
                found.ok_or_else(|| self.missing_name(&name))?
            }
        };
        let path = self.owned_path(&path)?;
        let entries = self.git.list_worktree_entries(self.root)?;
        let entry = entries
            .iter()
            .find(|entry| !entry.prunable && entry.path.canonicalize().is_ok_and(|p| p == path))
            .ok_or_else(|| {
                CommandError::Other(format!(
                    "{} is not a registered linked worktree of this repository",
                    path.display()
                ))
            })?;
        if entry.branch.is_none() {
            self.warn(format!(
                "Worktree {} has a detached HEAD; launching without a branch.",
                path.display()
            ));
        }
        let worktree = self.result(path, entry.branch.clone());
        self.adopt(&worktree)?;
        Ok(worktree)
    }

    fn missing_name(&self, name: &str) -> CommandError {
        let detail = (|| -> Result<String, CommandError> {
            let paths = WorktreePaths::from_env(self.git.env())?;
            let directories = [paths.named(self.root, name)]
                .into_iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf))
                .collect::<Vec<_>>();
            let canonical_directories = directories
                .iter()
                .filter_map(|dir| dir.canonicalize().ok())
                .collect::<Vec<_>>();
            let available = self
                .git
                .list_worktree_entries(self.root)?
                .into_iter()
                .filter(|entry: &WorktreeEntry| {
                    !entry.prunable
                        && entry.path.parent().is_some_and(|parent| {
                            directories.iter().any(|dir| parent == dir)
                                || parent.canonicalize().is_ok_and(|canonical| {
                                    canonical_directories.contains(&canonical)
                                })
                        })
                })
                .filter(|entry| {
                    self.git
                        .validate_worktree_owner(self.root, &entry.path)
                        .is_ok()
                })
                .filter_map(|entry| {
                    entry
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect::<Vec<_>>();
            Ok(format!(
                "Searched {}. Available worktrees: {}.",
                directories
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                if available.is_empty() {
                    "none".into()
                } else {
                    available.join(", ")
                }
            ))
        })();
        CommandError::Other(format!(
            "No worktree named '{name}'. {}",
            detail.unwrap_or_else(|e| e.to_string())
        ))
    }
}

/// Errors that a concurrent launch of the same branch produces: our add or
/// fetch lost a race to a worktree that now exists.
pub(crate) fn concurrent_add_failure(error: &crate::engine::error::EngineError) -> bool {
    let crate::engine::error::EngineError::Git(detail) = error else {
        return false;
    };
    detail.contains("already exists")
        || detail.contains("already checked out")
        || detail.contains("already used by worktree")
        // `git fetch` into a branch that another launch just checked out.
        || detail.contains("checked out at")
}

fn canonicalize(path: &Path) -> Result<PathBuf, CommandError> {
    path.canonicalize().map_err(|e| {
        CommandError::Other(format!(
            "Cannot resolve worktree path {}: {e}",
            path.display()
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExistingWorktreeInput {
    Name(String),
    Path(PathBuf),
}

pub(crate) fn parse_existing_worktree_input(
    value: &str,
) -> Result<ExistingWorktreeInput, CommandError> {
    if value.trim().is_empty() || value == ".." || value.chars().any(char::is_control) {
        return Err(CommandError::Other(format!(
            "Invalid worktree name or path '{value}'"
        )));
    }
    if value.contains('\\') && std::path::MAIN_SEPARATOR != '\\' {
        return Err(CommandError::Other(
            "Backslash worktree paths are unsupported on this platform; use '/' as the separator"
                .into(),
        ));
    }
    if Path::new(value).is_absolute() || value.contains(['/', '\\']) || value.starts_with('.') {
        Ok(ExistingWorktreeInput::Path(PathBuf::from(value)))
    } else {
        Ok(ExistingWorktreeInput::Name(value.to_string()))
    }
}

pub(crate) fn worktree_name_candidates(name: &str) -> Vec<String> {
    let mut candidates = vec![name.to_string()];
    if !name.is_empty() && name.bytes().all(|c| c.is_ascii_digit()) && name.len() < 4 {
        candidates.push(crate::data::checkout_paths::work_item_dir_name(
            name.parse().expect("at most three ASCII digits"),
        ));
    }
    candidates
}

/// Relative overlay host paths (from the invoking checkout's config or the
/// command line) mean "relative to where the command ran". The re-rooted
/// session's working directory is the worktree, whose contents a branch or PR
/// controls, so anchor them to the invoking directory before re-rooting.
pub(crate) fn anchor_relative_overlays(
    directories: &mut [crate::engine::overlay::DirectorySpec],
    invoker_dir: &Path,
) -> Result<(), CommandError> {
    use crate::data::fs::overlay_paths::OverlayPathResolver;
    for spec in directories {
        let absolute = OverlayPathResolver::make_absolute_with_cwd(&spec.host, invoker_dir);
        spec.host = absolute
            .to_str()
            .ok_or_else(|| {
                CommandError::Other(format!(
                    "overlay host path {} is not valid UTF-8",
                    absolute.display()
                ))
            })?
            .to_string();
    }
    Ok(())
}

/// What a named-project session prepared before its launch.
#[derive(Debug)]
pub struct PreparedProjectWorktrees {
    pub checkouts: Vec<crate::data::project::RepoCheckout>,
    /// Hold until a container owns the checkouts; see
    /// [`PrelaunchWorktreeGuard`].
    pub guard: PrelaunchWorktreeGuard,
}

/// Isolate every writable binding of a named-project session (WI 0045 §22.7).
///
/// The primary binding resolves `target` exactly like a Default session
/// (`--branch`/`--pr`/`--worktree`); a launched session retains that worktree
/// as today. Every secondary Git binding gets a fresh worktree with an
/// invocation-owned name derived from `run_id`, so two sessions never share a
/// writable secondary checkout. A plain-directory binding cannot be isolated
/// and is refused before anything is created.
///
/// If a secondary fails, or the returned guard is dropped or cleaned up before
/// a container starts, only the worktrees this call added that are still clean
/// and unused (the primary included) are removed; the rest are named.
pub async fn prepare_project_session_worktrees(
    target: &SessionWorktreeTarget,
    session: &Session,
    git: Arc<GitEngine>,
    run_id: uuid::Uuid,
    sink: &mut dyn UserMessageSink,
) -> Result<PreparedProjectWorktrees, CommandError> {
    let pin = session
        .project()
        .cloned()
        .ok_or(CommandError::ProjectPlanMissing)?;
    if let Some(plain) = pin.bindings.iter().find(|b| !b.is_git) {
        return Err(CommandError::ProjectWorktreePlainDirectory {
            slug: plain.slug.to_string(),
        });
    }
    let target = target.clone();
    let invoker = session.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // One worker: if this future is dropped, the result it returns is dropped
    // with its guard, which cleans up.
    let worker = tokio::task::spawn_blocking(move || {
        let mut sink = BlockingMessageSink(tx);
        let name = super::worktree_lifecycle::WorktreeName::Workflow(format!(
            "session-{}",
            &run_id.simple().to_string()[..12]
        ));
        let mut set = super::worktree_lifecycle::ProjectWorktreeSet::plan(
            Arc::clone(&git),
            &pin,
            run_id,
            &name,
            crate::data::workspace::WorkspaceAccess::ReadWrite,
        )?;
        let primary = resolve_blocking(
            &target,
            &invoker,
            &git,
            &PullRequestClient::default(),
            &mut sink,
        )?;
        let (mut checkouts, guard) = set.after_primary_guarded(
            PrimaryWorktree {
                path: primary.path.clone(),
                reused: true,
                branch: primary.branch.clone(),
                created: primary.created.clone(),
                resumed: false,
            },
            &mut sink,
        )?;
        if let Some(checkout) = checkouts.iter_mut().find(|c| c.binding == pin.primary) {
            checkout.branch = primary
                .branch
                .clone()
                .or_else(|| git.current_branch(&primary.path))
                .unwrap_or_default();
        }
        Ok::<_, CommandError>(PreparedProjectWorktrees { checkouts, guard })
    });
    while let Some(message) = rx.recv().await {
        sink.write_message(message);
    }
    worker
        .await
        .map_err(|e| CommandError::Other(format!("project worktree preparation failed: {e}")))?
}

/// The launch inputs [`preflight_project_session`] checks.
pub(crate) struct ProjectSessionLaunch<'a> {
    pub agent: &'a crate::data::session::AgentName,
    pub agent_flag: &'a Option<String>,
    pub model_flag: &'a Option<String>,
    pub launch_mode: Option<crate::data::config::LaunchMode>,
    pub plan: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    pub requested_access: crate::data::workspace::WorkspaceAccess,
    pub allow_docker: bool,
    pub non_interactive: bool,
    pub overlays: &'a [String],
    /// With `--automation`: the command path and its refusal of an ACP route.
    pub automation: Option<(&'a [&'a str], &'a str)>,
}

/// Refuse a named-project launch for anything that is knowable without a
/// checkout (agent route and policy, configuration, runtime capability, project
/// layout and agent definition), before any worktree is allocated. The command
/// resolves each of these again for the launch itself; nothing is written,
/// asked or prepared here.
pub(crate) fn preflight_project_session(
    engines: &Engines,
    session: &Session,
    launch: ProjectSessionLaunch<'_>,
) -> Result<(), CommandError> {
    use super::chat::project_launch::access_for;
    use super::launch_policy::LaunchModeDecision;
    let policy = LaunchPolicy::for_session(session);
    let decision = policy.single_agent_launch_mode(
        launch.agent,
        launch.agent_flag,
        launch.model_flag,
        launch.launch_mode,
    )?;
    let resolved = policy.resolve_agent_policy(
        AgentPolicyRequest {
            agent: launch.agent,
            plan: launch.plan,
            yolo: launch.yolo,
            auto: launch.auto,
            requested_access: launch.requested_access,
            launch: decision,
            allow_docker: launch.allow_docker,
            non_interactive: launch.non_interactive,
            model_requested: launch.model_flag.is_some(),
        },
        &engines.agent_engine,
    )?;
    let access = access_for(session, launch.plan, resolved.policy.workspace_access);
    super::workspace_access::preflight_workspace_access(
        access,
        launch.allow_docker,
        engines.runtime.as_ref(),
    )?;
    let engine = super::workspace_access::agent_engine_for(access, &engines.agent_engine);
    let collected = session.effective_config().collected_overlays(
        LaunchPolicy::parse_overlay_flags(launch.overlays)?,
        None,
        None,
    )?;
    policy.require_context_scopes(&collected.context_overlays)?;
    let mode = if decision == LaunchModeDecision::Acp {
        crate::data::config::LaunchMode::Acp
    } else {
        crate::data::config::LaunchMode::Stdio
    };
    if let Some(plan) = crate::command::project::launch_plan::resolve_launch_plan(
        session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        crate::command::project::launch_plan::LaunchPlanRequest {
            access,
            agent: Some(launch.agent),
            other_guest_paths: collected
                .directories
                .iter()
                .map(|d| PathBuf::from(&d.container))
                .collect(),
            checkouts: &[],
        },
    )? {
        crate::command::project::launch_plan::preflight_project_agent(
            &plan,
            &engine,
            session,
            launch.agent,
            mode,
        )?;
    }
    let definition = engine.resolve_definition(session, launch.agent)?;
    if let Some((command, acp_refusal)) = launch.automation {
        crate::command::automation::launch::require_adapter(command, &definition)?;
        if decision == LaunchModeDecision::Acp {
            return Err(CommandError::NativeCapabilityUnavailable(
                acp_refusal.into(),
            ));
        }
    }
    Ok(())
}

impl crate::engine::git::GitFrontend for BlockingMessageSink {}
