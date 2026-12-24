//! Discarding a checkout whose directory Git cannot delete by itself.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

use super::*;
use crate::command::commands::checkout_naming::{allocate_unattended, CheckoutNameInputs};
use crate::data::checkout_allocation::{CheckoutAllocation, CheckoutAllocationStore};
use crate::data::config::env::EnvSnapshot;

/// Chooses Discard and records what it was told.
#[derive(Default)]
struct Discarding {
    discarded: Vec<String>,
}

impl UserMessageSink for Discarding {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl GitFrontend for Discarding {}
impl WorktreeLifecycleFrontend for Discarding {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        _: &Path,
        _: &[String],
        _: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        unreachable!()
    }
    fn ask_existing_worktree(
        &mut self,
        _: &Path,
        _: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        unreachable!()
    }
    fn report_worktree_created(&mut self, _: &Path, _: &str) {}
    fn ask_post_workflow_action(
        &mut self,
        _: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError> {
        Ok(PostWorkflowWorktreeAction::Discard)
    }
    fn ask_worktree_commit_before_merge(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<Option<String>, CommandError> {
        unreachable!()
    }
    fn ask_merge_mode(&mut self, _: &str) -> Result<WorktreeMergeMode, CommandError> {
        unreachable!()
    }
    fn ask_dirty_merge_target(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        unreachable!()
    }
    fn ask_launch_merge_fix_agent(&mut self, _: &MergeFailure) -> Result<bool, CommandError> {
        unreachable!()
    }
    fn confirm_worktree_cleanup(&mut self, _: &str, _: &Path) -> Result<bool, CommandError> {
        unreachable!()
    }
    fn report_merge_conflict(&mut self, _: &str, _: &Path, _: &Path) {}
    fn report_worktree_discarded(&mut self, branch: &str) {
        self.discarded.push(branch.into());
    }
    fn report_worktree_kept(&mut self, _: &Path, _: &str) {}
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

struct Checkout {
    git: Arc<GitEngine>,
    records: CheckoutAllocationStore,
    allocation: CheckoutAllocation,
}

impl Checkout {
    fn new(s: &TestSandbox, repo: &Path) -> Self {
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let git = Arc::new(GitEngine::with_env(env.clone()));
        let inputs = CheckoutNameInputs::workflow(None, Path::new("wf.toml"), Default::default())
            .single_repository(repo.to_path_buf());
        let allocation = allocate_unattended(
            &git,
            &env,
            inputs,
            &Default::default(),
            &mut Discarding::default(),
        )
        .unwrap()
        .remove(0);
        Self {
            records: CheckoutAllocationStore::from_env(&env).unwrap(),
            git,
            allocation,
        }
    }

    fn discard(&self, frontend: &mut Discarding) -> Result<FinalizeOutcome, CommandError> {
        WorktreeLifecycle::from_allocation(self.git.clone(), &self.allocation)?.finalize(
            frontend,
            false,
            FinalizePolicy::default(),
        )
    }

    /// (registered, directory, branch, allocation record)
    fn left(&self) -> (bool, bool, bool, bool) {
        let a = &self.allocation;
        (
            self.git
                .registers_worktree(&a.repo_root, &a.worktree_path)
                .unwrap(),
            a.worktree_path.exists(),
            self.git.try_branch_exists(&a.repo_root, &a.branch).unwrap(),
            self.records.load(&a.repo_root, &a.owner).unwrap().is_some(),
        )
    }
}

#[test]
fn discarding_a_checkout_with_a_read_only_tree_leaves_nothing() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::discarding_a_checkout_with_a_read_only_tree_leaves_nothing",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    assert_eq!(checkout.left(), (true, true, true, true));
    let cache = checkout.allocation.worktree_path.join("cache");
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("dep"), "x").unwrap();
    set_mode(&cache, 0o555);

    let mut frontend = Discarding::default();
    checkout.discard(&mut frontend).unwrap();

    assert_eq!(checkout.left(), (false, false, false, false));
    assert_eq!(
        frontend.discarded,
        std::slice::from_ref(&checkout.allocation.branch)
    );
}

#[test]
fn a_discard_that_leaves_the_directory_is_an_error_and_keeps_the_record() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_discard_that_leaves_the_directory_is_an_error_and_keeps_the_record",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    let path = checkout.allocation.worktree_path.clone();
    let parent = path.parent().unwrap();
    set_mode(parent, 0o555);

    let mut frontend = Discarding::default();
    let result = checkout.discard(&mut frontend);
    set_mode(parent, 0o755);

    let Err(error) = result else {
        panic!("an incomplete teardown was reported as done");
    };
    let error = error.to_string();
    assert!(error.contains(&path.display().to_string()), "{error}");
    assert!(error.contains("was deleted"), "{error}");
    assert!(frontend.discarded.is_empty());
    assert_eq!(checkout.left(), (false, true, false, true));
}
