//! Completed workflow state, over real state files and run leases.

use std::path::{Path, PathBuf};

use awman_test_support::{TestCase, TestSandbox};

use super::*;
use crate::data::workflow_state::StepState;
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::worktrees::testing::{
    assert_kept, assert_path_eligibility, assert_path_removal, assert_retained, inputs, request,
};

macro_rules! sandbox {
    ($name:literal) => {
        TestSandbox::for_test(TestCase::component(concat!(
            "engine::cleanup::workflow_state::tests::",
            $name
        )))
    };
}

struct Fixture {
    inputs: RootInputs,
    repo: PathBuf,
    source: WorkflowStateCleanup,
}

impl Fixture {
    fn new(s: &TestSandbox) -> Self {
        let repo = s.work().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        let inputs = inputs(s, Some(&repo));
        Self {
            source: WorkflowStateCleanup::with_inputs(inputs.clone()).unwrap(),
            inputs,
            repo,
        }
    }

    fn run(&self, name: &str, step: StepState) -> (WorkflowState, PathBuf) {
        let mut state = WorkflowState::new(name.into(), &[], "hash".into(), None);
        state.set_status("build", step);
        let store = WorkflowStateStore::at_git_root(&self.repo);
        store.save(&state).unwrap();
        let path = store.path_for(&state).unwrap();
        (state, path)
    }

    /// The candidate for the entry at `path`, if it is listed.
    fn find(&self, path: &Path) -> Option<CleanupCandidate> {
        let name = path.file_name().unwrap();
        self.source
            .inventory(&request(&self.inputs))
            .candidates
            .into_iter()
            .find(|c| match &c.identity {
                ResourceIdentity::ConfinedPath { relative, .. } => {
                    relative.file_name() == Some(name)
                }
                _ => false,
            })
    }

    fn remove(&self, candidate: &CleanupCandidate) -> RemovalOutcome {
        self.source
            .remove_by_identity(candidate, &request(&self.inputs))
    }
}

#[test]
fn only_a_finished_state_that_did_not_change_is_removed() {
    let s = sandbox!("only_a_finished_state_that_did_not_change_is_removed");
    let f = Fixture::new(&s);
    let (_, finished) = f.run("finished", StepState::Succeeded);
    let (_, cancelled) = f.run("cancelled", StepState::Cancelled);
    let (_, rewritten) = f.run("rewritten", StepState::Succeeded);

    let kept = f.find(&cancelled).unwrap();
    assert_retained(&kept, RetainKind::Active, "can be resumed");

    let candidate = f.find(&rewritten).unwrap();
    let text = std::fs::read_to_string(&rewritten).unwrap();
    std::fs::write(&rewritten, format!("{text}\n")).unwrap();
    assert_kept(f.remove(&candidate), RetainKind::Changed, "changed");
    assert!(rewritten.exists());

    let candidate = f.find(&finished).unwrap();
    assert_path_eligibility(&candidate);
    assert_path_removal(f.remove(&candidate), &finished);
    if cfg!(unix) {
        assert_eq!(f.remove(&candidate), RemovalOutcome::AlreadyAbsent);
    } else {
        assert_path_removal(f.remove(&candidate), &finished);
    }

    // An unreadable state is kept, and so is everything it might refer to.
    let (_, other) = f.run("other", StepState::Succeeded);
    let broken = finished.with_file_name("broken.json");
    std::fs::write(&broken, "{").unwrap();
    let kept = f.find(&broken).unwrap();
    assert_retained(&kept, RetainKind::UnreadableMetadata, "not a readable");
    assert!(!f.find(&other).unwrap().is_eligible());
}

#[cfg(unix)]
#[test]
fn links_foreign_files_and_a_held_lease_keep_a_state() {
    let s = sandbox!("links_foreign_files_and_a_held_lease_keep_a_state");
    let f = Fixture::new(&s);
    let (state, path) = f.run("leased", StepState::Succeeded);
    let outside = s.work().join("outside.json");
    std::fs::copy(&path, &outside).unwrap();
    let link = path.with_file_name("link.json");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(f.find(&link).is_none(), "a link is not a state");

    // A directory with a file awman did not write.
    let dir = path.with_file_name("mixed");
    std::fs::create_dir(&dir).unwrap();
    std::fs::copy(&path, dir.join("state.json")).unwrap();
    std::fs::write(dir.join("mine.txt"), "keep").unwrap();
    let kept = f.find(&dir).unwrap();
    assert_retained(&kept, RetainKind::NotOwned, "does not recognize");

    let candidate = f.find(&path);
    let _lease = ContextDirResolver::from_env(&f.inputs.env)
        .unwrap()
        .workflow_lease(state.invocation_id)
        .unwrap();
    assert_retained(&f.find(&path).unwrap(), RetainKind::LockBusy, "lease");
    // Reviewed before the lease was taken, removed while it is held.
    let outcome = f.remove(&candidate.unwrap());
    assert!(
        matches!(outcome, RemovalOutcome::Retained(_)),
        "{outcome:?}"
    );
    assert!(path.exists() && outside.exists());
}

#[test]
fn changed_workflow_copy_keeps_directory() {
    let s = sandbox!("changed_workflow_copy_keeps_directory");
    let f = Fixture::new(&s);
    let (_, path) = f.run("copy", StepState::Succeeded);
    let dir = path.with_file_name("copy-dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::rename(path, dir.join("state.json")).unwrap();
    let reviewed = f.find(&dir).unwrap();
    assert_path_eligibility(&reviewed);
    std::fs::write(dir.join("workflow.toml"), "title = 'new'").unwrap();
    assert!(matches!(f.remove(&reviewed), RemovalOutcome::Retained(_)));
    assert!(dir.exists());
}

#[test]
fn incomplete_or_incompatible_step_indexes_cannot_prove_completion() {
    let s = sandbox!("incomplete_or_incompatible_step_indexes_cannot_prove_completion");
    let f = Fixture::new(&s);
    let (mut state, path) = f.run("missing", StepState::Succeeded);
    state
        .steps
        .push(crate::data::workflow_state::WorkflowStepInfo {
            name: "lost".into(),
            depends_on: Vec::new(),
            agent: None,
            model: None,
        });
    let store = WorkflowStateStore::at_git_root(&f.repo);
    store.save(&state).unwrap();
    assert!(!f.find(&path).unwrap().is_eligible());
    state.steps.clear();
    state.schema_version += 1;
    store.save(&state).unwrap();
    assert!(!f.find(&path).unwrap().is_eligible());
}
