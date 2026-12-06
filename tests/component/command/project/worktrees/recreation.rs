use super::*;
use awman::command::commands::{
    api_server::event_bus::EventBus,
    worktree_lifecycle::{ExistingWorktreeChoice, ExistingWorktreeDecision},
};
use awman::frontend::api::command_frontend::ApiDispatchFrontend;

fn previous_run(
    s: &awman_test_support::TestSandbox,
) -> (
    super::super::launch_plan::Fixture,
    Arc<GitEngine>,
    Vec<RepoCheckout>,
) {
    let f = fixture(s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let checkouts = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut Sink::default(),
    )
    .unwrap();
    for checkout in &checkouts {
        std::fs::write(checkout.run_checkout.join("valuable.txt"), "previous run\n").unwrap();
    }
    (f, git, checkouts)
}

async fn recreate(
    f: &super::super::launch_plan::Fixture,
    git: &Arc<GitEngine>,
) -> Result<Vec<RepoCheckout>, CommandError> {
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)?;
    let bus = EventBus::new(64);
    let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let (_, guard) = set
        .prepare(
            &mut frontend,
            ExistingWorktreeChoice::Explicit(ExistingWorktreeDecision::Recreate),
            false,
        )?
        .expect("a writable run isolates");
    guard.transfer();
    Ok(set.checkouts().to_vec())
}

fn assert_preserved(git: &GitEngine, checkouts: &[RepoCheckout]) {
    for checkout in checkouts {
        assert_eq!(
            std::fs::read_to_string(checkout.run_checkout.join("valuable.txt")).unwrap(),
            "previous run\n"
        );
        assert!(git.branch_exists(&checkout.original_root, &checkout.branch));
    }
}

#[tokio::test]
async fn switched_secondary_blocks_recreation_before_any_checkout_is_deleted() {
    let s = crate::support::sandbox("command::project::worktrees::recreation::switched_secondary_blocks_recreation_before_any_checkout_is_deleted");
    let (f, git, checkouts) = previous_run(&s);
    s.command("git")
        .args(["checkout", "-b", "unrelated"])
        .current_dir(&checkouts[1].run_checkout)
        .run()
        .assert_success();
    let error = recreate(&f, &git).await.unwrap_err();
    assert_eq!(error.code(), "project_worktree_recreate_blocked");
    assert!(error.to_string().contains("unrelated"), "{error}");
    assert_preserved(&git, &checkouts);
}

#[tokio::test]
async fn foreign_secondary_blocks_recreation_before_any_checkout_is_deleted() {
    let s = crate::support::sandbox("command::project::worktrees::recreation::foreign_secondary_blocks_recreation_before_any_checkout_is_deleted");
    let (f, git, checkouts) = previous_run(&s);
    let secondary = &checkouts[1];
    let moved = secondary.run_checkout.with_extension("kept");
    std::fs::rename(&secondary.run_checkout, &moved).unwrap();
    std::fs::create_dir(&secondary.run_checkout).unwrap();
    s.command("git")
        .args(["init", "-q"])
        .current_dir(&secondary.run_checkout)
        .run()
        .assert_success();
    std::fs::write(
        secondary.run_checkout.join("valuable.txt"),
        "previous run\n",
    )
    .unwrap();
    let error = recreate(&f, &git).await.unwrap_err();
    assert_eq!(error.code(), "project_worktree_recreate_blocked");
    assert!(error.to_string().contains("does not belong"), "{error}");
    assert_preserved(&git, &checkouts);
    assert!(moved.join("valuable.txt").exists());
}

#[tokio::test]
async fn locked_secondary_blocks_recreation_before_any_checkout_is_deleted() {
    let s = crate::support::sandbox("command::project::worktrees::recreation::locked_secondary_blocks_recreation_before_any_checkout_is_deleted");
    let (f, git, checkouts) = previous_run(&s);
    s.command("git")
        .args(["worktree", "lock", "--reason", "keep this work"])
        .arg(&checkouts[1].run_checkout)
        .current_dir(&checkouts[1].original_root)
        .run()
        .assert_success();
    let error = recreate(&f, &git).await.unwrap_err();
    assert_eq!(error.code(), "project_worktree_recreate_blocked");
    assert!(error.to_string().contains("locked"), "{error}");
    assert_preserved(&git, &checkouts);
}

#[tokio::test]
async fn recreation_allocates_a_missing_secondary_normally() {
    let s = crate::support::sandbox("command::project::worktrees::recreation::recreation_allocates_a_missing_secondary_normally");
    let (f, git, checkouts) = previous_run(&s);
    let secondary = &checkouts[1];
    let mut sink = Sink::default();
    git.remove_worktree_logged(&secondary.original_root, &secondary.run_checkout, &mut sink)
        .unwrap();
    git.delete_branch_logged(&secondary.original_root, &secondary.branch, &mut sink)
        .unwrap();
    let fresh = recreate(&f, &git).await.unwrap();
    assert_eq!(fresh.len(), 2);
    for checkout in fresh {
        assert!(checkout.created_by_run);
        assert!(!checkout.run_checkout.join("valuable.txt").exists());
        assert_eq!(
            git.head_sha(&checkout.run_checkout).unwrap(),
            git.head_sha(&checkout.original_root).unwrap()
        );
    }
}

#[tokio::test]
async fn explicit_recreation_recovers_a_run_whose_primary_was_removed() {
    let s = crate::support::sandbox("command::project::worktrees::recreation::explicit_recreation_recovers_a_run_whose_primary_was_removed");
    let (f, git, checkouts) = previous_run(&s);
    let primary = &checkouts[0];
    let mut sink = Sink::default();
    git.remove_worktree_logged(&primary.original_root, &primary.run_checkout, &mut sink)
        .unwrap();
    git.delete_branch_logged(&primary.original_root, &primary.branch, &mut sink)
        .unwrap();
    let fresh = recreate(&f, &git).await.unwrap();
    assert_eq!(fresh.len(), 2);
    for checkout in fresh {
        assert!(checkout.created_by_run);
        assert!(!checkout.run_checkout.join("valuable.txt").exists());
    }
}
