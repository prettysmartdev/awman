//! The worktree lifecycle's questions: before a worktree is created, and
//! when a workflow's worktree is merged back.
//!
//! Every frontend renders these and maps a key back to the value, so the
//! same key means the same answer in the local CLI, a relayed CLI, the TUI
//! and the web. Each dismissal is the answer that changes nothing that cannot
//! be redone: resume a worktree, keep it, leave its branch, abort.

use std::path::Path;

use crate::command::commands::worktree_lifecycle::{
    DirtyMergeTargetChoice, ExistingWorktreeDecision, MergeFailure, PostWorkflowWorktreeAction,
    PostWorkflowWorktreePrompt, PreWorktreeChoice, WorktreeMergeMode,
    MERGE_FIX_PROMPT_OUTPUT_LINES,
};
use crate::data::prompt::{Choice, Prompt, TextPrompt};

/// At most ten files, then a count of the rest.
fn file_list(files: &[String]) -> String {
    let mut list = files
        .iter()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if files.len() > 10 {
        list.push_str(&format!("\n... and {} more", files.len() - 10));
    }
    list
}

/// The repository has uncommitted files and a worktree is about to be
/// created from its HEAD. `default_on_dismiss` is `Abort`: walking away
/// creates nothing and commits nothing.
pub fn pre_worktree_uncommitted(repository: &Path, files: &[String]) -> Prompt<PreWorktreeChoice> {
    Prompt::new(
        "Uncommitted files",
        format!(
            "Repository: {}\n\n{} uncommitted file(s):\n\n{}\n\nCommit first includes these \
             changes in a new worktree. Use last commit leaves them in this checkout.",
            repository.display(),
            files.len(),
            file_list(files)
        ),
        vec![
            Choice::new('c', "Commit first", PreWorktreeChoice::Commit),
            Choice::new('u', "Use last commit", PreWorktreeChoice::UseLastCommit),
            Choice::new('a', "Abort", PreWorktreeChoice::Abort),
        ],
        Some(PreWorktreeChoice::Abort),
    )
}

/// The message for a commit awman makes on the user's behalf. An empty
/// answer keeps `suggested`; a dismissed one commits nothing.
pub fn commit_message(suggested: &str) -> TextPrompt {
    TextPrompt::new(
        "Commit message",
        "Commit message (empty keeps the suggestion; Esc commits nothing):",
        Some(suggested.to_string()),
    )
}

/// A worktree for this run already exists. `default_on_dismiss` is
/// `Resume`: walking away keeps the worktree and its branch as they are.
pub fn existing_worktree(path: &Path, branch: &str) -> Prompt<ExistingWorktreeDecision> {
    Prompt::new(
        "Existing worktree",
        format!(
            "Worktree exists at {path} (branch: {branch}).\n\nResume keeps it as it is. \
             Recreate deletes the worktree and the branch '{branch}' with all of its commits, \
             then starts from the current HEAD. For a named project, Recreate applies to this \
             run's worktrees and branches in every bound repository.",
            path = path.display(),
        ),
        vec![
            Choice::new('r', "Resume", ExistingWorktreeDecision::Resume),
            Choice::new(
                'n',
                "Recreate (discard branch and commits)",
                ExistingWorktreeDecision::Recreate,
            ),
        ],
        Some(ExistingWorktreeDecision::Resume),
    )
}

/// What to do with a workflow's worktree once it ends. The wording is the
/// command layer's `PostWorkflowWorktreePrompt`; `default_on_dismiss` is
/// `Keep`.
pub fn post_workflow_action(
    prompt: &PostWorkflowWorktreePrompt,
) -> Prompt<PostWorkflowWorktreeAction> {
    Prompt::new(
        prompt.title.clone(),
        prompt.body.clone(),
        vec![
            Choice::new(
                'm',
                prompt.merge_label.clone(),
                PostWorkflowWorktreeAction::Merge,
            ),
            Choice::new(
                'd',
                prompt.discard_label.clone(),
                PostWorkflowWorktreeAction::Discard,
            ),
            Choice::new(
                'k',
                prompt.keep_label.clone(),
                PostWorkflowWorktreeAction::Keep,
            ),
        ],
        Some(PostWorkflowWorktreeAction::Keep),
    )
}

/// How a worktree branch is merged. `default_on_dismiss` is `LeaveBranch`.
pub fn merge_mode(branch: &str) -> Prompt<WorktreeMergeMode> {
    Prompt::new(
        "Merge mode",
        format!("How should branch '{branch}' be merged into the main branch?"),
        vec![
            Choice::new('m', "Merge (no squash)", WorktreeMergeMode::Merge),
            Choice::new('s', "Squash", WorktreeMergeMode::Squash),
            Choice::new('l', "Leave branch alone", WorktreeMergeMode::LeaveBranch),
        ],
        Some(WorktreeMergeMode::LeaveBranch),
    )
}

/// The worktree has uncommitted files before its merge. `true` asks for a
/// [`commit_message`] and commits them; `default_on_dismiss` is `false`:
/// walking away commits nothing.
pub fn worktree_commit_before_merge(branch: &str, files: &[String]) -> Prompt<bool> {
    Prompt::new(
        "Commit before merge?",
        format!(
            "The worktree for '{branch}' has {} uncommitted file(s):\n\n{}\n\nCommit them to \
             the branch before it is merged?",
            files.len(),
            file_list(files)
        ),
        vec![
            Choice::new('y', "Commit them first", true),
            Choice::new('n', "Merge without them", false),
        ],
        Some(false),
    )
}

/// The merge target has uncommitted changes. `default_on_dismiss` is
/// `Abort`: walking away merges nothing.
pub fn dirty_merge_target(target_branch: &str, files: &[String]) -> Prompt<DirtyMergeTargetChoice> {
    Prompt::new(
        "Merge target has uncommitted changes",
        format!(
            "'{target_branch}' has {} uncommitted file(s); merging into it now could overwrite \
             or mix in your edits:\n\n{}",
            files.len(),
            file_list(files)
        ),
        vec![
            Choice::new('c', "Commit first", DirtyMergeTargetChoice::Commit),
            Choice::new('s', "Stash", DirtyMergeTargetChoice::Stash),
            Choice::new('a', "Abort", DirtyMergeTargetChoice::Abort),
        ],
        Some(DirtyMergeTargetChoice::Abort),
    )
}

/// A merge-back failed. `default_on_dismiss` is `false`: the worktree is
/// kept and the merge is left for the user.
pub fn merge_fix_launch(failure: &MergeFailure) -> Prompt<bool> {
    Prompt::new(
        "Launch an agent to fix the merge?",
        failure.prompt_body(MERGE_FIX_PROMPT_OUTPUT_LINES),
        vec![
            Choice::new('y', "Launch an agent to fix it", true),
            Choice::new('n', "Keep the worktree; I will fix it", false),
        ],
        Some(false),
    )
}

/// After a merge: delete the worktree and its branch. `default_on_dismiss`
/// is `false`: walking away keeps both.
pub fn worktree_cleanup(branch: &str, path: &Path) -> Prompt<bool> {
    Prompt::new(
        "Clean up worktree?",
        format!(
            "Delete worktree at {} and branch '{branch}'?",
            path.display()
        ),
        vec![
            Choice::new('y', "Delete them", true),
            Choice::new('n', "Keep them", false),
        ],
        Some(false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each question's dismissal is its safe answer, and is one of its own
    /// choices (so every frontend can name what Esc does).
    #[test]
    fn every_worktree_question_dismisses_to_a_choice_it_offers() {
        let files = vec!["a.rs".to_string()];
        fn named<D: PartialEq>(prompt: &Prompt<D>) -> bool {
            prompt
                .default_on_dismiss
                .as_ref()
                .is_some_and(|d| prompt.choices.iter().any(|c| &c.value == d))
        }
        let path = Path::new("/r/.awman/worktrees/x");
        assert_eq!(
            pre_worktree_uncommitted(path, &files).default_on_dismiss,
            Some(PreWorktreeChoice::Abort)
        );
        assert!(named(&pre_worktree_uncommitted(path, &files)));
        assert_eq!(
            existing_worktree(path, "b").default_on_dismiss,
            Some(ExistingWorktreeDecision::Resume)
        );
        assert!(named(&existing_worktree(path, "b")));
        assert_eq!(
            merge_mode("b").default_on_dismiss,
            Some(WorktreeMergeMode::LeaveBranch)
        );
        assert!(named(&merge_mode("b")));
        assert!(named(&worktree_commit_before_merge("b", &files)));
        assert!(named(&dirty_merge_target("main", &files)));
        assert!(named(&worktree_cleanup("b", path)));
        assert_eq!(
            dirty_merge_target("main", &files).default_on_dismiss,
            Some(DirtyMergeTargetChoice::Abort)
        );
    }

    /// Only a submitted message commits; an empty one keeps the suggestion.
    #[test]
    fn a_commit_needs_a_submitted_message() {
        let prompt = commit_message("Implement x");
        assert_eq!(prompt.resolve("  ").as_deref(), Some("Implement x"));
        assert_eq!(prompt.resolve(" fix ").as_deref(), Some("fix"));
        assert_eq!(
            PreWorktreeChoice::Commit.decide(None),
            crate::command::commands::worktree_lifecycle::PreWorktreeDecision::Abort
        );
        assert_eq!(
            DirtyMergeTargetChoice::Commit.decide(None),
            crate::command::commands::worktree_lifecycle::DirtyMergeTargetDecision::Abort
        );
    }
}
