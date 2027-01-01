//! Discarding a checkout whose directory Git cannot delete by itself.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use awman_test_support::fixtures::{ReadOnlyDir, RepoBuilder};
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
    // Nothing can be unlinked from the parent, by root either.
    let held = ReadOnlyDir::new(path.parent().unwrap());

    let mut frontend = Discarding::default();
    let result = checkout.discard(&mut frontend);
    held.restore();

    let Err(error) = result else {
        panic!("an incomplete teardown was reported as done");
    };
    let error = error.to_string();
    assert!(error.contains(&path.display().to_string()), "{error}");
    assert!(error.contains("was deleted"), "{error}");
    assert!(frontend.discarded.is_empty());
    assert_eq!(checkout.left(), (false, true, false, true));
}

/// Answers every question of a finished run and records what it was told.
struct Answering {
    action: PostWorkflowWorktreeAction,
    target: DirtyMergeTargetDecision,
    target_asked: usize,
    mode: WorktreeMergeMode,
    /// Whether to commit what is uncommitted, and how often that was asked.
    commit: bool,
    commit_asked: usize,
    warnings: Vec<String>,
    errors: Vec<String>,
    kept: usize,
    discarded: usize,
    cleanup_asked: usize,
}

impl Answering {
    fn new(action: PostWorkflowWorktreeAction) -> Self {
        Self {
            action,
            target: DirtyMergeTargetDecision::Stash,
            target_asked: 0,
            mode: WorktreeMergeMode::Merge,
            commit: false,
            commit_asked: 0,
            warnings: vec![],
            errors: vec![],
            kept: 0,
            discarded: 0,
            cleanup_asked: 0,
        }
    }

    fn warned(&self, start: &str) -> bool {
        self.warnings.iter().any(|text| text.starts_with(start))
    }
}

impl UserMessageSink for Answering {
    fn write_message(&mut self, message: UserMessage) {
        match message.level {
            MessageLevel::Warning => self.warnings.push(message.text),
            MessageLevel::Error => self.errors.push(message.text),
            _ => {}
        }
    }
    fn replay_queued(&mut self) {}
}
impl GitFrontend for Answering {}
impl WorktreeLifecycleFrontend for Answering {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        _: &Path,
        _: &[String],
        _: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        assert!(self.commit);
        self.commit_asked += 1;
        Ok(PreWorktreeDecision::Commit {
            message: "before".into(),
        })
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
        Ok(self.action)
    }
    fn ask_worktree_commit_before_merge(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<Option<String>, CommandError> {
        self.commit_asked += 1;
        Ok(self.commit.then(|| "work".into()))
    }
    fn ask_merge_mode(&mut self, _: &str) -> Result<WorktreeMergeMode, CommandError> {
        Ok(self.mode)
    }
    fn ask_dirty_merge_target(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        self.target_asked += 1;
        Ok(self.target.clone())
    }
    fn ask_launch_merge_fix_agent(&mut self, _: &MergeFailure) -> Result<bool, CommandError> {
        Ok(false)
    }
    fn confirm_worktree_cleanup(&mut self, _: &str, _: &Path) -> Result<bool, CommandError> {
        self.cleanup_asked += 1;
        Ok(true)
    }
    fn report_merge_conflict(&mut self, _: &str, _: &Path, _: &Path) {}
    fn report_worktree_discarded(&mut self, _: &str) {
        self.discarded += 1;
    }
    fn report_worktree_kept(&mut self, _: &Path, _: &str) {
        self.kept += 1;
    }
}

impl Checkout {
    fn finish(&self, frontend: &mut Answering) -> Result<FinalizeOutcome, CommandError> {
        WorktreeLifecycle::from_allocation(self.git.clone(), &self.allocation)?.finalize(
            frontend,
            false,
            FinalizePolicy::default(),
        )
    }

    /// Commit `b` on the worktree's branch.
    fn commit(&self) {
        std::fs::write(self.allocation.worktree_path.join("b"), "b").unwrap();
        self.git
            .commit_all_logged(
                &self.allocation.worktree_path,
                "work",
                &mut Discarding::default(),
            )
            .unwrap();
    }
}

const KEPT: (bool, bool, bool, bool) = (true, true, true, true);

/// A repository whose submodule directory is populated in its worktree only.
fn with_submodule(s: &TestSandbox) -> (awman_test_support::fixtures::Repo<'_>, Checkout) {
    let repo = RepoBuilder::new(s, "app").file("a", "a").init();
    let sub = RepoBuilder::at(s, repo.path().join("sub"))
        .file("f", "f")
        .init();
    repo.commit("record sub");
    std::fs::remove_dir_all(sub.path()).unwrap();
    std::fs::create_dir(sub.path()).unwrap();
    let checkout = Checkout::new(s, repo.path());
    checkout.commit();
    // As `git submodule update --init` leaves it: the same content, date and
    // author give the recorded commit, so the worktree is clean.
    RepoBuilder::at(s, checkout.allocation.worktree_path.join("sub"))
        .file("f", "f")
        .init();
    (repo, checkout)
}

#[test]
fn a_worktree_with_a_populated_submodule_is_kept() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_worktree_with_a_populated_submodule_is_kept",
    ));
    let (repo, checkout) = with_submodule(&s);
    for action in [
        PostWorkflowWorktreeAction::Discard,
        PostWorkflowWorktreeAction::Merge,
    ] {
        let mut frontend = Answering::new(action);
        assert_eq!(
            checkout.finish(&mut frontend).unwrap(),
            FinalizeOutcome::Done
        );
        assert_eq!(checkout.left(), KEPT, "{action:?}");
        assert_eq!((frontend.kept, frontend.discarded), (1, 0), "{action:?}");
        assert_eq!(frontend.cleanup_asked, 0, "{action:?}");
        assert!(
            frontend.warned("sub: awman did not check inside"),
            "{action:?}: {:?}",
            frontend.warnings
        );
        assert!(frontend.warned("worktree kept at "), "{action:?}");
    }
    assert!(repo.path().join("b").exists(), "the merge itself was done");
}

#[test]
fn a_merged_worktree_without_nested_repositories_is_removed_without_warnings() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_merged_worktree_without_nested_repositories_is_removed_without_warnings",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    checkout.commit();
    repo.write("a", "local");

    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    checkout.finish(&mut frontend).unwrap();

    assert_eq!(checkout.left(), (false, false, false, false));
    assert_eq!((frontend.cleanup_asked, frontend.discarded), (1, 1));
    assert!(frontend.warnings.is_empty(), "{:?}", frontend.warnings);
    assert!(repo.path().join("b").exists());
    assert_ne!(repo.git(&["stash", "list"]), "");
}

#[test]
fn a_merge_target_with_a_nested_repository_is_not_stashed() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_merge_target_with_a_nested_repository_is_not_stashed",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    checkout.commit();
    RepoBuilder::at(&s, repo.path().join("sub"))
        .file("f", "f")
        .init();
    repo.write("a", "local");

    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    let error = checkout.finish(&mut frontend).unwrap_err();

    assert!(
        matches!(error, CommandError::MergeTargetDirty { .. }),
        "{error}"
    );
    assert!(
        frontend.errors[0].contains("yourself, then merge again"),
        "{:?}",
        frontend.errors
    );
    assert!(frontend.warned("sub: awman did not check inside"));
    assert_eq!((checkout.left(), frontend.kept), (KEPT, 1));
    assert_eq!(repo.git(&["stash", "list"]), "");
    assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"local");
    assert!(!repo.path().join("b").exists());
}

#[test]
fn a_merge_that_asks_for_a_signature_check_changes_nothing() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_merge_that_asks_for_a_signature_check_changes_nothing",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    checkout.commit();
    repo.git(&["config", "merge.verifySignatures", "true"]);
    repo.write("a", "local");

    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    let error = checkout.finish(&mut frontend).unwrap_err().to_string();

    assert!(error.contains("merge.verifySignatures"), "{error}");
    assert_eq!((checkout.left(), frontend.kept), (KEPT, 1));
    assert_eq!(repo.git(&["stash", "list"]), "", "not stashed for nothing");
    assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"local");
    assert!(!repo.path().join("b").exists());
}

/// The user sees `?? nest/`, chooses to commit, and there is nothing that
/// awman commits: neither a new worktree nor the merge fails for that.
#[test]
fn a_commit_that_only_leaves_something_out_does_not_stop_the_run() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_commit_that_only_leaves_something_out_does_not_stop_the_run",
    ));
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let checkout = Checkout::new(&s, repo.path());
    checkout.commit();
    let nest = |root: &Path| {
        RepoBuilder::at(&s, root.join("nest")).file("f", "f").init();
    };
    nest(repo.path());
    let head = repo.head();
    let left_out = "nest/ is a Git repository of its own";

    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    frontend.commit = true;
    WorktreeLifecycle::from_allocation(checkout.git.clone(), &checkout.allocation)
        .unwrap()
        .resolve_source_status(&mut frontend)
        .unwrap();
    assert_eq!(frontend.commit_asked, 1);
    assert!(frontend.warned(left_out), "{:?}", frontend.warnings);
    assert_eq!(repo.head(), head);

    // The same for the worktree, and then for the merge target.
    nest(&checkout.allocation.worktree_path);
    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    frontend.commit = true;
    frontend.target = DirtyMergeTargetDecision::Commit {
        message: "target".into(),
    };
    checkout.finish(&mut frontend).unwrap();
    assert_eq!(frontend.commit_asked, 1);
    let named = |w: &&String| w.starts_with(left_out);
    assert_eq!(frontend.warnings.iter().filter(named).count(), 2);
    assert!(repo.path().join("b").exists(), "merged");
    assert_eq!((checkout.left(), frontend.kept), (KEPT, 1));
}

/// Removing the worktree after the merge would lose what was left out.
#[test]
fn a_merged_worktree_with_files_outside_the_sparse_checkout_is_kept() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_merged_worktree_with_files_outside_the_sparse_checkout_is_kept",
    ));
    let repo = RepoBuilder::new(&s, "app")
        .file("a", "a")
        .file("in/f", "f")
        .init();
    let checkout = Checkout::new(&s, repo.path());
    let worktree = &checkout.allocation.worktree_path;
    s.command("git")
        .args(["sparse-checkout", "set", "in"])
        .current_dir(worktree)
        .run()
        .assert_success();
    std::fs::write(worktree.join("in/new"), "new").unwrap();
    std::fs::create_dir(worktree.join("out")).unwrap();
    std::fs::write(worktree.join("out/new"), "new").unwrap();

    let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
    frontend.commit = true;
    checkout.finish(&mut frontend).unwrap();

    assert!(repo.path().join("in/new").exists(), "merged");
    assert!(!repo.path().join("out").exists());
    assert!(frontend.warned("not in this commit, because they are outside the sparse checkout"));
    assert!(frontend.warned("worktree kept at "));
    assert_eq!((frontend.cleanup_asked, frontend.kept), (0, 1));
    assert_eq!(checkout.left(), KEPT);
    assert!(worktree.join("out/new").exists());
}

/// The target is checked again before a retry of a merge that never started.
#[test]
fn a_retried_merge_checks_its_target_again() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_retried_merge_checks_its_target_again",
    ));
    for (number, squash) in [(0, false), (1, true), (2, false)] {
        let refused = number == 2;
        let repo = RepoBuilder::new(&s, &format!("app{number}"))
            .file("a", "a")
            .init();
        let sub = RepoBuilder::at(&s, repo.path().join("sub"))
            .file("f", "aaaa")
            .init();
        repo.commit("record sub");
        let checkout = Checkout::new(&s, repo.path());
        checkout.commit();
        repo.write("c", "c").commit("no fast-forward");
        let marker = s.root().join(format!("marker{number}"));
        let filter = format!("echo ran >> '{}'; cat", marker.display());
        sub.git(&["config", "filter.mark.clean", &filter]);
        std::fs::write(sub.path().join(".git/info/attributes"), "* filter=mark\n").unwrap();

        let allocation = &checkout.allocation;
        let failure = MergeFailure {
            branch: allocation.branch.clone(),
            target_branch: "main".into(),
            worktree_path: allocation.worktree_path.clone(),
            git_root: allocation.repo_root.clone(),
            squash,
            command: "git merge".into(),
            exit_code: 1,
            output: String::new(),
            unmerged_paths: vec![],
            staged_paths: vec![],
            head_before_fix: repo.head(),
            merge_in_progress: false,
            unmarked: Default::default(),
        };
        // What the agent did, without changing a size.
        repo.write("a", "b");
        sub.write("f", "bbbb");

        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        frontend.target = match refused {
            true => DirtyMergeTargetDecision::Abort,
            false => DirtyMergeTargetDecision::Commit {
                message: "fixed".into(),
            },
        };
        let lifecycle =
            WorktreeLifecycle::from_allocation(checkout.git.clone(), allocation).unwrap();
        let result = lifecycle.complete_merge_after_fix(
            &mut frontend,
            &failure,
            true,
            FinalizePolicy::default(),
        );

        assert!(!marker.exists(), "squash: {squash}");
        assert_eq!(frontend.target_asked, 1);
        assert_eq!(std::fs::read(repo.path().join("a")).unwrap(), b"b");
        assert_eq!(std::fs::read(sub.path().join("f")).unwrap(), b"bbbb");
        if refused {
            let error = result.unwrap_err();
            assert!(
                matches!(error, CommandError::MergeTargetDirty { .. }),
                "{error}"
            );
            assert!(!repo.path().join("b").exists());
            assert_eq!((checkout.left(), frontend.kept), (KEPT, 1));
        } else {
            result.unwrap();
            assert_eq!(repo.git(&["show", "HEAD:b"]), "b");
            assert_eq!(repo.git(&["log", "--format=%s", "-1", "--", "a"]), "fixed");
            assert_eq!(checkout.left(), (false, false, false, false));
        }
        // Control: the filter works with plain Git.
        repo.git(&["status", "--porcelain"]);
        assert!(marker.exists());
    }
}

/// A conflict is in the target's files for the agent, and what it makes of them
/// is committed.
#[test]
fn a_conflict_is_resolved_in_the_target_and_concluded() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_conflict_is_resolved_in_the_target_and_concluded",
    ));
    for squash in [false, true] {
        let repo = RepoBuilder::new(&s, &format!("app{squash}"))
            .file("a", "a\n")
            .init();
        let checkout = Checkout::new(&s, repo.path());
        std::fs::write(checkout.allocation.worktree_path.join("a"), "theirs\n").unwrap();
        checkout.commit();
        repo.write("a", "ours\n").commit("on main");
        let head = repo.head();
        let branch = checkout.allocation.branch.clone();
        let tip = repo.git(&["rev-parse", &branch]);

        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        if squash {
            frontend.mode = WorktreeMergeMode::Squash;
        }
        let policy = FinalizePolicy {
            on_merge_failure: Some(OnMergeFailure::Agent),
            ..Default::default()
        };
        let lifecycle =
            WorktreeLifecycle::from_allocation(checkout.git.clone(), &checkout.allocation).unwrap();
        let outcome = lifecycle.finalize(&mut frontend, false, policy).unwrap();
        let FinalizeOutcome::MergeFixRequested(failure) = outcome else {
            panic!("expected a request for the merge-fix agent, got {outcome:?}");
        };
        assert!(failure.merge_started());
        assert_eq!(failure.merge_in_progress, !squash);
        assert_eq!(failure.unmerged_paths, ["a"]);
        assert_eq!(failure.staged_paths, ["a", "b"]);
        assert_eq!((failure.exit_code, &failure.head_before_fix), (1, &head));
        let command = match squash {
            true => format!("git merge --squash {branch}"),
            false => format!("git merge --no-edit -m \"Merge {branch}\" {branch}"),
        };
        assert_eq!(failure.command, command);
        assert!(
            failure
                .output
                .contains("CONFLICT (content): Merge conflict in a"),
            "{}",
            failure.output
        );
        let marked = format!("<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> {branch}\n");
        let file = repo.path().join("a");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), marked);
        assert_eq!(checkout.left(), KEPT);

        // Not resolved yet.
        let error = lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, policy)
            .unwrap_err();
        assert!(
            matches!(error, CommandError::MergeConflict { .. }),
            "{error}"
        );
        assert_eq!(repo.head(), head);

        std::fs::write(&file, "both\n").unwrap();
        lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, policy)
            .unwrap();
        assert_eq!(repo.git(&["show", "HEAD:a"]), "both");
        assert_eq!(repo.git(&["show", "HEAD:b"]), "b");
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        let parents = repo.git(&["log", "-1", "--format=%P"]);
        let expected = match squash {
            true => head,
            false => format!("{head} {tip}"),
        };
        assert_eq!(parents, expected);
        assert_eq!(checkout.left(), (false, false, false, false));
    }
}

/// Finish the run with a merge that fails, and ask for the merge-fix agent.
fn merge_fix_request(
    checkout: &Checkout,
    frontend: &mut Answering,
    squash: bool,
) -> (WorktreeLifecycle, Box<MergeFailure>) {
    if squash {
        frontend.mode = WorktreeMergeMode::Squash;
    }
    let policy = FinalizePolicy {
        on_merge_failure: Some(OnMergeFailure::Agent),
        ..Default::default()
    };
    let lifecycle =
        WorktreeLifecycle::from_allocation(checkout.git.clone(), &checkout.allocation).unwrap();
    match lifecycle.finalize(frontend, false, policy).unwrap() {
        FinalizeOutcome::MergeFixRequested(failure) => (lifecycle, failure),
        outcome => panic!("expected a request for the merge-fix agent, got {outcome:?}"),
    }
}

/// Run Git in the run's worktree.
fn in_worktree(s: &TestSandbox, checkout: &Checkout, args: &[&str]) {
    s.command("git")
        .args(args)
        .current_dir(&checkout.allocation.worktree_path)
        .run()
        .assert_success();
}

/// A submodule that both sides moved: the agent checks a commit out in it, and
/// that one is recorded.
#[test]
fn a_submodule_conflict_is_resolved_and_concluded() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_submodule_conflict_is_resolved_and_concluded",
    ));
    for squash in [false, true] {
        let repo = RepoBuilder::new(&s, &format!("app{squash}"))
            .file("a", "a")
            .init();
        let sub = RepoBuilder::at(&s, repo.path().join("sub"))
            .file("f", "1")
            .init();
        repo.commit("record sub");
        let checkout = Checkout::new(&s, repo.path());
        let theirs = sub.write("f", "2").commit("second");
        let entry = format!("160000,{theirs},sub");
        in_worktree(&s, &checkout, &["update-index", "--cacheinfo", &entry]);
        in_worktree(&s, &checkout, &["commit", "-q", "-m", "move sub"]);
        sub.write("f", "3").commit("third");
        repo.commit("move sub further");

        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        let (lifecycle, failure) = merge_fix_request(&checkout, &mut frontend, squash);
        assert_eq!(failure.unmerged_paths, ["sub"]);
        sub.checkout(&theirs);
        lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, FinalizePolicy::default())
            .unwrap_or_else(|error| panic!("{error}: {:?}", frontend.errors));
        assert_eq!(repo.git(&["rev-parse", "HEAD:sub"]), theirs);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        let parents = repo.git(&["log", "-1", "--format=%P"]);
        assert_eq!(parents.split(' ').count(), if squash { 1 } else { 2 });
        assert!(!frontend.warned("sub: the other side's change"));
    }
}

/// A squash merge leaves no `MERGE_HEAD`. With a conflict that has no unmerged
/// path either, the merge is still one to complete and not one to try again.
#[test]
fn a_conflict_without_an_unmerged_path_is_concluded() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_conflict_without_an_unmerged_path_is_concluded",
    ));
    for squash in [false, true] {
        let mut builder = RepoBuilder::new(&s, &format!("app{squash}"));
        for name in ["1", "2", "3", "4"] {
            builder = builder.file(&format!("d/{name}"), format!("{name}\n").repeat(20));
        }
        let repo = builder.init();
        let checkout = Checkout::new(&s, repo.path());
        let worktree = &checkout.allocation.worktree_path;
        for (name, to) in [("1", "a"), ("2", "a"), ("3", "c"), ("4", "c")] {
            std::fs::create_dir_all(worktree.join(to)).unwrap();
            let from = worktree.join("d").join(name);
            std::fs::rename(from, worktree.join(to).join(name)).unwrap();
        }
        checkout.commit();
        repo.write("d/new", "new").commit("on main");

        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        let (lifecycle, failure) = merge_fix_request(&checkout, &mut frontend, squash);
        assert!(failure.unmerged_paths.is_empty());
        assert!(failure.merge_started(), "squash: {squash}");
        assert!(failure.output.contains("directory rename split"));
        lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, FinalizePolicy::default())
            .unwrap_or_else(|error| panic!("{error}: {:?}", frontend.errors));
        assert!(repo.path().join("a/1").exists());
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert_eq!(checkout.left(), (false, false, false, false));
    }
}

/// Git writes no conflict markers for a binary file or one that a side deleted,
/// so nothing shows whether the agent has decided about them. After a squash,
/// a change that is not in the result is only in the worktree and its branch.
#[test]
fn a_change_that_a_resolution_leaves_out_is_named() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_change_that_a_resolution_leaves_out_is_named",
    ));
    for squash in [false, true] {
        let repo = RepoBuilder::new(&s, &format!("app{squash}"))
            .file("text", "a\n")
            .file("left.bin", b"\0a")
            .file("taken.bin", b"\0a")
            .file("deleted here", "a\n")
            .file("deleted there", "a\n")
            .file("restored", "a\n")
            .file("old name", "a long line to recognize the file\n")
            .init();
        let checkout = Checkout::new(&s, repo.path());
        let worktree = &checkout.allocation.worktree_path;
        std::fs::rename(worktree.join("old name"), worktree.join("their name")).unwrap();
        std::fs::write(worktree.join("text"), "theirs\n").unwrap();
        std::fs::write(worktree.join("left.bin"), b"\0theirs").unwrap();
        std::fs::write(worktree.join("taken.bin"), b"\0theirs").unwrap();
        std::fs::write(worktree.join("deleted here"), "theirs\n").unwrap();
        std::fs::write(worktree.join("restored"), "theirs\n").unwrap();
        std::fs::remove_file(worktree.join("deleted there")).unwrap();
        checkout.commit();
        repo.write("text", "ours\n")
            .write("left.bin", b"\0ours")
            .write("taken.bin", b"\0ours")
            .write("deleted there", "ours\n");
        std::fs::remove_file(repo.path().join("deleted here")).unwrap();
        std::fs::remove_file(repo.path().join("restored")).unwrap();
        std::fs::rename(repo.path().join("old name"), repo.path().join("our name")).unwrap();
        repo.commit("on main");

        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        let (lifecycle, failure) = merge_fix_request(&checkout, &mut frontend, squash);
        assert_eq!(failure.unmerged_paths.len(), 9);
        // The markers of `text` were seen and decided about.
        repo.write("text", "ours\n").write("taken.bin", b"\0theirs");
        std::fs::remove_file(repo.path().join("deleted here")).unwrap();
        // Only one side has each of the new names.
        std::fs::remove_file(repo.path().join("their name")).unwrap();
        lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, FinalizePolicy::default())
            .unwrap();
        let named = |text: &str| -> Vec<_> {
            let warnings = frontend.warnings.iter();
            warnings
                .filter_map(|warning| warning.split_once(text))
                .map(|(path, _)| path)
                .collect()
        };
        assert_eq!(
            named(": the other side's change to it is not in the result"),
            ["deleted here", "deleted there", "left.bin", "their name"]
        );
        assert_eq!(
            named(": the merge target had deleted it, and it is in the result"),
            ["restored"]
        );
        let left = if squash {
            KEPT
        } else {
            (false, false, false, false)
        };
        assert_eq!(checkout.left(), left, "squash: {squash}");
        let kept = named(": it or its branch holds changes that are not in the commit");
        assert_eq!(kept.len(), usize::from(squash));
    }
}

/// An environment in which Git does `then` after it has changed the files.
fn env_with_git(s: &TestSandbox, then: &str) -> EnvSnapshot {
    let bin = s.root().join("shim");
    std::fs::create_dir_all(&bin).unwrap();
    let mut env = s.env().clone();
    let path = env.get_str("PATH").unwrap().to_owned();
    env.prepend_path(&bin);
    let body = format!(
        "#!/bin/sh\nPATH='{path}'\ncase \" $* \" in *\" read-tree -m -u \"*) \
         git \"$@\"; {then};; esac\nexec git \"$@\"\n"
    );
    std::fs::write(bin.join("git"), body).unwrap();
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(bin.join("git"), executable).unwrap();
    EnvSnapshot::from_full_env(
        env.iter()
            .map(|(k, v)| (k.to_str().unwrap().into(), v.to_str().unwrap().into()))
            .collect(),
    )
}

/// With the policy to commit what the target holds, the next attempt must find
/// nothing that the failed one wrote.
#[test]
fn a_failed_merge_leaves_nothing_for_the_next_one_to_commit() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_failed_merge_leaves_nothing_for_the_next_one_to_commit",
    ));
    for squash in [false, true] {
        let repo = RepoBuilder::new(&s, &format!("app{squash}"))
            .file("a", "a\n")
            .file("z", "z\n")
            .init();
        let mut checkout = Checkout::new(&s, repo.path());
        std::fs::write(checkout.allocation.worktree_path.join("a"), "theirs\n").unwrap();
        std::fs::write(checkout.allocation.worktree_path.join("z"), "theirs\n").unwrap();
        checkout.commit();
        repo.write("a", "ours\n").commit("on main");
        let head = repo.head();

        // Git writes the files, and then reports a failure.
        let env = env_with_git(&s, "exit 1");
        let failing = Arc::new(GitEngine::with_env(env));
        let working = std::mem::replace(&mut checkout.git, failing);

        let policy = FinalizePolicy {
            on_dirty_merge_target: Some(OnDirtyMergeTarget::Commit),
            on_merge_failure: Some(OnMergeFailure::Agent),
        };
        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        if squash {
            frontend.mode = WorktreeMergeMode::Squash;
        }
        for git in [checkout.git.clone(), working] {
            let failing = Arc::ptr_eq(&git, &checkout.git);
            let lifecycle = WorktreeLifecycle::from_allocation(git, &checkout.allocation).unwrap();
            let result = lifecycle.finalize(&mut frontend, false, policy);
            assert_eq!(repo.head(), head, "nothing was committed");
            match result {
                Err(error) if failing => {
                    let error = error.to_string();
                    assert!(error.contains("nothing was merged"), "{error}");
                    assert_eq!(repo.git(&["status", "--porcelain"]), "");
                }
                // The conflict in `a`, on the same commit.
                Ok(FinalizeOutcome::MergeFixRequested(failure)) if !failing => {
                    assert_eq!(failure.unmerged_paths, ["a"]);
                }
                other => panic!("failing: {failing}: {other:?}"),
            }
        }
        assert_eq!(checkout.left(), KEPT);
    }
}

/// The files of a merge belong to the commit that it started from.
#[test]
fn a_merge_is_not_concluded_on_another_commit() {
    let s = TestSandbox::for_test(TestCase::component(
        "command::commands::worktree_lifecycle::tests::a_merge_is_not_concluded_on_another_commit",
    ));
    for squash in [false, true] {
        let repo = RepoBuilder::new(&s, &format!("app{squash}"))
            .file("a", "a\n")
            .init();
        let checkout = Checkout::new(&s, repo.path());
        std::fs::write(checkout.allocation.worktree_path.join("a"), "theirs\n").unwrap();
        checkout.commit();
        repo.write("a", "ours\n").commit("on main");
        let mut frontend = Answering::new(PostWorkflowWorktreeAction::Merge);
        let (lifecycle, failure) = merge_fix_request(&checkout, &mut frontend, squash);

        repo.write("a", "both\n");
        let args = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "newer"];
        let newer = repo.git(&args);
        repo.git(&["update-ref", "HEAD", &newer]);
        let error = lifecycle
            .complete_merge_after_fix(&mut frontend, &failure, true, FinalizePolicy::default())
            .unwrap_err();
        assert!(matches!(error, CommandError::MergeConflict { .. }));
        let said = frontend.errors.last().unwrap();
        assert!(said.contains("HEAD changed"), "{said}");
        assert_eq!(repo.head(), newer);
        assert_eq!(checkout.left(), KEPT);
    }
}
