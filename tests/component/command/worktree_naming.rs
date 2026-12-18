use crate::support;
use awman::command::commands::checkout_naming::*;
use awman::command::commands::worktree_lifecycle::{
    ExistingWorktreeChoice, ExistingWorktreeDecision, WorktreeLifecycle,
};
use awman::command::work_item::{ResolvedWorkItem, WorkItemOrigin};
use awman::data::checkout_allocation::{AllocationOwnerKind, CheckoutAllocationStore};
use awman::data::checkout_paths::{NamingPolicy, PartSeparator, PrefixSeparator};
use awman::data::message::RecordingMessageSink;
use awman::data::naming_review::*;
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use std::{path::Path, sync::Arc};

fn issue(provider: &str, title: &str, key: &str) -> ResolvedWorkItem {
    ResolvedWorkItem {
        origin: WorkItemOrigin::Remote {
            provider: provider.into(),
            source_id: format!("{provider}:84"),
        },
        number: Some(84),
        key: key.into(),
        title: title.into(),
        slug: None,
        content: String::new(),
        issue: None,
    }
}
fn inputs(item: &ResolvedWorkItem, root: &Path) -> CheckoutNameInputs {
    CheckoutNameInputs::workflow(Some(item), Path::new("run.toml"), NamingPolicy::default())
        .single_repository(root.into())
}

#[test]
fn public_item_names_ignore_provider_key_and_project_labels() {
    let s = support::sandbox(
        "command::worktree_naming::public_item_names_ignore_provider_key_and_project_labels",
    );
    let bar = RepoBuilder::new(&s, "bar").file("README", "hello").init();
    let baz = RepoBuilder::new(&s, "baz").file("README", "hello").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    for provider in ["github", "http:tracker", "inline"] {
        let item = issue(provider, "Some issue name", "remote-uuid-never-in-name");
        let mut input = inputs(&item, bar.path());
        input.identifier = Some("ENV-123".into());
        input.owner.project = Some("project-internal-id".into());
        let mut secondary = input.repositories[0].clone();
        secondary.root = baz.path().into();
        secondary.row = NamingRowId("baz".into());
        secondary.is_primary = false;
        input.repositories[0].label = "bar".into();
        input.repositories.push(secondary);
        let plan = CheckoutNamePlan::plan(&git, &env, input).unwrap();
        for row in &plan.review().rows {
            assert_eq!(row.branch.value, "awman/ENV-123-some-issue-name");
            assert_eq!(row.worktree.value, "awman-ENV-123-some-issue-name");
        }
    }
    assert!(
        !CheckoutAllocationStore::from_env(&env)
            .unwrap()
            .root()
            .exists(),
        "planning takes no locks and writes no records"
    );
}

/// Two itemless workflow files with the same stem (every squad task runs its
/// own `workflow.toml`) share a readable name but never an owner: the second
/// collides and takes a suffix instead of resuming the first's checkout.
#[test]
fn same_stem_workflow_files_are_distinct_owners() {
    let s =
        support::sandbox("command::worktree_naming::same_stem_workflow_files_are_distinct_owners");
    let repo = RepoBuilder::new(&s, "app")
        .file("README", "hello")
        .file("a/workflow.toml", "")
        .file("b/workflow.toml", "")
        .init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let mut sink = RecordingMessageSink::new();
    let inputs = |dir: &str| {
        CheckoutNameInputs::workflow(
            None,
            &repo.path().join(dir).join("workflow.toml"),
            NamingPolicy::default(),
        )
        .single_repository(repo.path().into())
    };
    let (a, b) = (inputs("a"), inputs("b"));
    assert_eq!(a.label, b.label);
    assert_ne!(a.owner, b.owner);
    let first = allocate_unattended(&git, &env, a, &CheckoutStarts::default(), &mut sink).unwrap();
    let second = allocate_unattended(&git, &env, b, &CheckoutStarts::default(), &mut sink).unwrap();
    assert_eq!(first[0].branch, "awman/workflow");
    assert_eq!(second[0].branch, "awman/workflow-2");
    assert_ne!(first[0].worktree_path, second[0].worktree_path);
    assert!(matches!(
        &second[0].owner.kind,
        AllocationOwnerKind::Workflow { name } if !name.contains("workflow-2")
    ));
}

#[test]
fn unattended_suffixes_and_recorded_resume_survive_metadata_changes() {
    let s = support::sandbox("command::worktree_naming::unattended_suffixes_and_recorded_resume_survive_metadata_changes");
    let repo = RepoBuilder::new(&s, "app").file("README", "hello").init();
    let env = support::env_snapshot(&s);
    let git = Arc::new(GitEngine::with_env(env.clone()));
    let item = issue("github", "Fix login timeout", "stable-owner");
    repo.git(&["branch", "awman/84-fix-login-timeout"]);
    let mut sink = RecordingMessageSink::new();
    let first = allocate_unattended(
        &git,
        &env,
        inputs(&item, repo.path()),
        &Default::default(),
        &mut sink,
    )
    .unwrap()
    .remove(0);
    assert_eq!(first.branch, "awman/84-fix-login-timeout-2");
    assert_eq!(
        git.current_branch(&first.worktree_path).as_deref(),
        Some(first.branch.as_str())
    );
    let mut changed = inputs(&issue("github", "New title", "stable-owner"), repo.path());
    changed.policy =
        NamingPolicy::new("connor", PrefixSeparator::Dot, PartSeparator::Underscore).unwrap();
    let plan = CheckoutNamePlan::plan(&git, &env, changed.clone()).unwrap();
    assert!(!plan.creates_checkouts());
    assert_eq!(plan.rows[0].branch.value, first.branch);
    let resumed = allocate_unattended(&git, &env, changed, &Default::default(), &mut sink)
        .unwrap()
        .remove(0);
    assert_eq!(resumed, first);
    git.remove_clean_worktree(repo.path(), &first.worktree_path)
        .unwrap();
    // A missing worktree reattaches only its recorded branch, without choosing a new name.
    let plan = CheckoutNamePlan::plan(&git, &env, inputs(&item, repo.path())).unwrap();
    let receipt = allocate_checkouts_tracked(
        &git,
        &env,
        plan.accept().unwrap(),
        &Default::default(),
        AllocationMode::Unattended,
        &mut sink,
    )
    .unwrap()
    .remove(0);
    assert!(
        !receipt.created.as_ref().unwrap().branch_created,
        "reattachment never grants this attempt ownership of an existing branch"
    );
    let reattached = receipt.allocation;
    assert!(
        reattached.branch_created,
        "the durable record retains the owner's original branch ownership"
    );
    assert_eq!(reattached.branch, first.branch);
    assert_eq!(reattached.worktree_path, first.worktree_path);
    assert!(
        repo.git(&[
            "show-ref",
            "--verify",
            "refs/heads/awman/84-fix-login-timeout"
        ])
        .len()
            > 40
    );
}

#[test]
fn accepted_per_binding_edits_are_exact_and_do_not_change_other_rows() {
    let s = support::sandbox("command::worktree_naming::accepted_per_binding_edits_are_exact_and_do_not_change_other_rows");
    let a = RepoBuilder::new(&s, "a").file("a", "a").init();
    let b = RepoBuilder::new(&s, "b").file("b", "b").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let mut input = inputs(&issue("github", "Title", "owner"), a.path());
    let mut repo = input.repositories[0].clone();
    repo.root = b.path().into();
    repo.row = NamingRowId("secondary".into());
    repo.is_primary = false;
    input.repositories.push(repo);
    let mut plan = CheckoutNamePlan::plan(&git, &env, input).unwrap();
    let secondary = plan.rows[1].branch.value.clone();
    plan.apply_edit(
        &git,
        &NamingEdit {
            row: NamingRowId("default".into()),
            field: NamingFieldKind::Branch,
            value: "user/Exact_Name".into(),
        },
    )
    .unwrap();
    assert_eq!(plan.rows[1].branch.value, secondary);
    assert_eq!(plan.rows[0].leaf.value, "user-Exact_Name");
    plan.apply_edit(
        &git,
        &NamingEdit {
            row: NamingRowId("default".into()),
            field: NamingFieldKind::Worktree,
            value: "MyCheckout".into(),
        },
    )
    .unwrap();
    let result = allocate_checkouts(
        &git,
        &env,
        plan.accept().unwrap(),
        &Default::default(),
        AllocationMode::Interactive,
        &mut RecordingMessageSink::new(),
    )
    .unwrap();
    assert_eq!(result[0].branch, "user/Exact_Name");
    assert_eq!(result[0].leaf, "MyCheckout");
    assert_eq!(result[1].branch, secondary);
}

#[test]
fn explicit_branch_is_read_only_and_only_its_leaf_gets_a_suffix() {
    let s = support::sandbox(
        "command::worktree_naming::explicit_branch_is_read_only_and_only_its_leaf_gets_a_suffix",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    repo.git(&["branch", "feature/Exact_Name"]);
    let leaf =
        awman::data::checkout_paths::leaf_for_branch("feature/Exact_Name", &Default::default());
    std::fs::create_dir_all(git.worktree_leaf_path(repo.path(), &leaf).unwrap()).unwrap();
    let mut input = inputs(&issue("github", "ignored", "owner"), repo.path());
    input.explicit_primary_branch = Some(ExplicitBranch {
        name: "feature/Exact_Name".into(),
        origin: NamingFieldOrigin::Explicit,
        exists_locally: true,
    });
    let mut plan = CheckoutNamePlan::plan(&git, &env, input).unwrap();
    assert!(!plan.review().rows[0].branch.editable);
    assert!(plan
        .apply_edit(
            &git,
            &NamingEdit {
                row: NamingRowId("default".into()),
                field: NamingFieldKind::Branch,
                value: "other".into()
            }
        )
        .is_err());
    let result = allocate_checkouts(
        &git,
        &env,
        plan.accept().unwrap(),
        &Default::default(),
        AllocationMode::Unattended,
        &mut RecordingMessageSink::new(),
    )
    .unwrap();
    assert_eq!(result[0].branch, "feature/Exact_Name");
    assert_eq!(result[0].leaf, "feature-Exact_Name-2");
    assert!(!result[0].branch_created);
}

#[test]
fn local_scoped_items_share_public_names_but_have_distinct_owners() {
    let s = support::sandbox(
        "command::worktree_naming::local_scoped_items_share_public_names_but_have_distinct_owners",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let mut item = issue("local", "Test", "scoped-key-a");
    item.origin = WorkItemOrigin::Local {
        path: "0042-test.md".into(),
    };
    item.number = Some(42);
    assert_eq!(item.naming_identifier().as_deref(), Some("0042"));
    let a = allocate_unattended(
        &git,
        &env,
        inputs(&item, repo.path()),
        &Default::default(),
        &mut RecordingMessageSink::new(),
    )
    .unwrap();
    item.key = "scoped-key-b".into();
    let b = allocate_unattended(
        &git,
        &env,
        inputs(&item, repo.path()),
        &Default::default(),
        &mut RecordingMessageSink::new(),
    )
    .unwrap();
    assert_eq!(a[0].branch, "awman/0042-test");
    assert_eq!(b[0].branch, "awman/0042-test-2");
}

#[tokio::test]
async fn lifecycle_resume_recreate_and_cleanup_use_the_recorded_names() {
    use awman::command::commands::api_server::event_bus::EventBus;
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let s = support::sandbox(
        "command::worktree_naming::lifecycle_resume_recreate_and_cleanup_use_the_recorded_names",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = support::env_snapshot(&s);
    let git = Arc::new(GitEngine::with_env(env.clone()));
    let mut input = inputs(&issue("github", "Title", "owner"), repo.path());
    let first = allocate_unattended(
        &git,
        &env,
        input.clone(),
        &Default::default(),
        &mut RecordingMessageSink::new(),
    )
    .unwrap()
    .remove(0);
    input.title = Some("Changed".into());
    input.policy =
        NamingPolicy::new("different", PrefixSeparator::Slash, PartSeparator::Dash).unwrap();
    let mut lifecycle = WorktreeLifecycle::plan(git.clone(), input).unwrap();
    let bus = EventBus::new(128);
    let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    for decision in [
        ExistingWorktreeDecision::Resume,
        ExistingWorktreeDecision::Recreate,
    ] {
        assert_eq!(
            lifecycle
                .prepare_with_existing(&mut frontend, ExistingWorktreeChoice::Explicit(decision))
                .unwrap(),
            first.worktree_path
        );
        assert_eq!(lifecycle.branch(), first.branch);
    }
    let store = CheckoutAllocationStore::from_env(&env).unwrap();
    assert_eq!(
        store
            .load(&first.repo_root, &first.owner)
            .unwrap()
            .unwrap()
            .branch,
        first.branch
    );
    assert!(matches!(
        first.owner.kind,
        AllocationOwnerKind::WorkItem { .. }
    ));
}

#[test]
fn allocation_races_replan_from_the_semantic_base_across_all_bindings() {
    let s = support::sandbox("command::worktree_naming::allocation_races_replan_from_the_semantic_base_across_all_bindings");
    let a = RepoBuilder::new(&s, "a").file("a", "a").init();
    let b = RepoBuilder::new(&s, "b").file("b", "b").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let mut input = inputs(&issue("github", "Title", "owner"), a.path());
    let mut repository = input.repositories[0].clone();
    repository.root = b.path().into();
    repository.row = NamingRowId("b".into());
    repository.is_primary = false;
    input.repositories.push(repository);
    a.git(&["branch", "awman/84-title"]);
    let plan = CheckoutNamePlan::plan(&git, &env, input).unwrap();
    assert!(plan
        .rows
        .iter()
        .all(|r| r.branch.value == "awman/84-title-2"));
    // A writer outside awman's allocation lock takes only the secondary name after acceptance.
    b.git(&["branch", "awman/84-title-2"]);
    let mut sink = RecordingMessageSink::new();
    let records = allocate_checkouts(
        &git,
        &env,
        plan.accept().unwrap(),
        &Default::default(),
        AllocationMode::Unattended,
        &mut sink,
    )
    .unwrap();
    assert!(records.iter().all(|a| a.branch == "awman/84-title-3"));
    assert!(
        !git.try_branch_exists(a.path(), "awman/84-title-2").unwrap(),
        "partial first attempt was rolled back"
    );
    assert!(
        git.try_branch_exists(b.path(), "awman/84-title-2").unwrap(),
        "the other writer's branch survives"
    );
    assert!(sink
        .queued()
        .iter()
        .any(|m| m.text.contains("already in use")));
    assert!(sink
        .queued()
        .iter()
        .any(|m| m.text.contains("using branch awman/84-title-3 in worktree")));
}

#[test]
fn a_stale_record_cannot_adopt_a_different_owners_reused_name() {
    let s = support::sandbox(
        "command::worktree_naming::a_stale_record_cannot_adopt_a_different_owners_reused_name",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let first_item = issue("github", "Same title", "owner-a");
    let first = allocate_unattended(
        &git,
        &env,
        inputs(&first_item, repo.path()),
        &Default::default(),
        &mut RecordingMessageSink::new(),
    )
    .unwrap()
    .remove(0);
    git.remove_clean_worktree(repo.path(), &first.worktree_path)
        .unwrap();
    assert!(git
        .delete_branch_at(
            repo.path(),
            &first.branch,
            first.base_commit.as_ref().unwrap()
        )
        .unwrap());
    // Simulate an interrupted cleanup which removed both resources but left the record.
    let second = allocate_unattended(
        &git,
        &env,
        inputs(&issue("github", "Same title", "owner-b"), repo.path()),
        &Default::default(),
        &mut RecordingMessageSink::new(),
    )
    .unwrap()
    .remove(0);
    assert_eq!(second.branch, first.branch);
    let store = CheckoutAllocationStore::from_env(&env).unwrap();
    assert!(store
        .load(&first.repo_root, &first.owner)
        .unwrap()
        .is_none());
    let plan = CheckoutNamePlan::plan(&git, &env, inputs(&first_item, repo.path())).unwrap();
    assert!(plan.rows[0].existing.is_none());
    assert_eq!(plan.rows[0].branch.value, "awman/84-same-title-2");
}

#[tokio::test]
async fn a_fresh_suggestion_never_authorizes_resume_of_an_occupied_path() {
    use awman::command::commands::api_server::event_bus::EventBus;
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let s = support::sandbox(
        "command::worktree_naming::a_fresh_suggestion_never_authorizes_resume_of_an_occupied_path",
    );
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let git = Arc::new(GitEngine::with_env(support::env_snapshot(&s)));
    let mut lifecycle = WorktreeLifecycle::plan(
        git.clone(),
        inputs(&issue("github", "Title", "owner"), repo.path()),
    )
    .unwrap();
    let foreign = lifecycle.worktree_path().to_path_buf();
    git.create_worktree(repo.path(), &foreign, "foreign")
        .unwrap();
    std::fs::write(foreign.join("foreign-state"), "keep").unwrap();
    let bus = EventBus::new(128);
    let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    assert!(!lifecycle
        .should_offer_resume(&mut frontend, Some(ExistingWorktreeDecision::Resume))
        .unwrap());
    lifecycle
        .prepare_with_existing(
            &mut frontend,
            ExistingWorktreeChoice::Explicit(ExistingWorktreeDecision::Resume),
        )
        .unwrap();
    assert_eq!(lifecycle.branch(), "awman/84-title-2");
    assert_ne!(lifecycle.worktree_path(), foreign);
    assert_eq!(
        std::fs::read_to_string(foreign.join("foreign-state")).unwrap(),
        "keep"
    );
}

/// The standalone review for session and worker hosts (WI 0172): Enter is
/// refused while a field has an error, the editor keeps the draft and the
/// cursor between visits, accepted values are exact, and Cancel aborts.
#[test]
fn standalone_review_loops_until_the_draft_validates_and_keeps_edits() {
    use awman::command::commands::workflow_prerequisites::NamingReviewFrontend;
    use awman::command::error::CommandError;
    use awman::data::prompt::Prompt;
    use std::collections::VecDeque;
    let s = support::sandbox("command::worktree_naming::standalone_review_loops_until_the_draft_validates_and_keeps_edits");
    let repo = RepoBuilder::new(&s, "app").file("README", "hello").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    enum Step {
        Review(PrerequisiteReviewDecision),
        Edit(NamingEditorAction),
    }
    struct Scripted {
        steps: VecDeque<Step>,
        reviews: Vec<NamingReview>,
        editors: Vec<NamingEditorRequest>,
        warnings: usize,
    }
    impl awman::data::message::UserMessageSink for Scripted {
        fn write_message(&mut self, m: awman::data::message::UserMessage) {
            if m.level == awman::data::message::MessageLevel::Warning {
                self.warnings += 1;
            }
        }
        fn replay_queued(&mut self) {}
    }
    impl NamingReviewFrontend for Scripted {
        fn can_review_names(&self) -> bool {
            true
        }
        fn review_checkout_names(
            &mut self,
            review: &NamingReview,
            prompt: &Prompt<PrerequisiteReviewDecision>,
        ) -> Result<PrerequisiteReviewDecision, CommandError> {
            assert!(prompt.keys().contains(&'n'));
            self.reviews.push(review.clone());
            match self.steps.pop_front() {
                Some(Step::Review(d)) => Ok(d),
                _ => panic!("expected a review step"),
            }
        }
        fn edit_checkout_names(
            &mut self,
            request: &NamingEditorRequest,
        ) -> Result<NamingEditorAction, CommandError> {
            self.editors.push(request.clone());
            match self.steps.pop_front() {
                Some(Step::Edit(a)) => Ok(a),
                _ => panic!("expected an editor step"),
            }
        }
    }
    let item = issue("github", "Fix login timeout", "owner");
    let plan = CheckoutNamePlan::plan(&git, &env, inputs(&item, repo.path())).unwrap();
    let row = plan.rows[0].repository.row.clone();
    let cursor = NamingEditorCursor {
        row: 0,
        field: NamingFieldKind::Worktree,
        scroll: 1,
        inspecting: false,
    };
    let edit = |value: &str| {
        Step::Edit(NamingEditorAction::Commit {
            edit: NamingEdit {
                row: row.clone(),
                field: NamingFieldKind::Branch,
                value: value.into(),
            },
            cursor: cursor.clone(),
        })
    };
    let mut frontend = Scripted {
        steps: VecDeque::from([
            Step::Review(PrerequisiteReviewDecision::EditNames),
            edit("bad..branch"),
            Step::Edit(NamingEditorAction::Done {
                cursor: cursor.clone(),
            }),
            // Enter with an invalid field is refused and explained.
            Step::Review(PrerequisiteReviewDecision::Continue),
            Step::Review(PrerequisiteReviewDecision::EditNames),
            edit("team/login-fix"),
            Step::Edit(NamingEditorAction::Done {
                cursor: cursor.clone(),
            }),
            Step::Review(PrerequisiteReviewDecision::Continue),
        ]),
        reviews: vec![],
        editors: vec![],
        warnings: 0,
    };
    let mut draft = NamingDraft::new(plan.clone());
    let accepted =
        review_checkout_names(&mut draft, &git, &mut frontend, "Create the worktree").unwrap();
    assert_eq!(accepted.rows[0].branch, "team/login-fix");
    assert_eq!(accepted.rows[0].leaf.as_str(), "team-login-fix");
    assert_eq!(frontend.warnings, 1);
    assert_eq!(frontend.reviews.len(), 4);
    assert!(frontend.reviews[1].has_errors && !frontend.reviews[3].has_errors);
    // Reopening restores the cursor the user left.
    assert_eq!(frontend.editors[2].cursor, cursor);
    assert!(frontend.steps.is_empty());

    let mut frontend = Scripted {
        steps: VecDeque::from([Step::Review(PrerequisiteReviewDecision::Cancel)]),
        reviews: vec![],
        editors: vec![],
        warnings: 0,
    };
    let mut draft = NamingDraft::new(plan);
    assert!(matches!(
        review_checkout_names(&mut draft, &git, &mut frontend, "Create the worktree"),
        Err(CommandError::Aborted)
    ));
    assert_eq!(git.list_worktrees(repo.path()).unwrap().len(), 1);
}
