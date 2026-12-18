//! Decision flow for retained chat and exec-prompt worktrees.
//!
//! Discovery and materialization run on blocking workers, separated by review. Selection itself never
//! removes a worktree or branch, including when refresh fails, and a Default
//! session's worktree is retained whatever happens to its launch. A named
//! project's preparation returns a [`PrelaunchWorktreeGuard`]: if the launch
//! fails or is cancelled before a container owns the checkouts, it removes
//! only the clean, unused worktrees this invocation created and names the rest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::checkout_naming::{
    allocate_checkouts_tracked, review_checkout_names, AllocationMode, CheckoutNameInputs,
    CheckoutNamePlan, CheckoutStarts, ExplicitBranch, NamingDraft,
};
use super::workflow_prerequisites::NamingReviewFrontend;
use super::worktree_lifecycle::{adopt_existing_worktree, PrimaryWorktree, ProjectWorktreePlan};
use crate::command::dispatch::catalogue::SessionWorktreeTarget;
use crate::command::error::CommandError;
use crate::command::project::worktree_guard::{CreatedWorktree, PrelaunchWorktreeGuard};
use crate::data::checkout_allocation::{AllocationOwner, AllocationOwnerKind};
use crate::data::checkout_paths::{NamingPolicy, NamingPurpose, WorktreePaths};
use crate::data::fs::remote_slug::RemoteSlug;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::naming_review::{NamingFieldOrigin, NamingRowId};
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

fn discover(
    target: &SessionWorktreeTarget,
    invoker: &Session,
    git: &GitEngine,
    client: &PullRequestClient,
    sink: &mut dyn UserMessageSink,
) -> Result<PrimaryPlan, CommandError> {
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
        policy: invoker
            .effective_config()
            .worktree_naming_policy()
            .map_err(|e| CommandError::Other(e.to_string()))?,
        invoker,
        root: &root,
        git,
        sink,
    };
    match target {
        SessionWorktreeTarget::Existing(value) => {
            resolver
                .resolve_existing(value)
                .map(|worktree| PrimaryPlan::Reuse {
                    worktree,
                    remote: None,
                })
        }
        SessionWorktreeTarget::Branch(branch) => {
            git.validate_branch_name(&root, branch)?;
            let remotes = git.remote_names(&root)?;
            let remote = remotes.iter().find(|name| name.as_str() == "origin");
            if remote.is_none() {
                resolver.warn("No origin remote; treating the branch as absent from the remote.");
            }
            resolver.resolve_branch(branch, remote.map(String::as_str), true)
        }
        SessionWorktreeTarget::PullRequest(value) => resolver.resolve_pull_request(value, client),
    }
}

#[derive(Clone)]
enum PrimaryPlan {
    Reuse {
        worktree: SessionWorktree,
        remote: Option<String>,
    },
    Allocate {
        names: Box<CheckoutNamePlan>,
        source: Source,
    },
}

#[derive(Clone)]
enum Source {
    Branch {
        remote: Option<String>,
        base: String,
    },
    PullRequest {
        remote: String,
        number: u32,
    },
}

/// Shared repository context keeps the branch and PR paths on the same policy.
struct Resolver<'a> {
    policy: NamingPolicy,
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

    fn warn_kept_local(&mut self, outcome: FetchLocalOutcome, branch: &str) {
        if let FetchLocalOutcome::KeptLocal { detail } = outcome {
            self.warn(format!(
                "Keeping local commits on '{branch}'; the remote cannot fast-forward it: {detail}"
            ));
        }
    }

    fn inputs(&self, purpose: NamingPurpose, owner: AllocationOwnerKind) -> CheckoutNameInputs {
        let mut inputs =
            CheckoutNameInputs::workflow(None, Path::new("session"), self.policy.clone())
                .single_repository(self.root.to_path_buf());
        inputs.purpose = purpose;
        inputs.label = None;
        inputs.owner = AllocationOwner {
            kind: owner,
            project: self.invoker.project().map(|p| p.project_id.to_string()),
        };
        if let Some(project) = self.invoker.project() {
            let binding = project.primary.to_string();
            inputs.repositories[0].row = NamingRowId(binding.clone());
            inputs.repositories[0].binding = Some(binding);
        }
        inputs
    }

    fn materialize(
        &mut self,
        primary: &PrimaryPlan,
        mode: AllocationMode,
    ) -> Result<SessionWorktree, CommandError> {
        let (plan, source) = match primary {
            PrimaryPlan::Reuse { worktree, remote } => {
                self.owned_path(&worktree.path)?;
                if self.git.try_current_branch(&worktree.path)? != worktree.branch {
                    return Err(CommandError::Other(
                        "Selected worktree changed branch during review. Select it again.".into(),
                    ));
                }
                self.announce_reuse(worktree)?;
                if let (Some(remote), Some(branch)) = (remote, &worktree.branch) {
                    let commit = self.git.fetch_branch_tracking(self.root, remote, branch)?;
                    self.refresh(worktree, &commit)?;
                }
                return Ok(worktree.clone());
            }
            PrimaryPlan::Allocate { names, source } => (names, source),
        };
        let branch = &plan.rows[0].branch.value;
        let local = plan
            .inputs
            .explicit_primary_branch
            .as_ref()
            .is_some_and(|b| b.exists_locally);
        let start = match source {
            Source::Branch {
                remote: Some(remote),
                ..
            } => {
                let commit = self.git.fetch_branch_tracking(self.root, remote, branch)?;
                if local {
                    let outcome = self.git.fetch_local_branch_ff(
                        self.root,
                        remote,
                        &format!("refs/heads/{branch}"),
                        branch,
                    )?;
                    self.warn_kept_local(outcome, branch);
                }
                commit
            }
            Source::Branch { base, .. } => base.clone(),
            Source::PullRequest { remote, number } => self
                .git
                .fetch_pull_request_head(self.root, remote, *number)?,
        };
        let row_id = plan.rows[0].repository.row.clone();
        let records = allocate_checkouts_tracked(
            self.git,
            self.invoker.env(),
            plan.accept()?,
            &CheckoutStarts(vec![(row_id, start.clone())]),
            mode,
            self.sink,
        )
        .map_err(|failure| failure.into_error_for(mode, plan))?;
        let receipt = records.into_iter().next().expect("one repository");
        let a = receipt.allocation;
        let mut worktree = self.result(a.worktree_path, Some(a.branch));
        worktree.created = receipt.created;
        if worktree.created.is_none() {
            self.announce_reuse(&worktree)?;
        }
        match source {
            Source::Branch {
                remote: Some(remote),
                ..
            } if !local => {
                self.git
                    .configure_branch_tracking(self.root, branch, remote)?;
            }
            Source::PullRequest { number, .. } => {
                let actual = worktree.branch.as_deref().expect("allocated branch");
                self.warn(format!("PR #{number} uses local branch '{actual}' without an upstream. Pushing to origin will not update a fork PR; configure the fork remote explicitly."));
                // Reused worktree, or a recorded branch reattached in a new
                // one: either way the branch was not created at the fetched
                // head, so bring it forward (fast-forward only).
                if worktree
                    .created
                    .as_ref()
                    .is_none_or(|created| !created.branch_created)
                {
                    self.refresh(&worktree, &start)?;
                }
            }
            _ => {}
        }
        Ok(worktree)
    }

    fn resolve_branch(
        &mut self,
        branch: &str,
        remote: Option<&str>,
        allow_head_creation: bool,
    ) -> Result<PrimaryPlan, CommandError> {
        self.git.validate_branch_name(self.root, branch)?;
        let base = self.git.head_sha(self.invoker.git_root())?;
        let on_remote = match remote {
            Some(remote) => self.git.remote_branch_exists(self.root, remote, branch)?,
            None => false,
        };
        if !on_remote && !allow_head_creation {
            return Err(CommandError::Other(format!("PR head branch '{branch}' disappeared from the remote; retry to use the PR head ref.")));
        }
        let remote = remote.filter(|_| on_remote).map(str::to_owned);
        if let Some(worktree) = self.checked_out(branch)? {
            return Ok(PrimaryPlan::Reuse { worktree, remote });
        }
        let local = self.git.local_branch_exists(self.root, branch)?;
        let mut inputs = self.inputs(
            NamingPurpose::Session,
            AllocationOwnerKind::SessionBranch {
                branch: branch.into(),
            },
        );
        inputs.explicit_primary_branch = Some(ExplicitBranch {
            name: branch.into(),
            origin: if allow_head_creation {
                NamingFieldOrigin::Explicit
            } else {
                NamingFieldOrigin::PullRequestHead
            },
            exists_locally: local,
        });
        Ok(PrimaryPlan::Allocate {
            names: Box::new(CheckoutNamePlan::plan(
                self.git,
                self.invoker.env(),
                inputs,
            )?),
            source: Source::Branch { remote, base },
        })
    }

    fn resolve_pull_request(
        &mut self,
        value: &str,
        client: &PullRequestClient,
    ) -> Result<PrimaryPlan, CommandError> {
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
        if !info.is_cross_repository
            && self
                .git
                .remote_branch_exists(self.root, &remote, &info.head_ref_name)?
        {
            return self.resolve_branch(&info.head_ref_name, Some(&remote), false);
        }
        let inputs = self.inputs(
            NamingPurpose::PullRequest { number: pr.number },
            AllocationOwnerKind::PullRequest {
                remote: remote.clone(),
                number: pr.number,
            },
        );
        Ok(PrimaryPlan::Allocate {
            names: Box::new(CheckoutNamePlan::plan(
                self.git,
                self.invoker.env(),
                inputs,
            )?),
            source: Source::PullRequest {
                remote,
                number: pr.number,
            },
        })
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
                let path = self.git.worktree_path_by_name(self.root, &name)?;
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => path,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(self.missing_name(&name))
                    }
                    Err(e) => {
                        return Err(CommandError::Other(format!(
                            "Cannot inspect {}: {e}",
                            path.display()
                        )))
                    }
                }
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

pub(crate) enum PreparedSession {
    Default(SessionWorktree),
    Project(PreparedProjectWorktrees),
}

#[derive(Clone)]
pub(crate) struct SessionCheckoutPlan {
    primary: PrimaryPlan,
    project: Option<ProjectWorktreePlan>,
    draft: Option<NamingDraft>,
}

fn project_plan(
    target: &SessionWorktreeTarget,
    invoker: &Session,
    git: Arc<GitEngine>,
) -> Result<Option<ProjectWorktreePlan>, CommandError> {
    let Some(pin) = invoker.project() else {
        if invoker.project_membership().is_some() {
            return Err(CommandError::ProjectPlanMissing);
        }
        return Ok(None);
    };
    let run_id = uuid::Uuid::new_v4();
    let mut name = CheckoutNameInputs::workflow(
        None,
        Path::new("session"),
        invoker
            .effective_config()
            .worktree_naming_policy()
            .map_err(|e| CommandError::Other(e.to_string()))?,
    );
    name.purpose = NamingPurpose::Session;
    name.label = match &target {
        SessionWorktreeTarget::Branch(b) => Some(b.clone()),
        SessionWorktreeTarget::PullRequest(pr) => pr
            .rsplit(['/', '#'])
            .next()
            .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .map(|number| format!("pr {number}")),
        SessionWorktreeTarget::Existing(_) => None,
    };
    name.owner.kind = AllocationOwnerKind::SessionRun {
        run_id: run_id.to_string(),
    };
    ProjectWorktreePlan::new(
        git,
        pin,
        run_id,
        &name,
        crate::data::workspace::WorkspaceAccess::ReadWrite,
    )
    .map(Some)
}

impl SessionCheckoutPlan {
    pub async fn review(
        target: &SessionWorktreeTarget,
        invoker: &Session,
        git: Arc<GitEngine>,
        frontend: &mut dyn NamingReviewFrontend,
    ) -> Result<Self, CommandError> {
        let target = target.clone();
        let session = invoker.clone();
        let engine = git.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::task::spawn_blocking(move || {
            let mut sink = BlockingMessageSink(tx);
            let project = project_plan(&target, &session, engine.clone())?;
            let primary = discover(
                &target,
                &session,
                &engine,
                &PullRequestClient::default().with_env(session.env().clone()),
                &mut sink,
            )?;
            Ok::<_, CommandError>((primary, project))
        });
        while let Some(message) = rx.recv().await {
            frontend.write_message(message);
        }
        let (primary, project) = worker
            .await
            .map_err(|e| CommandError::Other(format!("worktree discovery failed: {e}")))??;
        let mut plan = Self {
            primary,
            project,
            draft: None,
        };
        if frontend.can_review_names() {
            if let Some(names) = plan.combined_names().filter(|n| n.review().editable) {
                plan.draft = Some(NamingDraft::new(names));
                plan.ask(&git, frontend)?;
            }
        }
        Ok(plan)
    }

    // The selected primary and the invocation-owned auxiliaries have distinct
    // owners. Combine their display rows only, never their allocation records.
    fn combined_names(&self) -> Option<CheckoutNamePlan> {
        let mut combined = self
            .project
            .as_ref()
            .and_then(ProjectWorktreePlan::naming_plan);
        match &self.primary {
            PrimaryPlan::Allocate { names, .. } => {
                let Some(project) = combined.as_mut() else {
                    return Some(*names.clone());
                };
                let label = project.rows[0].repository.label.clone();
                project.rows[0] = names.rows[0].clone();
                project.rows[0].repository.label = label;
                project.inputs.explicit_primary_branch =
                    names.inputs.explicit_primary_branch.clone();
            }
            PrimaryPlan::Reuse { worktree, .. } => {
                let project = combined.as_mut()?;
                let repo = project.rows.remove(0).repository;
                use crate::data::naming_review::{NamingField, NamingReviewRow};
                let fixed = |value: String| NamingField {
                    value,
                    origin: NamingFieldOrigin::Existing,
                    editable: false,
                    note: Some("selected worktree".into()),
                    warning: None,
                    error: None,
                    suggestion: None,
                };
                project.selected_primary = Some(NamingReviewRow {
                    id: repo.row,
                    repository: repo.label,
                    is_primary: true,
                    branch: fixed(
                        worktree
                            .branch
                            .clone()
                            .unwrap_or_else(|| "detached HEAD".into()),
                    ),
                    worktree: fixed(
                        worktree
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into(),
                    ),
                    parent: worktree
                        .path
                        .parent()
                        .unwrap_or(Path::new(""))
                        .display()
                        .to_string(),
                    destination: worktree.path.display().to_string(),
                });
            }
        }
        combined
    }

    fn ask(
        &mut self,
        git: &GitEngine,
        frontend: &mut dyn NamingReviewFrontend,
    ) -> Result<(), CommandError> {
        let draft = self.draft.as_mut().expect("interactive draft");
        review_checkout_names(draft, git, frontend, "Start the session")?;
        if let PrimaryPlan::Allocate { names, .. } = &mut self.primary {
            names.rows[0] = draft.plan.rows[0].clone();
        }
        if let Some(project) = &mut self.project {
            let mut names = project.naming_plan().expect("writable project");
            for row in names.rows.iter_mut().filter(|r| !r.repository.is_primary) {
                *row = draft
                    .plan
                    .rows
                    .iter()
                    .find(|r| r.repository.row == row.repository.row)
                    .expect("pinned binding")
                    .clone();
            }
            project.apply_naming_plan(names)?;
            project.set_interactive_allocation();
        }
        Ok(())
    }

    pub async fn prepare(
        mut self,
        invoker: &Session,
        git: Arc<GitEngine>,
        frontend: &mut dyn NamingReviewFrontend,
    ) -> Result<PreparedSession, CommandError> {
        loop {
            let session = invoker.clone();
            let engine = git.clone();
            let attempt = self.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let worker = tokio::task::spawn_blocking(move || {
                attempt.create(&session, &engine, &mut BlockingMessageSink(tx))
            });
            while let Some(message) = rx.recv().await {
                frontend.write_message(message);
            }
            let result = worker
                .await
                .map_err(|e| CommandError::Other(format!("worktree preparation failed: {e}")))?;
            match (result, self.draft.as_mut()) {
                (
                    Err(CommandError::CheckoutNameConflict {
                        row,
                        field,
                        conflict,
                        ..
                    }),
                    Some(draft),
                ) => {
                    let review = draft.plan.review();
                    if !review.rows.iter().any(|r| {
                        r.id == row
                            && match field {
                                crate::data::naming_review::NamingFieldKind::Branch => {
                                    r.branch.editable
                                }
                                crate::data::naming_review::NamingFieldKind::Worktree => {
                                    r.worktree.editable
                                }
                            }
                    }) {
                        return Err(CommandError::Other(format!(
                            "{conflict}. Select the branch again."
                        )));
                    }
                    draft.conflict(&git, &row, field, *conflict)?;
                    self.ask(&git, frontend)?;
                }
                (result, _) => return result,
            }
        }
    }

    fn create(
        self,
        invoker: &Session,
        git: &GitEngine,
        sink: &mut BlockingMessageSink,
    ) -> Result<PreparedSession, CommandError> {
        let set = self.project.map(ProjectWorktreePlan::lease).transpose()?;
        let root = match &self.primary {
            PrimaryPlan::Reuse { worktree, .. } => &worktree.invoker_root,
            PrimaryPlan::Allocate { names, .. } => &names.rows[0].repository.root,
        };
        let mode = if self.draft.is_some() {
            AllocationMode::Interactive
        } else {
            AllocationMode::Unattended
        };
        let mut resolver = Resolver {
            policy: invoker
                .effective_config()
                .worktree_naming_policy()
                .map_err(|e| CommandError::Other(e.to_string()))?,
            invoker,
            root,
            git,
            sink,
        };
        let primary = resolver.materialize(&self.primary, mode)?;
        let Some(mut set) = set else {
            return Ok(PreparedSession::Default(primary));
        };
        let pin = invoker.project().ok_or(CommandError::ProjectPlanMissing)?;
        let (mut checkouts, guard) = set.after_primary_guarded(
            PrimaryWorktree {
                path: primary.path.clone(),
                reused: true,
                branch: primary.branch.clone(),
                created: primary.created.clone(),
                resumed: false,
            },
            sink,
        )?;
        if let Some(checkout) = checkouts.iter_mut().find(|c| c.binding == pin.primary) {
            checkout.branch = primary
                .branch
                .clone()
                .or_else(|| git.current_branch(&primary.path))
                .unwrap_or_else(|| "HEAD".into());
        }
        Ok(PreparedSession::Project(PreparedProjectWorktrees {
            checkouts,
            guard,
        }))
    }
}
impl crate::engine::git::GitFrontend for BlockingMessageSink {}
