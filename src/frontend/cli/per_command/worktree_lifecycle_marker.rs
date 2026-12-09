//! `WorktreeLifecycleFrontend` impl for the CLI.
//!
//! Every question is a Layer 2 prompt (`command::prompts`) read through
//! `pick_from_prompt`, so a key means the same answer here as in the TUI and
//! a relayed CLI. A run that cannot ask returns the CLI profile's answers
//! from `src/command/headless.rs`.

use std::path::Path;

use crate::command::commands::worktree_lifecycle::{
    DirtyMergeTargetChoice, DirtyMergeTargetDecision, ExistingWorktreeDecision, MergeFailure,
    PostWorkflowWorktreeAction, PostWorkflowWorktreePrompt, PreWorktreeChoice, PreWorktreeDecision,
    WorktreeLifecycleFrontend, WorktreeMergeMode,
};
use crate::command::error::CommandError;
use crate::command::prompts;
use crate::data::message::UserMessageSink;

use crate::frontend::cli::command_frontend::CliFrontend;

impl WorktreeLifecycleFrontend for CliFrontend {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        repository: &std::path::Path,
        files: &[String],
        suggested_message: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        if self.non_interactive {
            return Ok(self
                .headless
                .pre_worktree_uncommitted_files(suggested_message));
        }
        let choice =
            self.pick_from_prompt(&prompts::pre_worktree_uncommitted(repository, files))?;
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
        if self.non_interactive {
            return Ok(self.headless.existing_worktree());
        }
        self.pick_from_prompt(&prompts::existing_worktree(path, branch))
    }

    fn existing_worktree_after_resume(
        &mut self,
        _path: &Path,
        _branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        // A confirmed resume is not asked twice; a piped run answers from
        // its profile like every other headless host.
        if self.non_interactive {
            return Ok(self.headless.existing_worktree());
        }
        Ok(ExistingWorktreeDecision::Resume)
    }

    fn report_worktree_created(&mut self, path: &Path, branch: &str) {
        self.messages
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Info,
                text: format!("worktree created at {} on branch {branch}", path.display()),
            });
    }

    fn ask_post_workflow_action(
        &mut self,
        prompt: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.post_workflow_action(prompt));
        }
        self.pick_from_prompt(&prompts::post_workflow_action(prompt))
    }

    /// A dismissed message (Esc, or the end of input) commits nothing.
    fn ask_worktree_commit_before_merge(
        &mut self,
        branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<Option<String>, CommandError> {
        if self.non_interactive {
            return Ok(self
                .headless
                .worktree_commit_before_merge(suggested_message));
        }
        if !self.pick_from_prompt(&prompts::worktree_commit_before_merge(branch, files))? {
            return Ok(None);
        }
        self.ask_text_prompt(&prompts::commit_message(suggested_message))
    }

    fn ask_merge_mode(&mut self, branch: &str) -> Result<WorktreeMergeMode, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.merge_mode());
        }
        self.pick_from_prompt(&prompts::merge_mode(branch))
    }

    fn ask_dirty_merge_target(
        &mut self,
        target_branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.dirty_merge_target());
        }
        let choice = self.pick_from_prompt(&prompts::dirty_merge_target(target_branch, files))?;
        let message = match choice {
            DirtyMergeTargetChoice::Commit => {
                self.ask_text_prompt(&prompts::commit_message(suggested_message))?
            }
            _ => None,
        };
        Ok(choice.decide(message))
    }

    fn ask_launch_merge_fix_agent(&mut self, failure: &MergeFailure) -> Result<bool, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.launch_merge_fix_agent());
        }
        self.pick_from_prompt(&prompts::merge_fix_launch(failure))
    }

    fn confirm_worktree_cleanup(
        &mut self,
        branch: &str,
        path: &Path,
    ) -> Result<bool, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.confirm_worktree_cleanup());
        }
        self.pick_from_prompt(&prompts::worktree_cleanup(branch, path))
    }

    fn report_merge_conflict(&mut self, branch: &str, worktree_path: &Path, git_root: &Path) {
        self.messages
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Error,
                text: format!(
                    "merge conflict on {branch} (worktree {}, git root {})",
                    worktree_path.display(),
                    git_root.display()
                ),
            });
    }

    fn report_worktree_discarded(&mut self, branch: &str) {
        self.messages
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Info,
                text: format!("worktree for {branch} discarded"),
            });
    }

    fn report_worktree_kept(&mut self, path: &Path, branch: &str) {
        self.messages
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Info,
                text: format!("worktree for {branch} kept at {}", path.display()),
            });
    }
}
