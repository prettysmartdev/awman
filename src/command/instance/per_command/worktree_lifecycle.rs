//! `WorktreeLifecycleFrontend` impl for the instance host (TUI and relayed
//! CLI). Every question is a Layer 2 prompt (`command::prompts`)
//! drawn by `pick_from_keyed_prompt`; a relayed headless CLI answers from its
//! profile instead.

use std::path::Path;

use crate::command::commands::worktree_lifecycle::{
    DirtyMergeTargetChoice, DirtyMergeTargetDecision, ExistingWorktreeDecision, MergeFailure,
    PostWorkflowWorktreeAction, PostWorkflowWorktreePrompt, PreWorktreeChoice, PreWorktreeDecision,
    WorktreeLifecycleFrontend, WorktreeMergeMode,
};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::command::prompts;
use crate::data::message::UserMessageSink;

impl WorktreeLifecycleFrontend for InstanceCommandFrontend {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        repository: &std::path::Path,
        files: &[String],
        suggested_message: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.pre_worktree_uncommitted_files(suggested_message));
        }
        let choice =
            self.pick_from_keyed_prompt(&prompts::pre_worktree_uncommitted(repository, files))?;
        let message = match choice {
            PreWorktreeChoice::Commit => {
                self.ask_text_prompt(&prompts::commit_message(suggested_message))?
            }
            _ => None,
        };
        Ok(choice.decide(message))
    }

    fn ask_existing_worktree(
        &mut self,
        path: &Path,
        branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.existing_worktree());
        }
        self.pick_from_keyed_prompt(&prompts::existing_worktree(path, branch))
    }

    fn report_worktree_resumed(&mut self, path: &Path, _branch: &str) {
        // The lifecycle returns early on Resume without calling
        // report_worktree_created, so publish the path here so the
        // bottom-bar context line shows "Worktree" immediately.
        self.workflow.set_worktree_path(Some(path.to_path_buf()));
    }

    fn report_worktree_created(&mut self, path: &Path, branch: &str) {
        self.workflow.set_worktree_path(Some(path.to_path_buf()));
        self.messages.info(format!(
            "Created worktree at {} on branch {}",
            path.display(),
            branch
        ));
    }

    fn ask_post_workflow_action(
        &mut self,
        prompt: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.post_workflow_action(prompt));
        }
        self.pick_from_keyed_prompt(&prompts::post_workflow_action(prompt))
    }

    /// A dismissed message box commits nothing.
    fn ask_worktree_commit_before_merge(
        &mut self,
        branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<Option<String>, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.worktree_commit_before_merge(suggested_message));
        }
        if !self.pick_from_keyed_prompt(&prompts::worktree_commit_before_merge(branch, files))? {
            return Ok(None);
        }
        self.ask_text_prompt(&prompts::commit_message(suggested_message))
    }

    fn ask_merge_mode(&mut self, branch: &str) -> Result<WorktreeMergeMode, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.merge_mode());
        }
        self.pick_from_keyed_prompt(&prompts::merge_mode(branch))
    }

    fn ask_dirty_merge_target(
        &mut self,
        target_branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.dirty_merge_target());
        }
        let choice =
            self.pick_from_keyed_prompt(&prompts::dirty_merge_target(target_branch, files))?;
        let message = match choice {
            DirtyMergeTargetChoice::Commit => {
                self.ask_text_prompt(&prompts::commit_message(suggested_message))?
            }
            _ => None,
        };
        Ok(choice.decide(message))
    }

    fn ask_launch_merge_fix_agent(&mut self, failure: &MergeFailure) -> Result<bool, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.launch_merge_fix_agent());
        }
        self.pick_from_keyed_prompt(&prompts::merge_fix_launch(failure))
    }

    fn confirm_worktree_cleanup(
        &mut self,
        branch: &str,
        path: &Path,
    ) -> Result<bool, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.confirm_worktree_cleanup());
        }
        self.pick_from_keyed_prompt(&prompts::worktree_cleanup(branch, path))
    }

    fn report_merge_conflict(&mut self, branch: &str, worktree_path: &Path, _git_root: &Path) {
        self.messages.error_msg(format!(
            "Merge conflict on branch '{}'. Resolve manually in {}",
            branch,
            worktree_path.display()
        ));
    }

    fn report_worktree_discarded(&mut self, branch: &str) {
        self.workflow.set_worktree_path(None);
        self.messages
            .info(format!("Worktree for branch '{branch}' discarded"));
    }

    fn report_worktree_kept(&mut self, path: &Path, branch: &str) {
        self.workflow.set_worktree_path(None);
        self.messages.info(format!(
            "Worktree kept at {} (branch: {branch})",
            path.display()
        ));
    }
}
