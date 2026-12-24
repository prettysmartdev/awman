//! Workflow context directories, over real state stores and leases.

use std::path::{Path, PathBuf};

use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

use super::*;
use crate::data::context::WorkflowRunRecord;
use crate::data::workflow_state::{StepState, WorkflowState};
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::worktrees::testing::{
    assert_kept, assert_path_eligibility, assert_path_removal, assert_retained, candidate, inputs,
    request,
};

macro_rules! sandbox {
    ($name:literal) => {
        TestSandbox::for_test(TestCase::component(concat!(
            "engine::cleanup::workflow_context::tests::",
            $name
        )))
    };
}

struct Fixture {
    inputs: RootInputs,
    contexts: ContextDirResolver,
    source: WorkflowContextCleanup,
}

impl Fixture {
    fn new(s: &TestSandbox, repo: Option<&Path>) -> Self {
        let inputs = inputs(s, repo);
        Self {
            contexts: ContextDirResolver::from_env(&inputs.env).unwrap(),
            source: WorkflowContextCleanup::with_inputs(inputs.clone()).unwrap(),
            inputs,
        }
    }

    /// A run in `root` whose only step is in `step`, with its context
    /// directory. Returns its state file.
    fn run(&self, root: &Path, name: &str, step: StepState) -> (Uuid, PathBuf) {
        let mut state = WorkflowState::new(name.into(), &[], "hash".into(), None);
        state.set_status("build", step);
        let store = WorkflowStateStore::at_git_root(root);
        store.save(&state).unwrap();
        let path = store.path_for(&state).unwrap();
        self.contexts
            .record_workflow_run(&WorkflowRunRecord::new(
                state.invocation_id,
                root.to_path_buf(),
                path.clone(),
            ))
            .unwrap();
        self.directory(state.invocation_id);
        (state.invocation_id, path)
    }

    fn directory(&self, run: Uuid) -> PathBuf {
        let dir = self.contexts.workflow_dir(run);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "scratch").unwrap();
        dir
    }

    fn candidate(&self, run: Uuid) -> CleanupCandidate {
        candidate(&self.source, &self.inputs, &run.to_string())
    }

    fn remove(&self, candidate: &CleanupCandidate) -> RemovalOutcome {
        self.source
            .remove_by_identity(candidate, &request(&self.inputs))
    }
}

fn failed() -> StepState {
    StepState::Failed {
        exit_code: 1,
        error_message: None,
    }
}

#[test]
fn finished_and_orphaned_runs_are_removed_and_resumable_ones_kept() {
    let s = sandbox!("finished_and_orphaned_runs_are_removed_and_resumable_ones_kept");
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let f = Fixture::new(&s, Some(repo.path()));
    let (finished, _) = f.run(repo.path(), "finished", StepState::Succeeded);
    let (orphan, state) = f.run(repo.path(), "orphan", failed());
    std::fs::remove_file(state).unwrap();
    let kept = [
        f.run(repo.path(), "failed", failed()).0,
        f.run(repo.path(), "cancelled", StepState::Cancelled).0,
        f.run(
            repo.path(),
            "running",
            StepState::Running { container_id: None },
        )
        .0,
    ];

    for run in kept {
        let candidate = f.candidate(run);
        assert_retained(&candidate, RetainKind::Active, "can be resumed");
        assert!(matches!(f.remove(&candidate), RemovalOutcome::Retained(_)));
        assert!(f.contexts.workflow_dir(run).exists());
    }
    for run in [finished, orphan] {
        let candidate = f.candidate(run);
        assert_path_eligibility(&candidate);
        assert_path_removal(f.remove(&candidate), &f.contexts.workflow_dir(run));
        assert_eq!(
            f.contexts.workflow_run_record(run).unwrap().is_none(),
            cfg!(unix)
        );
        if cfg!(unix) {
            assert_eq!(f.remove(&candidate), RemovalOutcome::AlreadyAbsent);
        } else {
            assert_path_removal(f.remove(&candidate), &f.contexts.workflow_dir(run));
        }
    }
}

/// The run's repository is not one awman would otherwise know about.
#[test]
fn a_run_whose_state_cannot_be_found_is_not_an_orphan() {
    let s = sandbox!("a_run_whose_state_cannot_be_found_is_not_an_orphan");
    let repo = RepoBuilder::new(&s, "elsewhere").file("a", "a").init();
    let f = Fixture::new(&s, None);
    let (run, _) = f.run(repo.path(), "failed", failed());
    assert_retained(&f.candidate(run), RetainKind::Active, "can be resumed");

    std::fs::rename(repo.path(), s.work().join("unmounted")).unwrap();
    assert_retained(
        &f.candidate(run),
        RetainKind::UnknownReference,
        "is not available",
    );

    let unrecorded = Uuid::new_v4();
    f.directory(unrecorded);
    assert_retained(
        &f.candidate(unrecorded),
        RetainKind::UnknownReference,
        "did not record",
    );

    // A run of an awman without records, finished in a repository it knows.
    let known = RepoBuilder::new(&s, "known").file("a", "a").init();
    let f = Fixture::new(&s, Some(known.path()));
    let (legacy, _) = f.run(known.path(), "legacy", StepState::Succeeded);
    f.contexts.forget_workflow_run(legacy).unwrap();
    let candidate = f.candidate(legacy);
    assert_path_eligibility(&candidate);
    assert_path_removal(f.remove(&candidate), &f.contexts.workflow_dir(legacy));
}

#[test]
fn state_and_leases_are_checked_again_at_removal() {
    let s = sandbox!("state_and_leases_are_checked_again_at_removal");
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let f = Fixture::new(&s, Some(repo.path()));
    let (run, path) = f.run(repo.path(), "wf", StepState::Succeeded);
    let reviewed = f.candidate(run);
    assert_path_eligibility(&reviewed);
    let stale = request(&f.inputs);

    let lease = f.contexts.workflow_lease(run).unwrap();
    assert_retained(&f.candidate(run), RetainKind::LockBusy, "lease");
    assert_kept(
        f.source.remove_by_identity(&reviewed, &stale),
        RetainKind::LockBusy,
        "holds its lease",
    );
    drop(lease);

    let file = f.contexts.workflow_dir(run).join("new");
    std::fs::write(&file, "keep").unwrap();
    assert_kept(f.remove(&reviewed), RetainKind::Changed, "changed");
    std::fs::remove_file(file).unwrap();

    // A command pinned the run after the roots were read.
    let pins = CommandInvocationPins::new(ApiPaths::from_env(&f.inputs.env).unwrap());
    pins.pin("ses", "cmd", 1, run).unwrap();
    assert_kept(
        f.source.remove_by_identity(&reviewed, &stale),
        RetainKind::Referenced,
        "pinned",
    );
    pins.remove("ses", "cmd").unwrap();

    // The run was rewound for a resume after the roots were read.
    let mut state = WorkflowStateStore::read_state_path(&path).unwrap().unwrap();
    state.set_status("build", StepState::Pending);
    WorkflowStateStore::at_git_root(repo.path())
        .save(&state)
        .unwrap();
    assert_kept(
        f.source.remove_by_identity(&reviewed, &stale),
        RetainKind::Active,
        "can be resumed",
    );
    assert!(f.contexts.workflow_dir(run).join("notes.md").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_run_directory_is_rejected() {
    let s = sandbox!("a_symlinked_run_directory_is_rejected");
    let repo = RepoBuilder::new(&s, "app").file("a", "a").init();
    let f = Fixture::new(&s, Some(repo.path()));
    let (run, _) = f.run(repo.path(), "wf", StepState::Succeeded);
    let reviewed = f.candidate(run);
    let dir = f.contexts.workflow_dir(run);
    let target = s.work().join("precious");
    std::fs::rename(&dir, &target).unwrap();
    std::os::unix::fs::symlink(&target, &dir).unwrap();

    let candidate = f.candidate(run);
    assert!(!candidate.is_eligible(), "{candidate:#?}");
    for candidate in [&reviewed, &candidate] {
        assert!(!matches!(
            f.remove(candidate),
            RemovalOutcome::Deleted { .. }
        ));
    }
    assert!(target.join("notes.md").exists());
}

/// What an unfinished run needs is referenced for every other source too,
/// and state that cannot be read makes the answer unknown.
#[test]
fn an_unfinished_run_references_its_image_and_checkout() {
    use crate::data::cleanup::{RootSource, StoreKind};

    let s = sandbox!("an_unfinished_run_references_its_image_and_checkout");
    // Known only through the run's own record.
    let repo = RepoBuilder::new(&s, "elsewhere").file("a", "a").init();
    let f = Fixture::new(&s, None);
    let (_, state) = f.run(repo.path(), "failed", failed());
    let tag = crate::data::image_tags::project_image_tag(repo.path());
    let checkout = repo.path().to_string_lossy().into_owned();
    let roots = request(&f.inputs).roots;
    assert!(roots.unknown_sources().is_empty());
    for (kind, key) in [(RootKind::Image, &tag), (RootKind::Worktree, &checkout)] {
        assert!(
            matches!(
                roots.reference(kind, [key.as_str()]),
                Reference::Referenced { .. }
            ),
            "{key}"
        );
    }

    std::fs::write(&state, "{ not json").unwrap();
    let roots = request(&f.inputs).roots;
    let unknown: Vec<_> = roots.unknown_sources().into_iter().map(|u| u.0).collect();
    assert_eq!(unknown, [RootSource::Workflows]);
    assert_eq!(f.source.store().kind, StoreKind::DataHome);
}
