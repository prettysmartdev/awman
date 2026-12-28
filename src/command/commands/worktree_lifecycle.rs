//! `WorktreeLifecycle` — pre/post worktree helper for commands that run an
//! agent inside an isolated git worktree.
//!
//! Architecturally, all worktree lifecycle logic is a command-layer concern,
//! not a `WorkflowEngine` concern. `WorkflowEngine` is handed a working
//! directory and runs steps in it; it does not know whether that directory
//! is a worktree or the main checkout.

use crate::data::project::ProjectErrorCode;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::command::error::CommandError;
use crate::command::project::worktree_guard::{CreatedWorktree, PrelaunchWorktreeGuard};
use crate::data::config::worktree::{OnDirtyMergeTarget, OnMergeFailure};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::merge_fix_prompt::has_conflict_markers;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::worktree_guard::{
    PrelaunchWorktree, WorktreeAdoptions, WorktreeCleanupResult, WorktreeOrigin,
    WorktreeRetainReason,
};
use crate::engine::error::{EngineError, MergeFailedDetail};
use crate::engine::git::{
    squash_commit_message, GitEngine, GitFrontend, StagedAs, TeardownMode, UnmergedSides,
};

mod recreate;
use recreate::RecreateCheckout;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreWorktreeDecision {
    Commit { message: String },
    UseLastCommit,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingWorktreeDecision {
    /// Keep the worktree and its branch as they are and run in it.
    Resume,
    /// Remove the worktree, force-delete its branch (and the branch's
    /// commits), then create a fresh worktree from the current HEAD.
    Recreate,
    /// Stop with [`CommandError::WorktreeExists`]; nothing is changed.
    Fail,
}

/// How [`WorktreeLifecycle::prepare_with_existing`] settles the
/// existing-worktree question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingWorktreeChoice {
    /// No flag, no accepted resume: `ask_existing_worktree` decides.
    Ask,
    /// `--on-existing-worktree resume|recreate|fail`: wins on every host.
    Explicit(ExistingWorktreeDecision),
    /// The caller already accepted a workflow/dynamic resume for this worktree.
    /// `existing_worktree_after_resume` decides: interactive hosts answer
    /// `Resume` (not asked twice); headless hosts answer their profile
    /// (API `Fail`, squad and piped CLI `Resume`).
    ResumeAccepted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostWorkflowWorktreeAction {
    Merge,
    Discard,
    Keep,
}

/// How the worktree branch should be integrated once the user picks the
/// Merge action in the post-workflow dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeMergeMode {
    /// As plain `git merge` — preserves the branch's individual commits.
    Merge,
    /// As `git merge --squash` followed by a single commit.
    Squash,
    /// Leave the branch (and worktree) alone.
    LeaveBranch,
}

/// What to do with uncommitted changes in the merge target (the parent
/// checkout) before a worktree branch is merged into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyMergeTargetDecision {
    /// Commit everything with this message, then merge.
    Commit { message: String },
    /// `git stash push --include-untracked`, then merge. Never popped.
    Stash,
    /// Do not merge; keep the worktree and branch.
    Abort,
}

/// Flag/config-resolved answers for the merge-back questions. `None` (or
/// `Ask`) consults the frontend, which answers from its headless profile when
/// nobody is attached. Resolved in the command layer: flag > repo > global.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FinalizePolicy {
    pub on_dirty_merge_target: Option<OnDirtyMergeTarget>,
    pub on_merge_failure: Option<OnMergeFailure>,
}

/// An answer to the uncommitted-files question asked before a worktree is
/// created (`command::prompts::pre_worktree_uncommitted`). `Commit` asks for
/// the commit message next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreWorktreeChoice {
    Commit,
    UseLastCommit,
    Abort,
}

impl PreWorktreeChoice {
    /// The decision, given the answer to the commit-message question
    /// (`None` when it was dismissed). Only a submitted message authorizes a
    /// commit; a dismissed one aborts.
    pub fn decide(self, message: Option<String>) -> PreWorktreeDecision {
        match (self, message) {
            (Self::Commit, Some(message)) => PreWorktreeDecision::Commit { message },
            (Self::UseLastCommit, _) => PreWorktreeDecision::UseLastCommit,
            (Self::Commit, None) | (Self::Abort, _) => PreWorktreeDecision::Abort,
        }
    }
}

/// An answer to the dirty-merge-target question
/// (`command::prompts::dirty_merge_target`). `Commit` asks for the commit
/// message next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyMergeTargetChoice {
    Commit,
    Stash,
    Abort,
}

impl DirtyMergeTargetChoice {
    /// The decision, given the answer to the commit-message question
    /// (`None` when it was dismissed). Only a submitted message authorizes a
    /// commit; a dismissed one aborts the merge.
    pub fn decide(self, message: Option<String>) -> DirtyMergeTargetDecision {
        match (self, message) {
            (Self::Commit, Some(message)) => DirtyMergeTargetDecision::Commit { message },
            (Self::Stash, _) => DirtyMergeTargetDecision::Stash,
            (Self::Commit, None) | (Self::Abort, _) => DirtyMergeTargetDecision::Abort,
        }
    }
}

/// Everything a frontend and the merge-fix prompt need about a failed
/// worktree merge-back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFailure {
    pub branch: String,
    pub target_branch: String,
    pub worktree_path: PathBuf,
    pub git_root: PathBuf,
    /// `true` for a squash merge, which commits with
    /// [`squash_commit_message`].
    pub squash: bool,
    /// The exact command that failed, as a user would type it.
    pub command: String,
    pub exit_code: i32,
    /// stdout then stderr of the failed command.
    pub output: String,
    /// `git diff --name-only --diff-filter=U` right after the failure.
    pub unmerged_paths: Vec<String>,
    /// Staged paths before repair; non-conflicting changes must survive it.
    pub staged_paths: Vec<String>,
    /// Squash completion is only automatic while this HEAD is unchanged.
    pub head_before_fix: String,
    /// The merge touched the index: `MERGE_HEAD` existed right after the
    /// failure, or the squash merge's changes were staged but not committed:
    /// its commit failed, or it has a conflict without an unmerged path.
    pub merge_in_progress: bool,
    /// Unmerged paths without conflict markers (binary, deleted by one side),
    /// each with the index entries that the two sides have for it.
    pub unmarked: BTreeMap<String, UnmergedSides>,
}

/// Lines of the failed command's output the dialog shows.
pub const MERGE_FIX_PROMPT_OUTPUT_LINES: usize = 12;

impl MergeFailure {
    /// The merge touched the index (there is something to resolve) rather
    /// than failing before it started (retry the command instead).
    pub fn merge_started(&self) -> bool {
        self.merge_in_progress || !self.unmerged_paths.is_empty()
    }

    /// Body of the launch-merge-fix-agent dialog: the failed command, its
    /// exit code, the first `max_output_lines` lines of its output and the
    /// unmerged paths.
    pub fn prompt_body(&self, max_output_lines: usize) -> String {
        let mut body = format!(
            "Merging '{}' into '{}' failed.\n\n$ {}\nexit code {}\n",
            self.branch, self.target_branch, self.command, self.exit_code
        );
        let lines: Vec<&str> = self.output.lines().collect();
        for line in lines.iter().take(max_output_lines) {
            body.push_str(line);
            body.push('\n');
        }
        if lines.len() > max_output_lines {
            body.push_str(&format!(
                "... ({} more line(s))\n",
                lines.len() - max_output_lines
            ));
        }
        if !self.unmerged_paths.is_empty() {
            body.push_str("\nUnmerged files:\n");
            body.push_str(&self.unmerged_paths.join("\n"));
            body.push('\n');
        }
        body.push_str(&format!(
            "\nThe agent runs in a container on {}. Otherwise the worktree is kept at {} and the merge is left for you.",
            self.git_root.display(),
            self.worktree_path.display()
        ));
        body
    }
}

/// What [`WorktreeLifecycle::finalize`] left for its caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeOutcome {
    /// The worktree is handled: merged and cleaned up, kept, discarded, or a
    /// failed merge reported with no agent wanted.
    Done,
    /// The merge failed and an agent was requested (by policy or by the
    /// frontend). The caller runs it — outside any lock on the frontend,
    /// because the agent reports through the same frontend — then calls
    /// [`WorktreeLifecycle::complete_merge_after_fix`]. The frontend has
    /// already been told about the failure.
    MergeFixRequested(Box<MergeFailure>),
}

/// Prebuilt dialog content for the post-workflow worktree-action prompt.
///
/// Built by the command layer (which queries the git engine for the target
/// branch and decides on the human-readable labels) and consumed by every
/// frontend. Frontends should NOT compose these strings themselves — that
/// keeps the prompt copy testable in one place and avoids divergence
/// between CLI/TUI/API wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostWorkflowWorktreePrompt {
    /// Worktree branch name (e.g. `awman/work-item-0072`).
    pub branch: String,
    /// Branch that a Merge action would target — the parent repo's HEAD
    /// branch. Resolved via `GitEngine::current_branch`; falls back to
    /// `"current branch"` for detached HEAD or query failure.
    pub target_branch: String,
    /// Whether the workflow ended with an error (drives the title copy).
    pub had_error: bool,
    /// Title shown at the top of the dialog.
    pub title: String,
    /// Body text rendered above the action list.
    pub body: String,
    /// Label for the Merge action (e.g. `Merge into 'main'`).
    pub merge_label: String,
    /// Label for the Discard action.
    pub discard_label: String,
    /// Label for the Keep action.
    pub keep_label: String,
}

pub trait WorktreeLifecycleFrontend: GitFrontend + Send + Sync {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        repository: &std::path::Path,
        files: &[String],
        suggested_message: &str,
    ) -> Result<PreWorktreeDecision, CommandError>;

    fn ask_existing_worktree(
        &mut self,
        path: &Path,
        branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError>;

    fn report_worktree_created(&mut self, path: &Path, branch: &str);

    /// An existing worktree is being reused as it is. Hosts that track the
    /// active worktree record it here; the default does nothing.
    fn report_worktree_resumed(&mut self, _path: &Path, _branch: &str) {}

    /// The caller already accepted a workflow/dynamic resume, which implies
    /// the worktree is reused. Interactive hosts keep that answer (the
    /// default); headless hosts return their profile's answer, so the API
    /// still fails closed unless the client passed `--on-existing-worktree`.
    fn existing_worktree_after_resume(
        &mut self,
        _path: &Path,
        _branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        Ok(ExistingWorktreeDecision::Resume)
    }

    fn ask_post_workflow_action(
        &mut self,
        prompt: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError>;

    fn ask_worktree_commit_before_merge(
        &mut self,
        branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<Option<String>, CommandError>;

    fn ask_merge_mode(&mut self, branch: &str) -> Result<WorktreeMergeMode, CommandError>;

    /// The merge target (parent checkout) has uncommitted changes. Commit
    /// them, stash them, or abort the merge.
    fn ask_dirty_merge_target(
        &mut self,
        target_branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError>;

    /// A merge-back failed (and `report_merge_conflict` has been called).
    /// `true` launches an agent to fix it; `false` keeps the worktree and
    /// leaves the merge for the user. Ask `command::prompts::merge_fix_launch`.
    fn ask_launch_merge_fix_agent(&mut self, failure: &MergeFailure) -> Result<bool, CommandError>;

    fn confirm_worktree_cleanup(&mut self, branch: &str, path: &Path)
        -> Result<bool, CommandError>;

    fn report_merge_conflict(&mut self, branch: &str, worktree_path: &Path, git_root: &Path);

    fn report_worktree_discarded(&mut self, branch: &str);

    fn report_worktree_kept(&mut self, path: &Path, branch: &str);
}

#[derive(Clone)]
pub struct WorktreeLifecycle {
    finalization: Arc<std::sync::Mutex<Option<String>>>,
    git_engine: Arc<GitEngine>,
    git_root: PathBuf,
    worktree_path: PathBuf,
    branch: String,
    naming: super::checkout_naming::CheckoutNamePlan,
    /// Unattended unless a person reviewed the names (WI 0172).
    allocation_mode: super::checkout_naming::AllocationMode,
    /// Set when the last preparation added the worktree (it did not reuse one).
    created: Option<CreatedWorktree>,
    /// The source checkout's uncommitted files were already reviewed for
    /// this run, so neither preparation nor the secondaries ask again.
    source_status_resolved: bool,
    /// The commit before the merge, or a squash commit, left something out, so
    /// removing the worktree and its branch would lose it.
    work_left: Arc<std::sync::atomic::AtomicBool>,
    /// The whole project run's checkout set, verified together before recreation.
    project_recreation: Vec<RecreateCheckout>,
}

/// Record that this launch uses a worktree it did not create, so the launch
/// that did create it never removes it as unused.
///
/// Without durable evidence another launch's cleanup could remove the
/// checkout while this launch uses it, so a failed record refuses the launch.
pub(crate) fn adopt_existing_worktree(git: &GitEngine, path: &Path) -> Result<(), CommandError> {
    WorktreeAdoptions::from_env(git.env())
        .and_then(|adoptions| adoptions.adopt(path))
        .map_err(|e| {
            CommandError::Other(format!(
                "Could not record that worktree {} is in use, so another launch could remove it; refusing to launch: {e}",
                path.display()
            ))
        })
}

/// Add a new worktree at `path` with `add` while no launch can adopt it, and
/// drop older adoption evidence only if the path is still absent then (see
/// [`WorktreeAdoptions::create_at`]).
pub(crate) fn add_unadopted_worktree<T>(
    git: &GitEngine,
    path: &Path,
    add: impl FnOnce() -> T,
) -> T {
    match WorktreeAdoptions::from_env(git.env()) {
        Ok(adoptions) => adoptions.create_at(path, add),
        // A record left behind only ever keeps a worktree.
        Err(_) => add(),
    }
}

impl WorktreeLifecycle {
    /// What the last preparation added; `None` when it reused a worktree or
    /// nothing was prepared.
    pub fn created_worktree(&self) -> Option<&CreatedWorktree> {
        self.created.as_ref()
    }

    /// Plan a checkout without creating or adopting any repository resources.
    pub fn plan(
        git_engine: Arc<GitEngine>,
        inputs: super::checkout_naming::CheckoutNameInputs,
    ) -> Result<Self, CommandError> {
        let plan =
            super::checkout_naming::CheckoutNamePlan::plan(&git_engine, git_engine.env(), inputs)?;
        Self::from_plan(git_engine, plan)
    }

    fn from_plan(
        git_engine: Arc<GitEngine>,
        naming: super::checkout_naming::CheckoutNamePlan,
    ) -> Result<Self, CommandError> {
        let row = naming
            .rows
            .first()
            .ok_or_else(|| CommandError::Other("checkout plan has no repository".into()))?;
        let leaf = crate::data::checkout_paths::WorktreeLeaf::parse(&row.leaf.value)
            .map_err(|e| CommandError::Other(e.to_string()))?;
        Ok(Self {
            git_root: row.repository.root.clone(),
            worktree_path: git_engine.worktree_leaf_path(&row.repository.root, &leaf)?,
            branch: row.branch.value.clone(),
            naming,
            git_engine,
            created: None,
            source_status_resolved: false,
            project_recreation: Vec::new(),
            allocation_mode: super::checkout_naming::AllocationMode::Unattended,
            finalization: Default::default(),
            work_left: Default::default(),
        })
    }

    pub fn from_allocation(
        git: Arc<GitEngine>,
        allocation: &crate::data::checkout_allocation::CheckoutAllocation,
    ) -> Result<Self, CommandError> {
        let mut inputs = super::checkout_naming::CheckoutNameInputs::workflow(
            None,
            Path::new("workflow"),
            allocation.policy.clone(),
        )
        .single_repository(allocation.repo_root.clone());
        inputs.owner = allocation.owner.clone();
        inputs.repositories[0].binding = allocation.binding.clone();
        inputs.repositories[0].row = crate::data::naming_review::NamingRowId(
            allocation
                .binding
                .clone()
                .unwrap_or_else(|| "default".into()),
        );
        let lifecycle = Self::plan(git, inputs)?;
        if lifecycle.naming.rows[0].existing.as_ref() != Some(allocation) {
            return Err(CommandError::Other("checkout allocation is missing or changed; use --branch or --worktree to open existing work".into()));
        }
        Ok(lifecycle)
    }

    pub fn naming_plan(&self) -> &super::checkout_naming::CheckoutNamePlan {
        &self.naming
    }

    /// Install a reviewed draft before preparation. The repository and owner
    /// are fixed by the invocation, never by an editor response.
    pub fn apply_naming_plan(
        &mut self,
        plan: super::checkout_naming::CheckoutNamePlan,
    ) -> Result<(), CommandError> {
        if plan.inputs.owner != self.naming.inputs.owner
            || plan.rows.len() != 1
            || plan.rows[0].repository.root != self.git_root
            || plan.inputs.policy != self.naming.inputs.policy
        {
            return Err(CommandError::Other(
                "naming review changed its owner, policy or repository".into(),
            ));
        }
        plan.accept()?;
        let recreation = self.project_recreation.clone();
        let mode = self.allocation_mode;
        *self = Self::from_plan(Arc::clone(&self.git_engine), plan)?;
        self.project_recreation = recreation;
        self.allocation_mode = mode;
        Ok(())
    }

    /// The names were reviewed by a person (WI 0172): allocate exactly the
    /// accepted values, and return a collision as
    /// [`CommandError::CheckoutNameConflict`] for correction instead of
    /// choosing a suffix.
    pub fn set_interactive_allocation(&mut self) {
        self.allocation_mode = super::checkout_naming::AllocationMode::Interactive;
    }

    pub fn allocate(
        &mut self,
        sink: &mut dyn UserMessageSink,
    ) -> Result<crate::data::checkout_allocation::CheckoutAllocation, CommandError> {
        let mode = self.allocation_mode;
        if mode == super::checkout_naming::AllocationMode::Unattended {
            for row in &self.naming.rows {
                if row.branch.conflict.is_some() || row.leaf.conflict.is_some() {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!("Name is already in use; allocated {}", row.branch.value),
                    });
                }
            }
        }
        let records = super::checkout_naming::allocate_checkouts_tracked(
            &self.git_engine,
            self.git_engine.env(),
            self.naming.accept()?,
            &Default::default(),
            mode,
            sink,
        )
        .map_err(|failure| failure.into_error_for(mode, &self.naming))?;
        let receipt = records.into_iter().next().expect("one planned checkout");
        self.created = receipt.created;
        let allocation = receipt.allocation;
        self.worktree_path = allocation.worktree_path.clone();
        self.branch = allocation.branch.clone();
        self.naming.rows[0].existing = Some(allocation.clone());
        self.naming.rows[0].branch.value = allocation.branch.clone();
        self.naming.rows[0].leaf.value = allocation.leaf.clone();
        Ok(allocation)
    }

    pub(crate) fn finalization_summary(&self) -> Option<String> {
        self.finalization
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn worktree_path(&self) -> &Path {
        &self.worktree_path
    }

    fn validate_recorded(&self) -> Result<(), CommandError> {
        let allocation = self.naming.rows[0].existing.as_ref().ok_or_else(|| CommandError::Other("checkout has no allocation record; use --branch or --worktree to open existing work".into()))?;
        super::checkout_naming::validate_recorded_checkout(&self.git_engine, allocation)
    }

    fn remove_allocation(&self) -> Result<(), CommandError> {
        let store = crate::data::checkout_allocation::CheckoutAllocationStore::from_env(
            self.git_engine.env(),
        )?;
        // Prove absence under the allocation lock so a concurrent allocation
        // of the same names cannot lose its new record.
        let root = self
            .git_root
            .canonicalize()
            .map_err(|e| CommandError::Other(e.to_string()))?;
        let _lock = store.lock(&root)?;
        if !super::checkout_naming::present(&self.worktree_path)
            && !self.git_engine.try_branch_exists(&root, &self.branch)?
        {
            store.remove(&root, &self.naming.inputs.owner)?;
        }
        Ok(())
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// The parent checkout the branch is merged into.
    pub fn git_root(&self) -> &Path {
        &self.git_root
    }

    /// Compose the [`PostWorkflowWorktreePrompt`] handed to the frontend.
    /// All copy lives here — the frontend just renders the strings.
    fn build_post_workflow_prompt(&self, had_error: bool) -> PostWorkflowWorktreePrompt {
        let target_branch = self
            .git_engine
            .current_branch(&self.git_root)
            .unwrap_or_else(|| "current branch".to_string());
        let status = if had_error {
            "ended with errors"
        } else {
            "completed successfully"
        };
        PostWorkflowWorktreePrompt {
            branch: self.branch.clone(),
            target_branch: target_branch.clone(),
            had_error,
            title: "Workflow Complete — Worktree Action".to_string(),
            body: format!(
                "Workflow {status}.\nBranch: {branch}\n\nChoose what to do with the worktree:",
                branch = self.branch,
            ),
            merge_label: format!("Merge into '{target_branch}'"),
            discard_label: "Discard worktree (delete branch and directory)".to_string(),
            keep_label: "Keep worktree for later".to_string(),
        }
    }

    /// Settle fail/fresh policy before reading or changing saved run state.
    /// The accepted-resume hook supplies headless defaults without prompting
    /// interactive users a second time.
    pub fn should_offer_resume(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        explicit: Option<ExistingWorktreeDecision>,
    ) -> Result<bool, CommandError> {
        if self.naming.rows[0].existing.is_none() {
            return Ok(false);
        }
        if self.worktree_path.exists() {
            self.validate_recorded()?;
            let decision = match explicit {
                Some(d) => d,
                None => {
                    frontend.existing_worktree_after_resume(&self.worktree_path, &self.branch)?
                }
            };
            if decision == ExistingWorktreeDecision::Fail {
                return Err(CommandError::WorktreeExists {
                    path: self.worktree_path.clone(),
                    branch: self.branch.clone(),
                });
            }
            self.git_engine
                .validate_worktree_owner(&self.git_root, &self.worktree_path)?;
            return Ok(decision != ExistingWorktreeDecision::Recreate);
        }
        Ok(explicit != Some(ExistingWorktreeDecision::Recreate))
    }

    /// Blocking (Git and the user's answers): async callers run it on the
    /// blocking pool.
    pub fn prepare(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<PathBuf, CommandError> {
        self.prepare_with_existing(frontend, ExistingWorktreeChoice::Ask)
    }

    /// [`Self::prepare`], with the existing-worktree question possibly
    /// already settled.
    ///
    /// `Explicit` (`--on-existing-worktree`) wins on every host. A caller that
    /// has just asked a question which *implies* the answer — the workflow
    /// resume prompt, which only makes sense against the worktree that is
    /// already there (WI-0115 §2) — passes `ResumeAccepted` rather than asking
    /// a second, near-identical question. It is not only redundant:
    /// `Recreate` deletes the worktree, and with it the state the accepted
    /// resume just rewound. Headless hosts still answer that case from their
    /// profile (WI 0134), so the API fails closed. `Ask` asks as usual.
    pub fn prepare_with_existing(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        choice: ExistingWorktreeChoice,
    ) -> Result<PathBuf, CommandError> {
        self.created = None;
        if self.git_engine.try_is_detached_head(&self.git_root)? {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: "current HEAD is detached; the new worktree branch may target an unexpected commit".to_string(),
            });
        }
        // Explicit recreation can also recover a partially removed run whose
        // primary is gone but whose secondary checkouts still exist.
        if (self.worktree_path.exists() && self.naming.rows[0].existing.is_some())
            || (choice == ExistingWorktreeChoice::Explicit(ExistingWorktreeDecision::Recreate)
                && self
                    .project_recreation
                    .iter()
                    .any(|checkout| std::fs::symlink_metadata(&checkout.path).is_ok()))
        {
            let decision = match choice {
                ExistingWorktreeChoice::Explicit(d) => d,
                ExistingWorktreeChoice::Ask => {
                    frontend.ask_existing_worktree(&self.worktree_path, &self.branch)?
                }
                ExistingWorktreeChoice::ResumeAccepted => {
                    frontend.existing_worktree_after_resume(&self.worktree_path, &self.branch)?
                }
            };
            match decision {
                ExistingWorktreeDecision::Resume => {
                    self.validate_recorded()?;
                    adopt_existing_worktree(&self.git_engine, &self.worktree_path)?;
                    self.git_engine
                        .validate_worktree_owner(&self.git_root, &self.worktree_path)?;
                    frontend.report_worktree_resumed(&self.worktree_path, &self.branch);
                    return Ok(self.worktree_path.clone());
                }
                ExistingWorktreeDecision::Recreate => {
                    // Resolve cancellation before discarding any previous work.
                    self.resolve_source_status(frontend)?;
                    if self.project_recreation.is_empty() {
                        self.git_engine
                            .validate_worktree_owner(&self.git_root, &self.worktree_path)?;
                        self.git_engine.delete_recreated_branch_logged(
                            &self.git_root,
                            &self.worktree_path,
                            &self.branch,
                            frontend,
                        )?;
                        self.git_engine.remove_worktree_logged(
                            &self.git_root,
                            &self.worktree_path,
                            frontend,
                        )?;
                    } else {
                        recreate::remove_project_checkouts(
                            &self.git_engine,
                            &self.project_recreation,
                            frontend,
                        )?;
                    }
                }
                ExistingWorktreeDecision::Fail => {
                    return Err(CommandError::WorktreeExists {
                        path: self.worktree_path.clone(),
                        branch: self.branch.clone(),
                    });
                }
            }
        }
        self.resolve_source_status(frontend)?;
        self.allocate(frontend)?;
        frontend.report_worktree_created(&self.worktree_path, &self.branch);
        Ok(self.worktree_path.clone())
    }

    /// Resolve a source checkout before allocating any of a project's worktrees.
    fn resolve_source_status(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<(), CommandError> {
        if self.source_status_resolved {
            return Ok(());
        }
        let files = self
            .git_engine
            .uncommitted_files_logged(&self.git_root, frontend)?;
        if !files.is_empty() {
            let suggested = format!("WIP: pre-worktree commit for {}", self.branch);
            match frontend.ask_pre_worktree_uncommitted_files(&self.git_root, &files, &suggested)? {
                PreWorktreeDecision::Commit { message } => {
                    self.git_engine
                        .commit_all_logged(&self.git_root, &message, frontend)?;
                }
                PreWorktreeDecision::UseLastCommit => {}
                PreWorktreeDecision::Abort => return Err(CommandError::Aborted),
            }
        }
        self.git_engine
            .nested_repositories(&self.git_root)?
            .report(frontend);
        self.source_status_resolved = true;
        Ok(())
    }

    /// Check the merge target (the parent checkout) for uncommitted changes
    /// and resolve them per `policy` or the frontend. Returns `Ok(())` when
    /// the merge may proceed; an abort keeps the worktree and ends with
    /// [`CommandError::MergeTargetDirty`], which is not a merge conflict.
    fn prepare_merge_target(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        policy: FinalizePolicy,
    ) -> Result<(), CommandError> {
        let files = self
            .git_engine
            .uncommitted_files_logged(&self.git_root, frontend)?;
        self.git_engine
            .nested_repositories(&self.git_root)?
            .report(frontend);
        if files.is_empty() {
            return Ok(());
        }
        let target_branch = self
            .git_engine
            .current_branch(&self.git_root)
            .unwrap_or_else(|| "current branch".to_string());
        let suggested = format!(
            "WIP: changes on {target_branch} before merging {}",
            self.branch
        );
        let decision = match policy.on_dirty_merge_target {
            None | Some(OnDirtyMergeTarget::Ask) => {
                frontend.ask_dirty_merge_target(&target_branch, &files, &suggested)?
            }
            Some(OnDirtyMergeTarget::Commit) => {
                DirtyMergeTargetDecision::Commit { message: suggested }
            }
            Some(OnDirtyMergeTarget::Stash) => DirtyMergeTargetDecision::Stash,
            Some(OnDirtyMergeTarget::Fail) => DirtyMergeTargetDecision::Abort,
        };
        match decision {
            DirtyMergeTargetDecision::Commit { message } => {
                self.git_engine
                    .commit_all_logged(&self.git_root, &message, frontend)?;
                Ok(())
            }
            DirtyMergeTargetDecision::Stash => {
                let message = format!("awman: before merging {}", self.branch);
                match self
                    .git_engine
                    .stash_push_logged(&self.git_root, &message, frontend)
                {
                    Ok(()) => {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!(
                                "stashed uncommitted changes on '{target_branch}' as stash@{{0}} ({message}); run `git stash pop` when you are ready to restore them"
                            ),
                        });
                        Ok(())
                    }
                    Err(e) => {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Error,
                            text: e.to_string(),
                        });
                        Err(self.merge_target_dirty(frontend, target_branch))
                    }
                }
            }
            DirtyMergeTargetDecision::Abort => {
                Err(self.merge_target_dirty(frontend, target_branch))
            }
        }
    }

    fn merge_target_dirty(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        target_branch: String,
    ) -> CommandError {
        frontend.report_worktree_kept(&self.worktree_path, &self.branch);
        CommandError::MergeTargetDirty {
            target_branch,
            branch: self.branch.clone(),
            worktree_path: self.worktree_path.clone(),
        }
    }

    /// Ask what to do with the worktree and do it.
    ///
    /// A failed merge (a conflict, or anything that kept it from starting) is
    /// reported with `report_merge_conflict`; then, per
    /// `policy.on_merge_failure` or the frontend, either `Ok(Done)` (the
    /// worktree is kept and the merge left for the user, today's behaviour)
    /// or `Ok(MergeFixRequested)`, after which the caller runs the merge-fix
    /// agent and calls [`Self::complete_merge_after_fix`].
    pub fn finalize(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        had_error: bool,
        policy: FinalizePolicy,
    ) -> Result<FinalizeOutcome, CommandError> {
        let prompt = self.build_post_workflow_prompt(had_error);
        let action = frontend.ask_post_workflow_action(&prompt)?;
        match action {
            PostWorkflowWorktreeAction::Merge => {
                let mode = frontend.ask_merge_mode(&self.branch)?;
                // The commit-uncommitted step runs for every mode — including
                // LeaveBranch — so nothing on the branch is left dangling.
                let files = self
                    .git_engine
                    .uncommitted_files_logged(&self.worktree_path, frontend)?;
                if !files.is_empty() {
                    let suggested = format!("Implement {}", self.branch);
                    if let Some(msg) = frontend.ask_worktree_commit_before_merge(
                        &self.branch,
                        &files,
                        &suggested,
                    )? {
                        self.git_engine
                            .commit_all_logged(&self.worktree_path, &msg, frontend)?;
                        let left = self
                            .git_engine
                            .uncommitted_files_logged(&self.worktree_path, frontend)?;
                        self.work_left.store(!left.is_empty(), Ordering::Relaxed);
                    }
                }
                self.git_engine
                    .nested_repositories(&self.worktree_path)?
                    .report(frontend);
                let squash = match mode {
                    WorktreeMergeMode::LeaveBranch => {
                        frontend.report_worktree_kept(&self.worktree_path, &self.branch);
                        return Ok(FinalizeOutcome::Done);
                    }
                    WorktreeMergeMode::Squash => true,
                    WorktreeMergeMode::Merge => false,
                };
                // Before the merge target's own changes are committed or stashed.
                if let Err(error) = self.git_engine.require_host_merge(&self.git_root) {
                    frontend.report_worktree_kept(&self.worktree_path, &self.branch);
                    return Err(error.into());
                }
                self.prepare_merge_target(frontend, policy)?;
                match self.git_engine.merge_branch_logged(
                    &self.git_root,
                    &self.branch,
                    &self.worktree_path,
                    squash,
                    frontend,
                ) {
                    Ok(()) => self.cleanup_after_merge(frontend)?,
                    Err(EngineError::MergeFailed(detail)) => {
                        let failure = self.merge_failure(frontend, squash, *detail)?;
                        frontend.report_merge_conflict(
                            &self.branch,
                            &self.worktree_path,
                            &self.git_root,
                        );
                        let launch = match policy.on_merge_failure {
                            Some(OnMergeFailure::Keep) => false,
                            Some(OnMergeFailure::Agent) => true,
                            None | Some(OnMergeFailure::Ask) => {
                                frontend.ask_launch_merge_fix_agent(&failure)?
                            }
                        };
                        if launch {
                            return Ok(FinalizeOutcome::MergeFixRequested(Box::new(failure)));
                        }
                    }
                    Err(other) => return Err(CommandError::from(other)),
                }
            }
            PostWorkflowWorktreeAction::Discard => {
                if self.keep_unchecked_worktree(frontend) {
                    return Ok(FinalizeOutcome::Done);
                }
                self.discard_worktree(frontend)?;
                *self.finalization.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some("discarded branch and worktree".into());
            }
            PostWorkflowWorktreeAction::Keep => {
                frontend.report_worktree_kept(&self.worktree_path, &self.branch);
            }
        }
        Ok(FinalizeOutcome::Done)
    }

    /// The post-merge cleanup: ask, then remove the worktree and delete the
    /// branch, or keep them.
    fn cleanup_after_merge(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<(), CommandError> {
        *self.finalization.lock().unwrap_or_else(|e| e.into_inner()) =
            Some("merged into the primary checkout".into());
        if self.keep_unchecked_worktree(frontend) {
            return Ok(());
        }
        if frontend.confirm_worktree_cleanup(&self.branch, &self.worktree_path)? {
            self.discard_worktree(frontend)?;
        } else {
            frontend.report_worktree_kept(&self.worktree_path, &self.branch);
        }
        Ok(())
    }

    /// Keep a worktree that holds changes which its commit left out, or
    /// submodules or nested repositories: awman does not look inside them, so
    /// removing it could lose work that nothing reported. Returns whether it was kept; the frontend has been told.
    fn keep_unchecked_worktree(&self, frontend: &mut dyn WorktreeLifecycleFrontend) -> bool {
        if !self.worktree_path.exists() {
            return false;
        }
        let unchecked = match self.git_engine.nested_repositories(&self.worktree_path) {
            Ok(nested) if nested.is_empty() => {
                if !self.work_left.load(Ordering::Relaxed) {
                    return false;
                }
                "it or its branch holds changes that are not in the commit".to_string()
            }
            Ok(nested) => {
                nested.report(frontend);
                "it holds submodules or nested repositories that were not checked".to_string()
            }
            Err(error) => format!("it could not be checked for nested repositories: {error}"),
        };
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: format!(
                "worktree kept at {}: {unchecked}. When nothing in it is needed, remove it with `git worktree remove --force {}`",
                self.worktree_path.display(),
                self.worktree_path.display()
            ),
        });
        frontend.report_worktree_kept(&self.worktree_path, &self.branch);
        true
    }

    /// Remove the worktree and delete its branch, as the user chose.
    ///
    /// When Git unregistered the worktree but its directory could not be
    /// deleted, the branch still goes (that was authorised too), but the
    /// checkout is not reported as discarded: its allocation record is kept
    /// and the error names what remains.
    fn discard_worktree(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<(), CommandError> {
        let teardown = self.git_engine.teardown_worktree(
            &self.git_root,
            &self.worktree_path,
            TeardownMode::Discard,
            Some(&mut *frontend as &mut dyn GitFrontend),
        )?;
        let branch = self
            .git_engine
            .delete_branch_logged(&self.git_root, &self.branch, frontend);
        if let Some(reason) = teardown.incomplete_reason() {
            let branch = match branch {
                Ok(()) => format!("branch '{}' was deleted", self.branch),
                Err(e) => format!("branch '{}' was kept: {e}", self.branch),
            };
            return Err(CommandError::Other(format!("{reason}; {branch}")));
        }
        branch?;
        self.remove_allocation()?;
        frontend.report_worktree_discarded(&self.branch);
        Ok(())
    }

    /// Describe a failed merge: the command and its output from the engine
    /// error, plus the index state right after it.
    fn merge_failure(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        squash: bool,
        detail: MergeFailedDetail,
    ) -> Result<MergeFailure, CommandError> {
        let MergeFailedDetail {
            command,
            exit_code,
            output,
            started,
            ..
        } = detail;
        let unmerged_paths = self
            .git_engine
            .unmerged_paths_logged(&self.git_root, frontend)?;
        // A squash merge leaves no `MERGE_HEAD`. If its changes are staged,
        // there is a merge to complete, not one to retry.
        let merge_in_progress = (squash && started && unmerged_paths.is_empty())
            || self
                .git_engine
                .merge_in_progress_logged(&self.git_root, frontend);
        let staged_paths = self
            .git_engine
            .staged_paths_logged(&self.git_root, frontend)?;
        let head_before_fix = self
            .git_engine
            .head_commit_logged(&self.git_root, frontend)?;
        let mut unmarked = self.git_engine.unmerged_sides(&self.git_root)?;
        // A path that can't be read is reported when the merge is completed.
        unmarked.retain(|path, _| !matches!(is_marked(&self.git_root, path), Ok(true)));
        Ok(MergeFailure {
            branch: self.branch.clone(),
            target_branch: self
                .git_engine
                .current_branch(&self.git_root)
                .unwrap_or_else(|| "current branch".to_string()),
            worktree_path: self.worktree_path.clone(),
            git_root: self.git_root.clone(),
            squash,
            command,
            exit_code,
            output,
            unmerged_paths,
            staged_paths,
            head_before_fix,
            merge_in_progress,
            unmarked,
        })
    }

    /// Finish a failed merge after the merge-fix agent exited. One attempt,
    /// no loop.
    ///
    /// - `agent_ran == false` (the agent could not start): fall back to
    ///   keeping the worktree and the merge state, as if no agent had been
    ///   wanted, and return `Ok`.
    /// - The merge never started (it failed before touching the index): check
    ///   the target for changes again, per `policy` as in [`Self::finalize`],
    ///   and retry the merge once.
    /// - Otherwise verify: no conflict markers in the originally unmerged
    ///   files, stage them, no unmerged paths left. A path that never had
    ///   markers and is as one side had it gets a warning. Then commit
    ///   (`--no-edit` for a plain merge, [`squash_commit_message`] for a
    ///   squash) and run the normal cleanup.
    ///
    /// Still broken: `report_merge_conflict`, keep the worktree and the merge
    /// state, and return `Err(CommandError::MergeConflict)`. That an
    /// unresolved merge is an error here, while a declined agent is `Ok`, is
    /// deliberate: declining is today's behaviour; a fix the user asked for
    /// that did not work must end the command as failed.
    pub fn complete_merge_after_fix(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        failure: &MergeFailure,
        agent_ran: bool,
        policy: FinalizePolicy,
    ) -> Result<(), CommandError> {
        if !agent_ran {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "merge-fix agent did not run; merge left unresolved in {} and worktree kept at {}",
                    self.git_root.display(),
                    self.worktree_path.display()
                ),
            });
            frontend.report_worktree_kept(&self.worktree_path, &self.branch);
            return Ok(());
        }

        if !failure.merge_started() {
            // The agent may have left changes here.
            self.prepare_merge_target(frontend, policy)?;
            return match self.git_engine.merge_branch_logged(
                &self.git_root,
                &self.branch,
                &self.worktree_path,
                failure.squash,
                frontend,
            ) {
                Ok(()) => {
                    self.report_merge_completed(frontend);
                    self.cleanup_after_merge(frontend)
                }
                Err(EngineError::MergeFailed(_)) => {
                    Err(self.merge_still_unresolved(frontend, "retrying the merge failed again"))
                }
                Err(other) => Err(CommandError::from(other)),
            };
        }

        let mut still_marked = Vec::new();
        for path in &failure.unmerged_paths {
            match is_marked(&self.git_root, path) {
                Ok(true) => still_marked.push(path),
                Ok(false) => {}
                Err(e) => {
                    return Err(self
                        .merge_still_unresolved(frontend, &format!("cannot inspect {path}: {e}")))
                }
            }
        }
        if !still_marked.is_empty() {
            let list = still_marked
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(self
                .merge_still_unresolved(frontend, &format!("conflict markers remain in {list}")));
        }

        // The agent was told not to commit, and may not have staged either.
        // A path one side deleted is staged as a deletion.
        if let Err(e) =
            self.git_engine
                .stage_paths_logged(&self.git_root, &failure.unmerged_paths, frontend)
        {
            return Err(self.merge_still_unresolved(frontend, &e.to_string()));
        }
        let remaining = self
            .git_engine
            .unmerged_paths_logged(&self.git_root, frontend)?;
        if !remaining.is_empty() {
            return Err(self.merge_still_unresolved(
                frontend,
                &format!("unmerged paths remain: {}", remaining.join(", ")),
            ));
        }

        let as_one_side = self
            .git_engine
            .staged_as_one_side(&self.git_root, &failure.unmarked)?;
        for (path, staged_as) in &as_one_side {
            let text = match staged_as {
                StagedAs::Ours => format!(
                    "{path}: the other side's change to it is not in the result; it had a conflict without conflict markers and is as the merge target had it"
                ),
                StagedAs::Restored => format!(
                    "{path}: the merge target had deleted it, and it is in the result with the other side's content; it had a conflict without conflict markers"
                ),
            };
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
        }
        // A squash commit doesn't have the branch in its history, so the change
        // that is not in the result is only there and in the worktree.
        let left_out = |(_, staged_as): &(_, StagedAs)| *staged_as == StagedAs::Ours;
        if failure.squash && as_one_side.iter().any(left_out) {
            self.work_left.store(true, Ordering::Relaxed);
        }

        let head_moved = self
            .git_engine
            .head_commit_logged(&self.git_root, frontend)?
            != failure.head_before_fix;
        let commit = if failure.squash {
            if head_moved {
                return Err(self.merge_still_unresolved(
                    frontend,
                    "HEAD changed during squash repair; completion cannot be verified",
                ));
            }
            let staged = self
                .git_engine
                .staged_paths_logged(&self.git_root, frontend)?;
            if failure
                .staged_paths
                .iter()
                .any(|path| !failure.unmerged_paths.contains(path) && !staged.contains(path))
            {
                return Err(self.merge_still_unresolved(frontend,
                    "a non-conflicting staged squash change was discarded; completion cannot be verified"));
            }
            if self
                .git_engine
                .has_staged_changes_logged(&self.git_root, frontend)?
            {
                let message = squash_commit_message(&self.branch);
                self.git_engine
                    .commit_merge_logged(&self.git_root, Some(&message), frontend)
            } else {
                // An empty index can mean the agent discarded the squash or
                // committed an unrelated result. There is no ancestry proof.
                return Err(self.merge_still_unresolved(
                    frontend,
                    "no staged squash result remains; completion cannot be verified",
                ));
            }
        } else if self
            .git_engine
            .merge_in_progress_logged(&self.git_root, frontend)
        {
            // The files belong to the old commit: a merge commit on the new one
            // would undo what that has changed.
            if head_moved {
                return Err(self.merge_still_unresolved(
                    frontend,
                    "HEAD changed while the merge was in progress; completion cannot be verified",
                ));
            }
            self.git_engine
                .commit_merge_logged(&self.git_root, None, frontend)
        } else if self
            .git_engine
            .is_merged_into_head_logged(&self.git_root, &self.branch, frontend)
        {
            // The agent committed the merge despite being told not to; the
            // branch is in HEAD, which is what was wanted.
            Ok(())
        } else {
            // No merge in progress and the branch is not merged: the merge
            // state was thrown away (`git merge --abort`).
            return Err(self.merge_still_unresolved(
                frontend,
                "the merge is no longer in progress and the branch is not merged",
            ));
        };
        if let Err(e) = commit {
            return Err(self.merge_still_unresolved(frontend, &e.to_string()));
        }
        self.report_merge_completed(frontend);
        self.cleanup_after_merge(frontend)
    }

    fn report_merge_completed(&self, frontend: &mut dyn WorktreeLifecycleFrontend) {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("merge completed: '{}' merged", self.branch),
        });
    }

    /// Report a merge the agent did not fix and build the command's error.
    fn merge_still_unresolved(
        &self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        reason: &str,
    ) -> CommandError {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!(
                "merge still unresolved ({reason}); worktree kept at {}",
                self.worktree_path.display()
            ),
        });
        frontend.report_merge_conflict(&self.branch, &self.worktree_path, &self.git_root);
        CommandError::MergeConflict {
            branch: self.branch.clone(),
            worktree_path: self.worktree_path.clone(),
            git_root: self.git_root.clone(),
        }
    }
}

/// Whether the file at `path` has conflict markers. A missing file can be a
/// deliberate deletion, and a link or a submodule's directory has no markers.
fn is_marked(git_root: &Path, path: &str) -> std::io::Result<bool> {
    let root = WorkTree::open(&git_root.canonicalize()?)?;
    let WorkTreeEntry::File { mut file, .. } = root.entry(Path::new(path))? else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(has_conflict_markers(&String::from_utf8_lossy(&bytes)))
}

// ─── Named-project worktree isolation (WI 0045 §12.2) ────────────────────────

/// One writable Git binding's isolated checkout within a project run.
#[derive(Clone)]
struct ProjectWorktreeEntry {
    binding: crate::data::project::RepoBindingId,
    slug: String,
    original_root: PathBuf,
    lifecycle: WorktreeLifecycle,
    is_primary: bool,
    /// Whether the run branch already existed when the run was planned. A
    /// pre-existing branch may carry work this invocation did not create, so
    /// rollback and finalization never delete it, even when the worktree
    /// directory itself was created by this run.
    branch_preexisted: bool,
}

/// A secondary checkout left on disk after a run, reported with its location.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RetainedCheckout {
    pub slug: String,
    pub path: PathBuf,
    pub branch: String,
    pub dirty: bool,
    pub ahead: bool,
    /// The checkout's HEAD when observed, to compare with what was published.
    pub head: Option<String>,
}

/// Result of [`ProjectWorktreeSet::finalize_secondaries`]: the primary keeps
/// its existing finalize path; unused new secondaries are removed and the
/// remaining checkouts are reported.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProjectFinalizeOutcome {
    pub retained: Vec<RetainedCheckout>,
    pub removed: Vec<crate::data::project::RepoBindingId>,
}

/// How the caller prepared the primary binding's checkout, for
/// [`ProjectWorktreeSet::after_primary_guarded`].
#[derive(Debug, Clone)]
pub struct PrimaryWorktree {
    pub path: PathBuf,
    /// It was there before this invocation, so existing secondary worktrees
    /// belong to it and are reused.
    pub reused: bool,
    /// The branch checked out, to name a worktree this attempt did not add.
    pub branch: Option<String>,
    /// What this invocation added; `None` when it adopted the worktree.
    pub created: Option<CreatedWorktree>,
    /// The run resumes saved work: the worktrees it already had are the
    /// resumed run's.
    pub resumed: bool,
}

/// Exclusive ownership of one project run's checkouts for a whole invocation.
///
/// Keyed by the allocation owner, independent of branch names and suffixes.
/// It is an OS file lock in awman's private data home (never in a
/// mounted repository), so it is released when the process ends and a crash
/// never leaves a run locked. A second invocation of the same run is refused
/// before it prepares, resumes or adopts anything.
#[derive(Debug)]
pub struct ProjectRunLease {
    _file: std::fs::File,
}

impl ProjectRunLease {
    pub fn acquire(
        git: &GitEngine,
        primary_worktree: &Path,
        owner: &crate::data::checkout_allocation::AllocationOwner,
    ) -> Result<Self, CommandError> {
        let busy = || CommandError::ProjectUnavailable {
            name: primary_worktree.display().to_string(),
            code: ProjectErrorCode::WorkflowRunInProgress,
            reason: format!(
                "another awman invocation is using the worktrees at {}; wait for it to finish",
                primary_worktree.display()
            ),
        };
        let io = |e: std::io::Error| CommandError::Other(format!("workflow run lock: {e}"));
        let dir = crate::data::fs::data_paths::data_home(git.env())
            .map_err(|e| CommandError::Other(format!("workflow run lock: {e}")))?
            .join("locks")
            .join("project-runs");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).map_err(io)?;
        // Names can advance after an allocation race. Ownership is stable
        // across those suffixes, title changes and naming-policy changes.
        let key = crate::data::checkout_allocation::owner_digest(owner);
        let path = dir.join(format!("{}.lock", &key[..32]));
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy()),
            Err(std::fs::TryLockError::Error(e)) => Err(io(e)),
        }
    }
}

/// Every writable Git binding of a named project gets its own isolated
/// worktree, mounted at the binding's stable `/workspace/repos/<slug>` path.
///
/// The primary binding keeps the existing [`WorktreeLifecycle`] (its
/// prompts, resume choice and merge/push/PR finalization). Secondary bindings
/// share the source-status review and are never merged or pushed automatically.
/// Unchanged attempt-owned secondaries may be removed; others are reported.
pub struct ProjectWorktreeSet {
    git: Arc<GitEngine>,
    run_id: uuid::Uuid,
    entries: Vec<ProjectWorktreeEntry>,
    checkouts: Vec<crate::data::project::RepoCheckout>,
    /// Held for the whole invocation; `None` for a read-only run.
    _lease: Option<ProjectRunLease>,
}

/// A named project run's worktrees, decided but not yet owned.
///
/// Planning has no side effects, so a caller that must ask questions or admit
/// agents first (a dynamic run decides whether it resumes before admission)
/// plans, reads the primary lifecycle, and takes the lease with
/// [`Self::lease`] only once the run is admitted.
#[derive(Clone)]
pub struct ProjectWorktreePlan {
    git: Arc<GitEngine>,
    run_id: uuid::Uuid,
    entries: Vec<ProjectWorktreeEntry>,
}

impl ProjectWorktreePlan {
    /// All binding suggestions for one review; no leases or resources are created.
    pub fn naming_plan(&self) -> Option<super::checkout_naming::CheckoutNamePlan> {
        let mut plan = self.entries.first()?.lifecycle.naming.clone();
        plan.rows = self
            .entries
            .iter()
            .flat_map(|e| e.lifecycle.naming.rows.clone())
            .collect();
        plan.rows.sort_by_key(|row| !row.repository.is_primary);
        Some(plan)
    }

    pub fn apply_naming_plan(
        &mut self,
        plan: super::checkout_naming::CheckoutNamePlan,
    ) -> Result<(), CommandError> {
        plan.accept()?;
        if plan.rows.len() != self.entries.len() {
            return Err(CommandError::Other(
                "naming review changed the binding set".into(),
            ));
        }
        for entry in &mut self.entries {
            let mut row = plan.clone();
            row.rows
                .retain(|r| r.repository.binding.as_deref() == Some(&entry.binding.to_string()));
            entry.lifecycle.apply_naming_plan(row)?;
        }
        let recreation = self
            .entries
            .iter()
            .map(|entry| RecreateCheckout {
                slug: entry.slug.clone(),
                root: entry.original_root.clone(),
                path: entry.lifecycle.worktree_path.clone(),
                branch: entry.lifecycle.branch.clone(),
            })
            .collect();
        if let Some(primary) = self.entries.iter_mut().find(|e| e.is_primary) {
            primary.lifecycle.project_recreation = recreation;
        }
        Ok(())
    }

    /// Every binding's names were reviewed by a person (WI 0172); see
    /// [`WorktreeLifecycle::set_interactive_allocation`].
    pub fn set_interactive_allocation(&mut self) {
        for entry in &mut self.entries {
            entry.lifecycle.set_interactive_allocation();
        }
    }

    /// Decide the worktree for every binding. Nothing is created or locked.
    ///
    /// A read-only run mounts the direct checkouts (no entries). A writable
    /// run refuses any plain-directory binding (`project_worktree_plain_directory`)
    /// because it cannot be isolated.
    pub fn new(
        git: Arc<GitEngine>,
        pin: &crate::data::project::ProjectPin,
        run_id: uuid::Uuid,
        inputs: &super::checkout_naming::CheckoutNameInputs,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<Self, CommandError> {
        let mut entries = Vec::new();
        if !access.is_read_only() {
            if let Some(plain) = pin.bindings.iter().find(|b| !b.is_git) {
                return Err(CommandError::ProjectWorktreePlainDirectory {
                    slug: plain.slug.to_string(),
                });
            }
            let mut inputs = inputs.clone();
            inputs.owner.project = Some(pin.project_id.to_string());
            inputs.repositories = pin
                .bindings
                .iter()
                .map(|b| super::checkout_naming::CheckoutRepository {
                    row: crate::data::naming_review::NamingRowId(b.id.to_string()),
                    label: b.slug.to_string(),
                    binding: Some(b.id.to_string()),
                    root: b.host_root.clone(),
                    is_primary: b.id == pin.primary,
                })
                .collect();
            let planned = super::checkout_naming::CheckoutNamePlan::plan(&git, git.env(), inputs)?;
            for binding in &pin.bindings {
                let mut row_plan = planned.clone();
                row_plan
                    .rows
                    .retain(|r| r.repository.binding.as_deref() == Some(&binding.id.to_string()));
                let branch_preexisted = row_plan.rows[0]
                    .existing
                    .as_ref()
                    .is_some_and(|a| !a.branch_created);
                let lifecycle = WorktreeLifecycle::from_plan(Arc::clone(&git), row_plan)?;
                entries.push(ProjectWorktreeEntry {
                    binding: binding.id,
                    slug: binding.slug.to_string(),
                    original_root: binding.host_root.clone(),
                    lifecycle,
                    is_primary: binding.id == pin.primary,
                    branch_preexisted,
                });
            }
        }
        let recreation = entries
            .iter()
            .map(|entry| RecreateCheckout {
                slug: entry.slug.clone(),
                root: entry.original_root.clone(),
                path: entry.lifecycle.worktree_path().to_path_buf(),
                branch: entry.lifecycle.branch().to_string(),
            })
            .collect();
        if let Some(primary) = entries.iter_mut().find(|e| e.is_primary) {
            primary.lifecycle.project_recreation = recreation;
        }
        Ok(Self {
            git,
            run_id,
            entries,
        })
    }

    /// The primary binding's lifecycle, for the questions a run asks before
    /// it owns anything; `None` for a read-only run. The leased set keeps the
    /// one the run prepares and finalizes.
    pub fn primary(&self) -> Option<&WorktreeLifecycle> {
        self.entries
            .iter()
            .find(|e| e.is_primary)
            .map(|e| &e.lifecycle)
    }

    /// Own the run before anything is created, resumed or adopted. A second
    /// invocation of the same run is refused here.
    pub fn lease(self) -> Result<ProjectWorktreeSet, CommandError> {
        let lease = match self.entries.iter().find(|e| e.is_primary) {
            Some(primary) => Some(ProjectRunLease::acquire(
                &self.git,
                primary.lifecycle.worktree_path(),
                &primary.lifecycle.naming.inputs.owner,
            )?),
            None => None,
        };
        Ok(ProjectWorktreeSet {
            git: self.git,
            run_id: self.run_id,
            entries: self.entries,
            checkouts: Vec::new(),
            _lease: lease,
        })
    }
}

impl ProjectWorktreeSet {
    fn refresh_recreation(&mut self) {
        let recreation = self
            .entries
            .iter()
            .map(|entry| RecreateCheckout {
                slug: entry.slug.clone(),
                root: entry.original_root.clone(),
                path: entry.lifecycle.worktree_path.clone(),
                branch: entry.lifecycle.branch.clone(),
            })
            .collect();
        if let Some(primary) = self.entries.iter_mut().find(|entry| entry.is_primary) {
            primary.lifecycle.project_recreation = recreation;
        }
    }

    pub fn run_id(&self) -> uuid::Uuid {
        self.run_id
    }

    /// `true` when this run isolates at least one binding.
    pub fn is_isolated(&self) -> bool {
        !self.entries.is_empty()
    }

    /// The primary binding's lifecycle, as [`Self::prepare`] left it, for
    /// finalization. `None` for a read-only run.
    pub fn primary_lifecycle(&self) -> Option<WorktreeLifecycle> {
        self.entries
            .iter()
            .find(|e| e.is_primary)
            .map(|e| e.lifecycle.clone())
    }

    /// Every checkout prepared so far, in project binding order.
    pub fn checkouts(&self) -> &[crate::data::project::RepoCheckout] {
        &self.checkouts
    }

    /// Review every source in binding order before creating any checkout.
    /// Each repository gets its own decision, including the primary; headless
    /// frontends apply their existing policy separately to each repository.
    pub fn resolve_source_statuses(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<(), CommandError> {
        for entry in &mut self.entries {
            entry.lifecycle.resolve_source_status(frontend)?;
        }
        Ok(())
    }

    /// Prepare every binding, the one path a run takes: review every
    /// source, prepare the primary through
    /// [`WorktreeLifecycle::prepare_with_existing`] (with its usual
    /// questions), then every secondary. `resumed` says the run resumes saved
    /// work. Returns the primary checkout and the guard that records what this
    /// attempt created until a container owns the checkouts
    /// ([`Self::checkouts`]); on the first failure everything this call
    /// created and left unused is removed again, and dirty, committed-to or
    /// pre-existing worktrees are kept and reported. `None` for a read-only
    /// run, which isolates nothing. Blocking: async callers run it on the
    /// blocking pool.
    pub fn prepare(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
        choice: ExistingWorktreeChoice,
        resumed: bool,
    ) -> Result<Option<(PathBuf, PrelaunchWorktreeGuard)>, CommandError> {
        let Some(index) = self.entries.iter().position(|e| e.is_primary) else {
            return Ok(None);
        };
        self.resolve_source_statuses(frontend)?;
        if self
            .entries
            .iter()
            .all(|entry| entry.lifecycle.naming.rows[0].existing.is_none())
        {
            return self.prepare_fresh(frontend).map(Some);
        }
        let path = self.entries[index]
            .lifecycle
            .prepare_with_existing(frontend, choice)?;
        let created = self.entries[index].lifecycle.created_worktree().cloned();
        let (_, guard) = self.after_primary_guarded(
            PrimaryWorktree {
                path: path.clone(),
                reused: created.is_none(),
                branch: Some(self.entries[index].lifecycle.branch().to_string()),
                created,
                resumed,
            },
            frontend,
        )?;
        Ok(Some((path, guard)))
    }

    /// Allocate a fresh invocation as one accepted binding list, so a race in
    /// a secondary rolls back the attempt and advances every generated name.
    fn prepare_fresh(
        &mut self,
        frontend: &mut dyn WorktreeLifecycleFrontend,
    ) -> Result<(PathBuf, PrelaunchWorktreeGuard), CommandError> {
        let mut plan = self.entries[0].lifecycle.naming.clone();
        plan.rows = self
            .entries
            .iter()
            .flat_map(|entry| entry.lifecycle.naming.rows.clone())
            .collect();
        plan.rows.sort_by_key(|row| !row.repository.is_primary);
        // Reviewed names are allocated exactly; a collision returns to the
        // review (WI 0172). Unreviewed names take the next free suffix.
        let mode = self.entries[0].lifecycle.allocation_mode;
        let allocations = super::checkout_naming::allocate_checkouts_tracked(
            &self.git,
            self.git.env(),
            plan.accept()?,
            &Default::default(),
            mode,
            frontend,
        )
        .map_err(|failure| failure.into_error_for(mode, &plan))?;
        let mut guard = PrelaunchWorktreeGuard::new(Arc::clone(&self.git), self.run_id);
        for receipt in &allocations {
            let allocation = &receipt.allocation;
            let entry = self
                .entries
                .iter_mut()
                .find(|entry| allocation.binding.as_deref() == Some(&entry.binding.to_string()))
                .expect("accepted binding allocated");
            guard.track(PrelaunchWorktree {
                binding: Some(entry.binding),
                repo_root: allocation.repo_root.clone(),
                path: allocation.worktree_path.clone(),
                branch: allocation.branch.clone(),
                origin: WorktreeOrigin::CreatedByAttempt,
                created_at_commit: allocation.base_commit.clone(),
                branch_created: receipt.created.as_ref().is_some_and(|c| c.branch_created),
            });
            entry.branch_preexisted = !receipt.created.as_ref().is_some_and(|c| c.branch_created);
            entry.lifecycle.worktree_path = allocation.worktree_path.clone();
            entry.lifecycle.branch = allocation.branch.clone();
            entry.lifecycle.created = receipt.created.clone();
            let row = &mut entry.lifecycle.naming.rows[0];
            row.existing = Some(allocation.clone());
            row.branch.value = allocation.branch.clone();
            row.leaf.value = allocation.leaf.clone();
        }
        let checkouts = self
            .entries
            .iter()
            .map(|entry| {
                let mut checkout =
                    self.checkout_for(entry, entry.lifecycle.worktree_path(), true, frontend)?;
                checkout.base = entry
                    .lifecycle
                    .created
                    .as_ref()
                    .and_then(|created| created.commit.clone());
                Ok::<_, CommandError>(checkout)
            })
            .collect::<Result<Vec<_>, _>>();
        self.checkouts = match checkouts {
            Ok(checkouts) => checkouts,
            Err(error) => {
                guard.cleanup(frontend);
                return Err(error);
            }
        };
        self.refresh_recreation();
        let primary = self
            .entries
            .iter()
            .find(|entry| entry.is_primary)
            .expect("writable primary");
        frontend.report_worktree_created(
            primary.lifecycle.worktree_path(),
            primary.lifecycle.branch(),
        );
        Ok((primary.lifecycle.worktree_path.clone(), guard))
    }

    /// Record a primary worktree that the caller prepared through its own
    /// frontend path, then prepare the secondaries (see [`Self::prepare`]).
    /// `created` is whether that preparation created a new worktree; a
    /// resumed or pre-existing primary is never removed by rollback.
    ///
    /// The checkouts are handed to the caller's run. A caller that still has
    /// prelaunch work to do uses [`Self::after_primary_guarded`] instead.
    pub fn after_primary(
        &mut self,
        primary_path: PathBuf,
        created: bool,
        sink: &mut dyn GitFrontend,
    ) -> Result<Vec<crate::data::project::RepoCheckout>, CommandError> {
        let created = match self.entries.iter().find(|e| e.is_primary) {
            Some(entry) if created => Some(CreatedWorktree {
                branch: entry.lifecycle.branch().to_string(),
                commit: self.git.head_sha(&primary_path).ok(),
                branch_created: !entry.branch_preexisted,
            }),
            _ => None,
        };
        let primary = PrimaryWorktree {
            reused: created.is_none(),
            path: primary_path,
            branch: None,
            created,
            resumed: false,
        };
        let (checkouts, guard) = self.after_primary_guarded(primary, sink)?;
        guard.transfer();
        Ok(checkouts)
    }

    /// [`Self::after_primary`], returning the guard that records every
    /// worktree this invocation created. The caller holds it until a container
    /// owns the checkouts. If a secondary cannot be prepared, what the
    /// attempt created and left unused is removed again and the rest is named.
    pub fn after_primary_guarded(
        &mut self,
        primary: PrimaryWorktree,
        sink: &mut dyn GitFrontend,
    ) -> Result<
        (
            Vec<crate::data::project::RepoCheckout>,
            PrelaunchWorktreeGuard,
        ),
        CommandError,
    > {
        let mut guard = PrelaunchWorktreeGuard::new(Arc::clone(&self.git), self.run_id);
        match self.prepare_tracked(primary, &mut guard, sink) {
            Ok(checkouts) => Ok((checkouts, guard)),
            Err(error) => {
                guard.cleanup(sink);
                Err(error)
            }
        }
    }

    fn prepare_tracked(
        &mut self,
        mut primary: PrimaryWorktree,
        guard: &mut PrelaunchWorktreeGuard,
        sink: &mut dyn GitFrontend,
    ) -> Result<Vec<crate::data::project::RepoCheckout>, CommandError> {
        self.checkouts.clear();
        // A caller may have observed the old path before an explicit Recreate.
        // Actual creation evidence wins: a recreated primary is fresh and
        // must never adopt that old run's secondary checkouts.
        if primary.created.is_some() {
            primary.reused = false;
        }
        if let Some(created) = &primary.created {
            if let Some(entry) = self.entries.iter_mut().find(|e| e.is_primary) {
                entry.branch_preexisted = !created.branch_created;
            }
        }
        let entry = self
            .entries
            .iter()
            .find(|e| e.is_primary)
            .cloned()
            .ok_or_else(|| CommandError::Other("project worktree set has no primary".into()))?;
        // A resumed run's own worktrees already existed. One that had to be
        // added again holds nothing, so it is this attempt's like any other.
        let origin = |created: bool| match (created, primary.resumed) {
            (true, _) => WorktreeOrigin::CreatedByAttempt,
            (false, true) => WorktreeOrigin::Resumed,
            (false, false) => WorktreeOrigin::PreExisting,
        };
        // Tracked first, so even a failed verification of it is covered.
        guard.track(PrelaunchWorktree {
            binding: Some(entry.binding),
            repo_root: entry.original_root.clone(),
            path: primary.path.clone(),
            branch: primary
                .created
                .as_ref()
                .map(|c| c.branch.clone())
                .or_else(|| primary.branch.clone())
                .unwrap_or_else(|| entry.lifecycle.branch().to_string()),
            origin: origin(primary.created.is_some()),
            created_at_commit: primary.created.as_ref().and_then(|c| c.commit.clone()),
            branch_created: primary.created.as_ref().is_some_and(|c| c.branch_created),
        });
        let mut primary_checkout =
            self.checkout_for(&entry, &primary.path, primary.created.is_some(), sink)?;
        if let Some(created) = &primary.created {
            primary_checkout.base.clone_from(&created.commit);
        }
        let mut prepared = vec![(entry.binding, primary_checkout)];
        let secondaries: Vec<_> = self
            .entries
            .iter()
            .filter(|e| !e.is_primary)
            .cloned()
            .collect();
        for entry in secondaries {
            match self.prepare_secondary(&entry, primary.reused, sink) {
                Ok((checkout, branch_created, lifecycle)) => {
                    if let Some(planned) =
                        self.entries.iter_mut().find(|e| e.binding == entry.binding)
                    {
                        planned.branch_preexisted = !branch_created;
                        planned.lifecycle = lifecycle;
                    }
                    let created = checkout.created_by_run;
                    guard.track(PrelaunchWorktree {
                        binding: Some(entry.binding),
                        repo_root: entry.original_root.clone(),
                        path: checkout.run_checkout.clone(),
                        branch: checkout.branch.clone(),
                        origin: origin(created),
                        created_at_commit: checkout.base.clone().filter(|_| created),
                        branch_created: created && branch_created,
                    });
                    prepared.push((entry.binding, checkout));
                }
                Err(error) => {
                    return Err(match error {
                        CommandError::WorktreeExists { .. }
                        | CommandError::CheckoutNameConflict { .. } => error,
                        CommandError::ProjectUnavailable {
                            code: ProjectErrorCode::ProjectWorktreeBranchMismatch,
                            ..
                        } => error,
                        other => CommandError::ProjectUnavailable {
                            name: entry.slug.clone(),
                            code: ProjectErrorCode::ProjectWorktreeFailed,
                            reason: format!(
                                "preparing the worktree for repository '{}' failed: {other}",
                                entry.slug
                            ),
                        },
                    });
                }
            }
        }
        // Keep project binding order.
        let mut ordered = Vec::new();
        for entry in &self.entries {
            if let Some((_, checkout)) = prepared.iter().find(|(b, _)| *b == entry.binding) {
                ordered.push(checkout.clone());
            }
        }
        self.checkouts = ordered.clone();
        self.refresh_recreation();
        Ok(ordered)
    }

    fn checkout_for(
        &self,
        entry: &ProjectWorktreeEntry,
        path: &Path,
        created: bool,
        sink: &mut dyn GitFrontend,
    ) -> Result<crate::data::project::RepoCheckout, CommandError> {
        let git_common_dir = self
            .git
            .validate_worktree_owner(&entry.original_root, path)?;
        let base = entry.lifecycle.naming.rows[0]
            .existing
            .as_ref()
            .and_then(|allocation| allocation.base_commit.clone())
            .or_else(|| self.git.head_commit_logged(path, sink).ok());
        Ok(crate::data::project::RepoCheckout {
            binding: entry.binding,
            original_root: entry.original_root.clone(),
            run_checkout: path.to_path_buf(),
            branch: entry.lifecycle.branch().to_string(),
            base,
            git_common_dir,
            created_by_run: created,
        })
    }

    /// A secondary worktree is created fresh from the repository's HEAD. An
    /// existing one is reused only when the primary was reused too (a resumed
    /// run keeps its stable checkouts); otherwise another run may own it and
    /// it is never shared.
    fn prepare_secondary(
        &self,
        entry: &ProjectWorktreeEntry,
        primary_reused: bool,
        sink: &mut dyn GitFrontend,
    ) -> Result<(crate::data::project::RepoCheckout, bool, WorktreeLifecycle), CommandError> {
        let path = entry.lifecycle.worktree_path().to_path_buf();
        if path.exists() && entry.lifecycle.naming.rows[0].existing.is_some() {
            if !primary_reused {
                return Err(CommandError::WorktreeExists {
                    path,
                    branch: entry.lifecycle.branch().to_string(),
                });
            }
            // Resume adopts only the run's own branch. A checkout switched to
            // another branch would otherwise be treated (and later published)
            // as this run's work.
            let on = self.git.try_current_branch(&path)?;
            if on.as_deref() != Some(entry.lifecycle.branch()) {
                return Err(CommandError::ProjectUnavailable {
                    name: entry.slug.clone(),
                    code: ProjectErrorCode::ProjectWorktreeBranchMismatch,
                    reason: format!(
                        "the worktree for repository '{}' at {} is on {} instead of the run branch {}; switch it back or remove it before resuming",
                        entry.slug,
                        path.display(),
                        on.as_deref().unwrap_or("a detached HEAD"),
                        entry.lifecycle.branch()
                    ),
                });
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "reusing worktree for repository '{}' at {}",
                    entry.slug,
                    path.display()
                ),
            });
            adopt_existing_worktree(&self.git, &path)?;
            return self
                .checkout_for(entry, &path, false, sink)
                .map(|c| (c, false, entry.lifecycle.clone()));
        }
        let dirty = self
            .git
            .uncommitted_files_logged(&entry.original_root, sink)?;
        if !dirty.is_empty() && !entry.lifecycle.source_status_resolved {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "repository '{}' has {} uncommitted file(s); its worktree starts from the last commit and does not include them",
                    entry.slug,
                    dirty.len()
                ),
            });
        }
        if !entry.lifecycle.source_status_resolved {
            self.git
                .nested_repositories(&entry.original_root)?
                .report(sink);
        }
        let mut lifecycle = entry.lifecycle.clone();
        let allocation = lifecycle.allocate(sink)?;
        let branch_created = lifecycle.created.as_ref().is_some_and(|c| c.branch_created);
        let creation_commit = allocation.base_commit.clone();
        let mut entry = entry.clone();
        entry.lifecycle = lifecycle;
        let path = allocation.worktree_path;
        match self.checkout_for(&entry, &path, true, sink) {
            Ok(mut checkout) => {
                checkout.base = creation_commit;
                Ok((checkout, branch_created, entry.lifecycle.clone()))
            }
            Err(error) => {
                // Created but unverifiable: its ownership or creation commit
                // cannot be proved, and another launch may already have
                // adopted or changed it. Never force-remove it; keep it and
                // name it so the user can inspect it.
                sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "kept worktree {} (branch {}): it could not be verified after it was created. Inspect it before removing it with `git worktree remove`.",
                        path.display(),
                        entry.lifecycle.branch()
                    ),
                });
                Err(error)
            }
        }
    }

    /// Name the repositories inside a kept checkout: its reported state says
    /// nothing about them.
    fn report_nested(
        &self,
        checkout: &crate::data::project::RepoCheckout,
        sink: &mut dyn GitFrontend,
    ) {
        if let Ok(nested) = self.git.nested_repositories(&checkout.run_checkout) {
            nested.report(sink);
        }
    }

    /// Inspect a checkout: uncommitted files, and commits since its base.
    fn inspect(
        &self,
        checkout: &crate::data::project::RepoCheckout,
        sink: &mut dyn GitFrontend,
    ) -> (bool, bool) {
        let dirty = self
            .git
            .uncommitted_files_logged(&checkout.run_checkout, sink)
            .map(|files| !files.is_empty())
            // Unknown state is treated as dirty: never delete what cannot be checked.
            .unwrap_or(true);
        let head = self.git.head_commit_logged(&checkout.run_checkout, sink);
        let ahead = match (&checkout.base, head) {
            (Some(base), Ok(head)) => {
                &head != base
                    // Reuse observes HEAD anew, but commits from the earlier
                    // invocation still need reporting until integrated into
                    // the source checkout. This never grants cleanup ownership.
                    || (!checkout.created_by_run
                        && !self.git.is_merged_into_head(&checkout.original_root, &head))
            }
            _ => true,
        };
        (dirty, ahead)
    }

    /// Remove the checkouts this attempt created that are still unused
    /// (clean, no new commits). Everything else is kept and returned.
    pub fn rollback(
        &self,
        checkouts: &[crate::data::project::RepoCheckout],
        sink: &mut dyn GitFrontend,
    ) -> Vec<RetainedCheckout> {
        self.rollback_outcome(checkouts, sink).retained
    }

    fn rollback_outcome(
        &self,
        checkouts: &[crate::data::project::RepoCheckout],
        sink: &mut dyn GitFrontend,
    ) -> ProjectFinalizeOutcome {
        // Share prelaunch cleanup's ownership checks, adoption lock, non-force
        // removal and expected-old-value branch deletion. A force-remove after
        // inspection can discard an edit made by a concurrent writer.
        let mut guard = PrelaunchWorktreeGuard::new(Arc::clone(&self.git), self.run_id);
        for checkout in checkouts {
            let entry = self.entries.iter().find(|e| e.binding == checkout.binding);
            guard.track(PrelaunchWorktree {
                binding: Some(checkout.binding),
                repo_root: checkout.original_root.clone(),
                path: checkout.run_checkout.clone(),
                branch: checkout.branch.clone(),
                origin: if checkout.created_by_run && entry.is_some() {
                    WorktreeOrigin::CreatedByAttempt
                } else {
                    WorktreeOrigin::PreExisting
                },
                created_at_commit: checkout.base.clone(),
                branch_created: entry.is_some_and(|e| !e.branch_preexisted),
            });
        }
        let report = guard.cleanup(sink);
        let mut outcome = ProjectFinalizeOutcome::default();
        for checkout in checkouts {
            if report.entries.iter().any(|entry| {
                entry.path == checkout.run_checkout
                    && entry.result == WorktreeCleanupResult::Removed
            }) {
                outcome.removed.push(checkout.binding);
            } else if checkout.run_checkout.exists() {
                // Cleanup named them already if they are why it was kept.
                if !report.entries.iter().any(|entry| {
                    entry.path == checkout.run_checkout
                        && entry.result
                            == WorktreeCleanupResult::Retained {
                                reason: WorktreeRetainReason::NotChecked,
                            }
                }) {
                    self.report_nested(checkout, sink);
                }
                let (dirty, ahead) = self.inspect(checkout, sink);
                outcome.retained.push(RetainedCheckout {
                    slug: self
                        .entries
                        .iter()
                        .find(|e| e.binding == checkout.binding)
                        .map(|e| e.slug.clone())
                        .unwrap_or_default(),
                    path: checkout.run_checkout.clone(),
                    branch: self
                        .git
                        .current_branch(&checkout.run_checkout)
                        .unwrap_or_else(|| checkout.branch.clone()),
                    dirty,
                    ahead,
                    head: self.git.head_sha(&checkout.run_checkout).ok(),
                });
            } else {
                // The directory is gone but cleanup did not finish (for
                // example its branch could not be deleted). Report it as
                // removed, naming what was kept, never as "no publication".
                outcome.removed.push(checkout.binding);
                sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "worktree {} was removed but its branch {} was kept; delete it with `git branch -d` after review",
                        checkout.run_checkout.display(),
                        checkout.branch
                    ),
                });
            }
        }
        outcome
    }

    /// Observe a primary that its ordinary finalization kept. Never remove it
    /// or infer a publication result from a secondary repository.
    pub(crate) fn retained_checkouts(
        &self,
        include_secondaries: bool,
        sink: &mut dyn GitFrontend,
    ) -> Vec<RetainedCheckout> {
        self.checkouts
            .iter()
            .filter_map(|checkout| {
                let entry = self.entries.iter().find(|e| {
                    e.binding == checkout.binding && (e.is_primary || include_secondaries)
                })?;
                if !checkout.run_checkout.exists() {
                    return None;
                }
                self.report_nested(checkout, sink);
                let (dirty, ahead) = self.inspect(checkout, sink);
                Some(RetainedCheckout {
                    slug: entry.slug.clone(),
                    path: checkout.run_checkout.clone(),
                    branch: self
                        .git
                        .current_branch(&checkout.run_checkout)
                        .unwrap_or_else(|| checkout.branch.clone()),
                    dirty,
                    ahead,
                    head: self.git.head_sha(&checkout.run_checkout).ok(),
                })
            })
            .collect()
    }

    /// End-of-run report for secondary checkouts. Automatic merge/push/PR is
    /// the primary's [`WorktreeLifecycle::finalize`] only; secondaries are
    /// never merged or pushed here. An unused secondary created by
    /// this run (clean, no commits) is removed; every other one is reported
    /// with its location so its changes can be published explicitly.
    pub fn finalize_secondaries(&self, sink: &mut dyn GitFrontend) -> ProjectFinalizeOutcome {
        self.finalize_secondaries_retaining(&[], sink)
    }

    /// Explicitly requested publication keeps its checkout, including a
    /// denied or uncertain action with an unchanged head, for safe retry.
    pub fn finalize_secondaries_retaining(
        &self,
        requested: &[crate::data::project::RepoBindingId],
        sink: &mut dyn GitFrontend,
    ) -> ProjectFinalizeOutcome {
        let secondaries: Vec<_> = self
            .checkouts
            .iter()
            .filter(|c| {
                self.entries
                    .iter()
                    .any(|e| e.binding == c.binding && !e.is_primary)
            })
            .cloned()
            .collect();
        let unused: Vec<_> = secondaries
            .iter()
            .filter(|c| !requested.contains(&c.binding))
            .cloned()
            .collect();
        let ProjectFinalizeOutcome {
            mut retained,
            removed,
        } = self.rollback_outcome(&unused, sink);
        for checkout in secondaries
            .iter()
            .filter(|c| requested.contains(&c.binding))
        {
            if !checkout.run_checkout.exists() {
                continue;
            }
            self.report_nested(checkout, sink);
            let (dirty, ahead) = self.inspect(checkout, sink);
            retained.push(RetainedCheckout {
                slug: self
                    .entries
                    .iter()
                    .find(|e| e.binding == checkout.binding)
                    .map(|e| e.slug.clone())
                    .unwrap_or_default(),
                path: checkout.run_checkout.clone(),
                branch: self
                    .git
                    .current_branch(&checkout.run_checkout)
                    .unwrap_or_else(|| checkout.branch.clone()),
                dirty,
                ahead,
                head: self.git.head_sha(&checkout.run_checkout).ok(),
            });
        }
        ProjectFinalizeOutcome { retained, removed }
    }
}

#[cfg(test)]
mod tests;
