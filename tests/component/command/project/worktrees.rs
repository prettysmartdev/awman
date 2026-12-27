//! Named-project worktree isolation (WI 0045 §12.2): one isolated worktree per
//! writable Git binding at its stable slug path, rollback that removes only
//! what an attempt created and left unused, retained dirty checkouts, and
//! secondary checkouts that are reported but never published.

use super::launch_plan::{fixture, Runtime};
use awman::{
    command::{
        commands::worktree_lifecycle::{ProjectWorktreePlan, ProjectWorktreeSet},
        error::CommandError,
        project::launch_plan::{resolve_launch_plan, reverify_launch_plan, LaunchPlanRequest},
    },
    data::{
        message::{UserMessage, UserMessageSink},
        project::{ProjectLaunchView, RepoCheckout, ResolvedProjectWorkspace},
        workspace::WorkspaceAccess,
    },
    engine::git::{GitEngine, GitFrontend},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Default)]
struct Sink(Vec<String>);
impl UserMessageSink for Sink {
    fn write_message(&mut self, message: UserMessage) {
        self.0.push(message.text);
    }
    fn replay_queued(&mut self) {}
}
impl GitFrontend for Sink {}

fn name() -> awman::command::commands::checkout_naming::CheckoutNameInputs {
    awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
        None,
        Path::new("demo"),
        Default::default(),
    )
}

/// Create the primary's worktree the way the existing prompting lifecycle
/// does, then hand it to the set, which prepares every secondary.
fn prepare_all(
    set: &mut ProjectWorktreeSet,
    _git: &GitEngine,
    _root: &Path,
    sink: &mut Sink,
) -> Result<Vec<RepoCheckout>, CommandError> {
    let mut primary = set.primary_lifecycle().expect("writable run isolates");
    primary.allocate(sink).unwrap();
    set.after_primary(primary.worktree_path().to_path_buf(), true, sink)
}

fn plan_for(
    f: &super::launch_plan::Fixture,
    checkouts: &[RepoCheckout],
) -> Arc<ResolvedProjectWorkspace> {
    try_plan_for(f, checkouts).unwrap()
}

fn try_plan_for(
    f: &super::launch_plan::Fixture,
    checkouts: &[RepoCheckout],
) -> Result<Arc<ResolvedProjectWorkspace>, CommandError> {
    resolve_launch_plan(
        &f.session,
        &Runtime::new(),
        &f.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: None,
            other_guest_paths: vec![],
            checkouts,
        },
    )
    .map(|plan| plan.expect("project session"))
}

#[test]
fn two_writable_bindings_get_isolated_worktrees_at_stable_slug_paths() {
    let s = crate::support::sandbox(
        "command::project::worktrees::two_writable_bindings_get_isolated_worktrees_at_stable_slug_paths",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    assert!(set.is_isolated());
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();

    // One worktree per binding, in project order, with ownership recorded.
    assert_eq!(checkouts.len(), 2);
    for (checkout, binding) in checkouts.iter().zip(&f.pin.bindings) {
        assert_eq!(checkout.binding, binding.id);
        assert_eq!(checkout.original_root, binding.host_root);
        assert_ne!(checkout.run_checkout, binding.host_root);
        assert!(checkout.run_checkout.join(".git").is_file());
        assert!(checkout.created_by_run);
        assert!(checkout.base.is_some());
        assert!(!checkout.branch.is_empty());
    }

    if cfg!(windows) {
        let error = try_plan_for(&f, &checkouts).unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        return;
    }

    // The plan substitutes each worktree at its binding's stable slug path.
    let plan = plan_for(&f, &checkouts);
    let guests: Vec<_> = plan.repos().iter().map(|r| r.guest_path.clone()).collect();
    assert_eq!(
        guests,
        [
            PathBuf::from("/workspace/repos/api"),
            PathBuf::from("/workspace/repos/web")
        ]
    );
    for (repo, checkout) in plan.repos().iter().zip(&checkouts) {
        assert_eq!(repo.host_path, checkout.run_checkout);
        assert_eq!(repo.original_root, checkout.original_root);
        assert!(repo.git_dirs.contains(&checkout.git_common_dir));
    }
    reverify_launch_plan(&plan, &Runtime::new(), &f.git).unwrap();

    // Setup, step, retry and recovery all see the same binding map.
    let setup = ProjectLaunchView::new(
        Arc::clone(&plan),
        "phase",
        plan.primary_cwd(),
        plan.access(),
    )
    .unwrap();
    let step = awman::command::commands::exec_workflow::step_project_view(
        Some(&plan),
        Some("web"),
        None,
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let retry = awman::command::commands::exec_workflow::step_project_view(
        Some(&plan),
        Some("web"),
        None,
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    // Views may have separate Arcs (for mount/access narrowing), but every
    // retry must use the invocation's same pinned checkout identities.
    assert_eq!(
        step.0.as_ref().unwrap().repos(),
        retry.0.as_ref().unwrap().repos()
    );
    assert_eq!(step.1.as_deref(), Some(Path::new("/workspace/repos/web")));
    assert_eq!(setup.plan().repos(), plan.repos());
    let recovered = ResolvedProjectWorkspace::from_persisted(&plan.to_persisted()).unwrap();
    let mut expected = checkouts.clone();
    for checkout in &mut expected {
        checkout.created_by_run = false;
    }
    assert_eq!(recovered.checkouts(), expected);
    assert_eq!(recovered.repos(), plan.repos());
    assert_eq!(recovered.primary_cwd(), plan.primary_cwd());
    // Historical snapshots omitted branch ownership. Refuse them with an
    // explicit recovery route rather than reconstructing or adopting names.
    let mut old: serde_json::Value = serde_json::from_str(&plan.to_persisted()).unwrap();
    old["checkouts"][0]["branch"] = serde_json::json!("");
    let error = ResolvedProjectWorkspace::from_persisted(&old.to_string()).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("--branch") && message.contains("--worktree"),
        "{message}"
    );
}

#[test]
fn second_repository_failure_removes_only_new_unused_worktrees() {
    let s = crate::support::sandbox(
        "command::project::worktrees::second_repository_failure_removes_only_new_unused_worktrees",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    // Inject a failure for the second repository: something already occupies
    // its worktree path, which this attempt did not create and must not touch.
    let web_root = f.pin.bindings[1].host_root.clone();
    let occupied = git.worktree_path_by_name(&web_root, "awman-demo").unwrap();
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("keep.txt"), "not ours\n").unwrap();

    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let primary = set.primary_lifecycle().unwrap();
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    assert!(checkouts.iter().all(|c| c.branch == "awman/demo-2"));
    assert!(primary.worktree_path().exists());
    assert_eq!(
        std::fs::read_to_string(occupied.join("keep.txt")).unwrap(),
        "not ours\n"
    );
}

#[test]
fn dirty_worktrees_are_retained_and_secondaries_are_reported_not_published() {
    let s = crate::support::sandbox(
        "command::project::worktrees::dirty_worktrees_are_retained_and_secondaries_are_reported_not_published",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    let (primary, web) = (&checkouts[0], &checkouts[1]);

    // A dirty primary survives rollback; the clean, unused secondary does not.
    std::fs::write(primary.run_checkout.join("agent.txt"), "work\n").unwrap();
    let kept = set.rollback(&checkouts, &mut sink);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].slug, "api");
    assert!(kept[0].dirty);
    assert!(primary.run_checkout.join("agent.txt").is_file());
    assert!(!web.run_checkout.exists());

    // The first invocation has ended.
    drop(set);
    // A fresh run: secondary changes are retained and reported with their
    // location; finalize never merges, pushes or removes the primary.
    std::fs::remove_file(primary.run_checkout.join("agent.txt")).unwrap();
    git.remove_worktree_logged(&root, &primary.run_checkout, &mut sink)
        .unwrap();
    git.delete_branch_logged(&root, &primary.branch, &mut sink)
        .unwrap();
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    std::fs::write(checkouts[1].run_checkout.join("change.txt"), "web\n").unwrap();
    let mut report = Sink::default();
    let outcome = set.finalize_secondaries(&mut report);
    assert_eq!(outcome.retained.len(), 1);
    let retained = &outcome.retained[0];
    assert_eq!(retained.slug, "web");
    assert_eq!(retained.path, checkouts[1].run_checkout);
    assert!(retained.dirty);
    assert!(retained.path.join("change.txt").is_file());
    // Finalization returns these facts to the command's single per-binding
    // summary; it no longer emits a duplicate legacy retained-checkout line.
    // The primary is left for its own (existing) finalize path.
    assert!(checkouts[0].run_checkout.exists());
    // No git command touched a remote.
    assert!(!report
        .0
        .iter()
        .chain(&sink.0)
        .any(|m| m.contains("git push")));
}

#[test]
fn an_unused_worktree_with_a_populated_submodule_is_kept_and_named() {
    use awman_test_support::fixtures::RepoBuilder;
    let s = crate::support::sandbox(
        "command::project::worktrees::an_unused_worktree_with_a_populated_submodule_is_kept_and_named",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    // Git for Windows doesn't work in a directory with a `\\?\` path.
    let plain = |path: &Path| {
        let path = path.to_str().unwrap();
        PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(path))
    };
    let web_root = plain(&f.pin.bindings[1].host_root);
    let sub = |root: &Path| {
        RepoBuilder::at(&s, plain(root).join("sub"))
            .file("f", "f")
            .init();
    };
    sub(&web_root);
    // awman's own commit leaves a nested repository out, so Git records it.
    for args in [
        &["add", "sub"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@awman.invalid",
            "commit",
            "-q",
            "-m",
            "record sub",
        ],
    ] {
        s.command("git")
            .args(args)
            .current_dir(&web_root)
            .run()
            .assert_success();
    }
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let root = f.pin.primary_binding().host_root.clone();
    let mut sink = Sink::default();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    // The source checkout's submodule was not looked into either.
    let notice = "sub: awman did not check inside";
    assert!(sink.0.iter().any(|m| m.starts_with(notice)));
    let web = &checkouts[1].run_checkout;
    // The same content, date and author give the recorded commit.
    sub(web);
    assert!(git.is_clean(web).unwrap());

    let mut report = Sink::default();
    let outcome = set.finalize_secondaries(&mut report);

    assert_eq!(outcome.retained.len(), 1, "{:#?}", report.0);
    assert!(web.join("sub/f").is_file());
    let naming = |start: &str| report.0.iter().filter(|m| m.starts_with(start)).count();
    assert_eq!(naming(notice), 1);
    assert_eq!(naming("kept worktree "), 1, "{:#?}", report.0);

    // Kept for another reason, or because a publication asked for it: the
    // report of its state still names the submodule, once.
    std::fs::write(web.join("work"), "work").unwrap();
    for requested in [&[][..], &[checkouts[1].binding][..]] {
        let mut report = Sink::default();
        let outcome = set.finalize_secondaries_retaining(requested, &mut report);
        assert_eq!(outcome.retained.len(), 1, "{:#?}", report.0);
        assert!(outcome.retained[0].dirty);
        let named = report.0.iter().filter(|m| m.starts_with(notice)).count();
        assert_eq!(named, 1, "{requested:?}: {:#?}", report.0);
    }
}

#[test]
fn plain_directory_bindings_are_refused_before_any_worktree_is_created() {
    let s = crate::support::sandbox(
        "command::project::worktrees::plain_directory_bindings_are_refused_before_any_worktree_is_created",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut pin = f.pin.clone();
    pin.bindings[1].is_git = false;
    let error = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .err()
    .unwrap();
    assert!(
        matches!(error, CommandError::ProjectWorktreePlainDirectory { ref slug } if slug == "web"),
        "{error:?}"
    );
    let root = f.pin.primary_binding().host_root.clone();
    assert_eq!(git.list_worktrees(&root).unwrap().len(), 1);
    // A read-only run mounts the direct checkouts and isolates nothing.
    let read_only = ProjectWorktreePlan::new(
        git,
        &pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadOnly,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    assert!(!read_only.is_isolated());
    assert!(read_only.primary_lifecycle().is_none());
}

#[test]
fn rollback_never_deletes_a_branch_that_existed_before_the_run() {
    let s = crate::support::sandbox(
        "command::project::worktrees::rollback_never_deletes_a_branch_that_existed_before_the_run",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    let plan = || {
        ProjectWorktreePlan::new(
            Arc::clone(&git),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
    };
    let branch = plan().primary_lifecycle().unwrap().branch().to_string();

    // An existing, unmerged run branch with valuable work and no worktree.
    let original = git.current_branch(&root).unwrap();
    git.create_branch_from_logged(&root, &branch, "HEAD", &mut sink)
        .unwrap();
    std::fs::write(root.join("valuable.txt"), "pre-existing unmerged work\n").unwrap();
    git.commit_all_logged(&root, "valuable pre-existing commit", &mut sink)
        .unwrap();
    git.checkout_or_create_branch_logged(&root, &original, &mut sink)
        .unwrap();
    assert!(!root.join("valuable.txt").exists());

    // The secondary's worktree path is occupied, so preparation fails after
    // the primary worktree was created on the pre-existing branch.
    let occupied = git
        .worktree_path_by_name(&f.pin.bindings[1].host_root, "awman-demo")
        .unwrap();
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("keep.txt"), "not ours\n").unwrap();

    let mut set = plan();
    let primary = set.primary_lifecycle().unwrap();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    assert!(checkouts.iter().all(|c| c.branch == "awman/demo-2"));
    assert!(primary.worktree_path().exists());
    assert!(!primary.worktree_path().join("valuable.txt").exists());
    assert!(git.branch_exists(&root, &branch));
    let check = s.work().join("check-branch");
    git.create_worktree_logged(&root, &check, &branch, &mut sink)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(check.join("valuable.txt")).unwrap(),
        "pre-existing unmerged work\n"
    );
    assert!(occupied.join("keep.txt").is_file());
}

/// `git worktree add -b` creates its branch before it makes the worktree.
/// When that fails afterwards (a full disk in the field; a read-only parent
/// directory here) the branch it created is removed, so a retry is not
/// refused by a stray branch no worktree uses.
#[cfg(unix)]
#[test]
fn a_failed_worktree_add_removes_the_branch_it_created() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::project::worktrees::a_failed_worktree_add_removes_the_branch_it_created",
    );
    let f = fixture(&s, false, false);
    let git = GitEngine::with_env(f.env.clone());
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();

    let parent = s.work().join("locked");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o500)).unwrap();
    let path = parent.join("doomed");
    let result = git.create_worktree_logged(&root, &path, "doomed", &mut sink);
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();

    let err = result.expect_err("a read-only parent refuses the worktree");
    assert!(err.to_string().contains("git worktree add failed"), "{err}");
    assert!(!git.branch_exists(&root, "doomed"), "{err}");
    assert!(!path.exists());
}

/// Behaviour review F05: two projects that share repositories and run an
/// identically named workflow never address the same worktree or branch.
#[test]
fn workflow_worktree_names_ignore_project_labels() {
    let s = crate::support::sandbox(
        "command::project::worktrees::workflow_worktree_names_ignore_project_labels",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut other = f.pin.clone();
    other.dir_name = awman::data::project::ProjectDirName::parse("search").unwrap();
    let plan = |pin: &awman::data::project::ProjectPin| {
        ProjectWorktreePlan::new(
            Arc::clone(&git),
            pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
        .primary_lifecycle()
        .unwrap()
    };
    let (a, b) = (plan(&f.pin), plan(&other));
    assert_eq!(a.worktree_path(), b.worktree_path());
    assert_eq!(a.branch(), "awman/demo");
    assert_eq!(a.branch(), b.branch());
    // A project's name stays stable for the same workflow (resume).
    assert_eq!(plan(&f.pin).worktree_path(), a.worktree_path());
}

/// Behaviour review F02: every container of one invocation shares the image
/// identities recorded by its first container, through every view of the
/// plan, so a rebuild mid-run is refused instead of silently used. A new
/// invocation starts unpinned.
#[test]
fn every_view_of_an_invocation_shares_its_image_pins() {
    let s = crate::support::sandbox(
        "command::project::worktrees::every_view_of_an_invocation_shares_its_image_pins",
    );
    let f = fixture(&s, false, false);
    let plan = plan_for(&f, &[]);
    let setup = ProjectLaunchView::new(
        Arc::clone(&plan),
        "phase",
        plan.primary_cwd(),
        plan.access(),
    )
    .unwrap();
    let (step, _) = awman::command::commands::exec_workflow::step_project_view(
        Some(&plan),
        Some("web"),
        None,
        WorkspaceAccess::ReadOnly,
    )
    .unwrap();
    let step = step.unwrap();
    let image = "awman-project-payments:latest";
    setup.plan().pin_image(image, "sha256:one").unwrap();
    step.pin_image(image, "sha256:one").unwrap();
    let error = step.pin_image(image, "sha256:two").unwrap_err();
    assert!(
        error.to_string().contains("changed while this invocation"),
        "{error}"
    );
    assert!(plan.pin_image(image, "sha256:two").is_err());
    // Another image is pinned independently.
    plan.pin_image("awman-project-payments-codex:latest", "sha256:two")
        .unwrap();
    // The next invocation resolves its own plan and pins afresh.
    plan_for(&f, &[]).pin_image(image, "sha256:two").unwrap();
}

/// Behaviour review F03/F04: a named project's workflow state is private to
/// the project (outside the bound repositories) and keyed by the project
/// revision it was admitted with, so a paused run is resumed only while the
/// project's metadata and configuration are unchanged.
#[test]
fn workflow_state_is_private_and_bound_to_the_admitted_project_revision() {
    let s = crate::support::sandbox(
        "command::project::worktrees::workflow_state_is_private_and_bound_to_the_admitted_project_revision",
    );
    let f = fixture(&s, false, false);
    let root = f.pin.primary_binding().host_root.clone();
    let state = |pin: &awman::data::project::ProjectPin| {
        awman::data::workflow_state_store::project_state_root(&f.env, pin, &root).unwrap()
    };
    let admitted = state(&f.pin);
    let data = awman::data::fs::data_paths::data_home(&f.env).unwrap();
    assert!(admitted.starts_with(&data));
    for binding in &f.pin.bindings {
        assert!(!admitted.starts_with(&binding.host_root));
    }
    // Same project, same revision, same root: the same state (resume).
    assert_eq!(state(&f.pin), admitted);
    // An edited project configuration or metadata: never the paused state.
    let mut edited = f.pin.clone();
    edited.config_revision = awman::data::project::ProjectRevision::of_bytes(b"{\"edited\":true}");
    assert_ne!(state(&edited), admitted);
    let mut rebound = f.pin.clone();
    rebound.metadata_digest = "another-binding-set".into();
    assert_ne!(state(&rebound), admitted);
    // The superseded run's progress is discarded once, with a report.
    std::fs::create_dir_all(admitted.join(".awman/workflows")).unwrap();
    std::fs::write(admitted.join(".awman/workflows/run.json"), "{}").unwrap();
    let discard = |pin: &awman::data::project::ProjectPin| {
        awman::data::workflow_state_store::discard_superseded_project_states(&f.env, pin, &root)
            .unwrap()
    };
    assert!(!discard(&f.pin), "the current revision's state is kept");
    assert!(admitted.join(".awman/workflows/run.json").is_file());
    assert!(discard(&edited));
    assert!(!admitted.exists());
    assert!(!discard(&edited), "reported only once");
    // Another project sharing the same primary repository.
    let mut other = f.pin.clone();
    other.project_id = awman::data::project::ProjectId::new();
    assert_ne!(state(&other), admitted);
}

/// Security review M2: the roots excluded from the host-agent credential
/// ping cover every secondary binding, its run checkout and Git
/// directories, and the setup folder, not only the primary.
#[test]
fn host_ping_exclusions_cover_every_binding_checkout_and_setup() {
    let s = crate::support::sandbox(
        "command::project::worktrees::host_ping_exclusions_cover_every_binding_checkout_and_setup",
    );
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    let checkouts = prepare_all(&mut set, &git, &root, &mut sink).unwrap();
    if cfg!(windows) {
        let error = try_plan_for(&f, &checkouts).unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        let pinned = f.pin.host_roots();
        assert!(pinned.contains(&f.pin.bindings[1].host_root));
        assert!(pinned.contains(&f.pin.setup_root.path().to_path_buf()));
        return;
    }
    let plan = plan_for(&f, &checkouts);
    let roots = plan.host_roots();
    for binding in &f.pin.bindings {
        assert!(roots.contains(&binding.host_root), "{binding:?}");
    }
    for checkout in &checkouts {
        assert!(roots.contains(&checkout.run_checkout));
        assert!(roots.contains(&checkout.git_common_dir));
    }
    let pinned = f.pin.host_roots();
    assert!(pinned.contains(&f.pin.bindings[1].host_root));
    assert!(pinned.contains(&f.pin.setup_root.path().to_path_buf()));
}

/// A secondary that was created but cannot then be verified is kept and
/// named, never force-removed: a concurrent writer's changes survive (review
/// finding: verification failure bypassed the conservative guard).
#[cfg(unix)]
#[test]
fn an_unverifiable_new_secondary_is_kept_with_concurrent_changes() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::project::worktrees::an_unverifiable_new_secondary_is_kept_with_concurrent_changes",
    );
    let f = fixture(&s, false, false);
    let plain = GitEngine::with_env(f.env.clone());
    let web_root = f.pin.bindings[1].host_root.clone();
    let web_tree = plain
        .worktree_path_by_name(&web_root, "awman-demo")
        .unwrap();
    let real = s
        .command("sh")
        .args(["-c", "command -v git"])
        .run()
        .stdout_text();
    let bin = s.work().join("verify-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mark = s.work().join("verify-fails");
    // After the secondary's `worktree add`, another writer edits it, and the
    // ownership check that follows fails.
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\ncase \" $* \" in\n *\" --git-common-dir \"*) [ -f '{mark}' ] && exit 1;;\nesac\n'{real}' \"$@\"\nrc=$?\ncase \" $* \" in\n *\" worktree add \"*'{tree}'*) if [ $rc -eq 0 ]; then echo concurrent > '{tree}/concurrent.txt'; touch '{mark}'; fi;;\nesac\nexit $rc\n",
            mark = mark.display(),
            real = real.trim(),
            tree = web_tree.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut vars: std::collections::BTreeMap<String, String> = s
        .env()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let path = format!("{}:{}", bin.display(), vars.get("PATH").unwrap());
    vars.insert("PATH".into(), path);
    let git = Arc::new(GitEngine::with_env(
        awman::data::config::env::EnvSnapshot::from_full_env(vars)
            .with_invocation(s.work(), vec!["awman".into()]),
    ));
    let mut set = ProjectWorktreePlan::new(
        Arc::clone(&git),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let root = f.pin.primary_binding().host_root.clone();
    assert!(prepare_all(&mut set, &plain, &root, &mut sink).is_err());
    assert!(mark.exists(), "the injected failure ran");
    assert_eq!(
        std::fs::read_to_string(web_tree.join("concurrent.txt")).unwrap(),
        "concurrent\n"
    );
    assert!(
        sink.0
            .iter()
            .any(|m| m.contains("kept worktree") && m.contains(&web_tree.display().to_string())),
        "{:?}",
        sink.0
    );
}

mod recreation;
mod teardown_effects;

use awman::command::commands::worktree_lifecycle::{
    DirtyMergeTargetDecision, ExistingWorktreeChoice, ExistingWorktreeDecision, MergeFailure,
    PostWorkflowWorktreeAction, PostWorkflowWorktreePrompt, PreWorktreeDecision,
    WorktreeLifecycleFrontend, WorktreeMergeMode,
};

struct SourceReview {
    roots: Vec<PathBuf>,
    git: Arc<GitEngine>,
    decisions: std::collections::VecDeque<PreWorktreeDecision>,
    asked: Vec<PathBuf>,
}
impl UserMessageSink for SourceReview {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl GitFrontend for SourceReview {}
impl WorktreeLifecycleFrontend for SourceReview {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        repository: &Path,
        files: &[String],
        _: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        assert!(!files.is_empty());
        for root in &self.roots {
            assert_eq!(
                self.git.list_worktrees(root).unwrap().len(),
                1,
                "review must finish before allocation"
            );
        }
        self.asked.push(repository.to_path_buf());
        Ok(self
            .decisions
            .pop_front()
            .expect("one decision per dirty repository"))
    }
    fn ask_existing_worktree(
        &mut self,
        _: &Path,
        _: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        panic!("fresh run")
    }
    fn report_worktree_created(&mut self, _: &Path, _: &str) {}
    fn ask_post_workflow_action(
        &mut self,
        _: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError> {
        panic!("preparation only")
    }
    fn ask_worktree_commit_before_merge(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<Option<String>, CommandError> {
        panic!("preparation only")
    }
    fn ask_merge_mode(&mut self, _: &str) -> Result<WorktreeMergeMode, CommandError> {
        panic!("preparation only")
    }
    fn ask_dirty_merge_target(
        &mut self,
        _: &str,
        _: &[String],
        _: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        panic!("preparation only")
    }
    fn ask_launch_merge_fix_agent(&mut self, _: &MergeFailure) -> Result<bool, CommandError> {
        panic!("preparation only")
    }
    fn confirm_worktree_cleanup(&mut self, _: &str, _: &Path) -> Result<bool, CommandError> {
        panic!("preparation only")
    }
    fn report_merge_conflict(&mut self, _: &str, _: &Path, _: &Path) {}
    fn report_worktree_discarded(&mut self, _: &str) {}
    fn report_worktree_kept(&mut self, _: &Path, _: &str) {}
}

#[tokio::test]
async fn every_dirty_binding_is_reviewed_before_allocation_with_independent_decisions() {
    let s = crate::support::sandbox("command::project::worktrees::every_dirty_binding_is_reviewed_before_allocation_with_independent_decisions");
    let f = super::launch_plan::fixture_with(&s, false, false, &["docs", "clean"]);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let roots: Vec<_> = f.pin.bindings.iter().map(|b| b.host_root.clone()).collect();
    std::fs::write(roots[0].join("src/lib.rs"), "// primary edits\n").unwrap();
    std::fs::write(roots[1].join("untracked.txt"), "leave here\n").unwrap();
    std::fs::write(roots[2].join("untracked.txt"), "include me\n").unwrap();
    let mut review = SourceReview {
        roots: roots.clone(),
        git: git.clone(),
        asked: vec![],
        decisions: [
            PreWorktreeDecision::Commit {
                message: "primary WIP".into(),
            },
            PreWorktreeDecision::UseLastCommit,
            PreWorktreeDecision::Commit {
                message: "docs WIP".into(),
            },
        ]
        .into(),
    };
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let (_, guard) = set
        .prepare(&mut review, ExistingWorktreeChoice::Ask, false)
        .unwrap()
        .unwrap();
    guard.transfer();
    let checkouts = set.checkouts().to_vec();
    assert_eq!(review.asked, roots[..3]);
    assert!(review.decisions.is_empty());
    assert_eq!(checkouts.len(), 4);
    let checkout = |index: usize| {
        &checkouts
            .iter()
            .find(|c| c.binding == f.pin.bindings[index].id)
            .unwrap()
            .run_checkout
    };
    assert_eq!(
        std::fs::read_to_string(checkout(0).join("src/lib.rs")).unwrap(),
        "// primary edits\n"
    );
    assert!(!checkout(1).join("untracked.txt").exists());
    assert!(roots[1].join("untracked.txt").exists());
    assert_eq!(
        std::fs::read_to_string(checkout(2).join("untracked.txt")).unwrap(),
        "include me\n"
    );
    assert!(git.is_clean(&roots[0]).unwrap());
    assert!(git.is_clean(&roots[2]).unwrap());
}

#[tokio::test]
async fn aborting_a_secondary_status_review_creates_no_worktrees() {
    let s = crate::support::sandbox(
        "command::project::worktrees::aborting_a_secondary_status_review_creates_no_worktrees",
    );
    let f = super::launch_plan::fixture_with(&s, false, false, &["docs"]);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let roots: Vec<_> = f.pin.bindings.iter().map(|b| b.host_root.clone()).collect();
    for root in &roots {
        std::fs::write(root.join("untracked.txt"), "untouched\n").unwrap();
    }
    let mut review = SourceReview {
        roots: roots.clone(),
        git: git.clone(),
        asked: vec![],
        decisions: [
            PreWorktreeDecision::UseLastCommit,
            PreWorktreeDecision::Abort,
        ]
        .into(),
    };
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    assert!(matches!(
        set.prepare(&mut review, ExistingWorktreeChoice::Ask, false),
        Err(CommandError::Aborted)
    ));
    assert_eq!(review.asked, roots[..2]);
    for root in &roots {
        assert_eq!(git.list_worktrees(root).unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("untracked.txt")).unwrap(),
            "untouched\n"
        );
    }
}

#[tokio::test]
async fn secondary_collision_after_planning_advances_the_whole_production_allocation() {
    use awman::command::commands::api_server::event_bus::EventBus;
    use awman::command::commands::worktree_lifecycle::ExistingWorktreeChoice;
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let s = crate::support::sandbox("command::project::worktrees::secondary_collision_after_planning_advances_the_whole_production_allocation");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap()
    .lease()
    .unwrap();
    git.create_branch_from_logged(
        &f.pin.bindings[1].host_root,
        "awman/demo",
        "HEAD",
        &mut Sink::default(),
    )
    .unwrap();
    let bus = EventBus::new(128);
    let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let (_, guard) = set
        .prepare(&mut frontend, ExistingWorktreeChoice::Ask, false)
        .unwrap()
        .unwrap();
    guard.transfer();
    assert!(set
        .checkouts()
        .iter()
        .all(|checkout| checkout.branch == "awman/demo-2"));
    assert_eq!(set.primary_lifecycle().unwrap().branch(), "awman/demo-2");
    assert!(!git
        .try_branch_exists(&f.pin.primary_binding().host_root, "awman/demo")
        .unwrap());
    let another = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap()
    .lease();
    assert!(
        matches!(another, Err(ref error) if error.code() == "workflow_run_in_progress"),
        "a suffix must not change the owner's lease"
    );
    let owner = set
        .primary_lifecycle()
        .unwrap()
        .naming_plan()
        .inputs
        .owner
        .clone();
    let store =
        awman::data::checkout_allocation::CheckoutAllocationStore::from_env(&f.env).unwrap();
    for checkout in set.checkouts() {
        assert_eq!(
            store
                .load(&checkout.original_root, &owner)
                .unwrap()
                .unwrap()
                .branch,
            checkout.branch
        );
    }
}
