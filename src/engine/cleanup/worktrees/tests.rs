//! Orphaned worktree directories, against real private Git repositories.

use std::path::{Path, PathBuf};

use awman_test_support::fixtures::{Repo, RepoBuilder};
use awman_test_support::{TestCase, TestSandbox};

use super::testing::{
    assert_kept, assert_path_eligibility, assert_path_removal, assert_retained, candidate, inputs,
    request,
};
use super::*;
use crate::data::checkout_allocation::{
    AllocationOwner, AllocationOwnerKind, NameOrigin, CHECKOUT_ALLOCATION_SCHEMA,
};
use crate::data::checkout_paths::{NamingPolicy, WorktreePaths};
use crate::data::workflow_state::{StepState, WorkflowState};

macro_rules! sandbox {
    ($name:literal) => {
        TestSandbox::for_test(TestCase::component(concat!(
            "engine::cleanup::worktrees::tests::",
            $name
        )))
    };
}

struct Fixture<'a> {
    repo: Repo<'a>,
    root: PathBuf,
    inputs: RootInputs,
    source: WorktreeCleanup,
}

impl<'a> Fixture<'a> {
    fn new(s: &'a TestSandbox) -> Self {
        let repo = RepoBuilder::new(s, "app")
            .file("a", "a")
            .file(".gitignore", "target/\n")
            .init();
        // Allocation keys require the canonical root, including the Windows
        // extended-length prefix returned by canonicalize.
        let root = repo.path().canonicalize().unwrap();
        let inputs = inputs(s, Some(&root));
        let source = WorktreeCleanup::with_inputs(inputs.clone()).unwrap();
        Self {
            repo,
            root,
            inputs,
            source,
        }
    }

    /// A worktree where awman would put it, with its allocation record.
    fn worktree(&self, name: &str) -> PathBuf {
        let path = WorktreePaths::from_env(&self.inputs.env)
            .unwrap()
            .named(&self.root, name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let branch = format!("awman/{name}");
        self.repo.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            path.to_str().unwrap(),
        ]);
        CheckoutAllocationStore::from_env(&self.inputs.env)
            .unwrap()
            .save(&allocation(&self.root, &path, &branch))
            .unwrap();
        path
    }

    /// Leave the directory of `path` behind without a registration, the way
    /// the teardown leak did: Git had already deleted `.git`.
    fn orphan(&self, path: &Path) {
        std::fs::remove_file(path.join(".git")).unwrap();
        self.repo.git(&["worktree", "prune"]);
    }

    fn label(&self, path: &Path) -> String {
        let mut parts = path.iter().rev().map(|p| p.to_str().unwrap());
        let leaf = parts.next().unwrap();
        Path::new(parts.next().unwrap())
            .join(leaf)
            .display()
            .to_string()
    }

    fn candidate(&self, path: &Path) -> CleanupCandidate {
        candidate(&self.source, &self.inputs, &self.label(path))
    }

    fn remove(&self, candidate: &CleanupCandidate) -> RemovalOutcome {
        self.source
            .remove_by_identity(candidate, &request(&self.inputs))
    }
}

fn allocation(repo: &Path, path: &Path, branch: &str) -> CheckoutAllocation {
    CheckoutAllocation {
        schema_version: CHECKOUT_ALLOCATION_SCHEMA,
        owner: AllocationOwner {
            kind: AllocationOwnerKind::SessionBranch {
                branch: branch.into(),
            },
            project: None,
        },
        repo_key: repo_key(repo),
        repo_root: repo.to_path_buf(),
        branch: branch.into(),
        worktree_path: path.to_path_buf(),
        binding: None,
        branch_origin: NameOrigin::Explicit,
        branch_created: true,
        leaf: path.file_name().unwrap().to_str().unwrap().into(),
        leaf_origin: NameOrigin::Explicit,
        base_commit: None,
        policy: NamingPolicy::default(),
        created_at: awman_time::Utc::now(),
    }
}

#[test]
fn a_clean_published_orphan_is_removed_and_its_registered_sibling_is_not_listed() {
    let s =
        sandbox!("a_clean_published_orphan_is_removed_and_its_registered_sibling_is_not_listed");
    let f = Fixture::new(&s);
    let (orphan, live) = (f.worktree("done"), f.worktree("live"));
    f.repo.bare_remote("origin");
    f.orphan(&orphan);

    let found = f.source.inventory(&request(&f.inputs));
    let labels: Vec<_> = found.candidates.iter().map(|c| c.label.clone()).collect();
    assert_eq!(
        labels,
        [f.label(&orphan)],
        "a registered worktree is no orphan"
    );
    let candidate = f.candidate(&orphan);
    assert_path_eligibility(&candidate);
    assert!(orphan.join("a").exists(), "inventory is read-only");

    assert_path_removal(f.remove(&candidate), &orphan);
    assert!(live.join("a").exists());
    assert_eq!(
        f.repo.git(&["branch", "--list", "awman/done"]).trim(),
        "awman/done"
    );
    if cfg!(unix) {
        assert_eq!(f.remove(&candidate), RemovalOutcome::AlreadyAbsent);
    } else {
        assert_path_removal(f.remove(&candidate), &orphan);
    }
}

#[test]
fn an_orphan_with_work_that_is_nowhere_else_is_retained() {
    let s = sandbox!("an_orphan_with_work_that_is_nowhere_else_is_retained");
    let f = Fixture::new(&s);
    let [dirty, untracked, unpushed, detached, unknown] =
        ["dirty", "untracked", "unpushed", "detached", "unknown"].map(|n| f.worktree(n));
    f.repo.bare_remote("origin");
    std::fs::write(dirty.join("a"), "changed").unwrap();
    std::fs::write(untracked.join("notes"), "work").unwrap();
    for (path, message) in [(&unpushed, "local"), (&detached, "adrift")] {
        let dir = path.to_str().unwrap();
        if path == &detached {
            f.repo.git(&["-C", dir, "checkout", "-q", "--detach"]);
        }
        std::fs::write(path.join("new"), message).unwrap();
        f.repo.git(&["-C", dir, "add", "new"]);
        f.repo.git(&["-C", dir, "commit", "-q", "-m", message]);
    }
    CheckoutAllocationStore::from_env(&f.inputs.env)
        .unwrap()
        .remove(
            &f.root,
            &allocation(&f.root, &unknown, "awman/unknown").owner,
        )
        .unwrap();
    for path in [&dirty, &untracked, &unpushed, &detached, &unknown] {
        f.orphan(path);
    }

    for (path, reason) in [
        (&dirty, "a has uncommitted changes"),
        (&untracked, "notes is untracked"),
        (&unpushed, "no remote-tracking branch contains"),
        // The detached commit is not on the branch, so its file is unknown.
        (&detached, "new is untracked"),
        (&unknown, "no record of the branch"),
    ] {
        let candidate = f.candidate(path);
        assert_retained(&candidate, RetainKind::UnpublishedWork, reason);
        assert_kept(f.remove(&candidate), RetainKind::UnpublishedWork, reason);
        assert!(path.join("a").exists());
    }
}

#[test]
fn an_orphan_of_a_repository_without_a_remote_is_retained() {
    let s = sandbox!("an_orphan_of_a_repository_without_a_remote_is_retained");
    let f = Fixture::new(&s);
    let path = f.worktree("local");
    f.orphan(&path);
    assert_retained(
        &f.candidate(&path),
        RetainKind::UnpublishedWork,
        "has no remote",
    );

    // Tracking refs left by a removed remote prove nothing either.
    f.repo.bare_remote("origin");
    assert_path_eligibility(&f.candidate(&path));
    f.repo
        .git(&["update-ref", "refs/remotes/gone/x", "awman/local"]);
    f.repo.git(&["remote", "remove", "origin"]);
    f.repo.bare_remote("empty");
    f.repo
        .git(&["update-ref", "-d", "refs/remotes/empty/awman/local"]);
    f.repo.git(&["update-ref", "-d", "refs/remotes/empty/main"]);
    assert_retained(
        &f.candidate(&path),
        RetainKind::UnpublishedWork,
        "no remote-tracking branch contains",
    );
}

#[test]
fn a_broken_git_pointer_or_unavailable_repository_is_retained() {
    let s = sandbox!("a_broken_git_pointer_or_unavailable_repository_is_retained");
    let f = Fixture::new(&s);
    let broken = f.worktree("broken");
    let stranger = f.worktree("stranger");
    f.repo.bare_remote("origin");
    std::fs::remove_dir_all(f.repo.path().join(".git/worktrees/broken")).unwrap();
    assert_retained(
        &f.candidate(&broken),
        RetainKind::UnpublishedWork,
        ".git pointer is broken",
    );

    f.orphan(&stranger);
    let eligible = f.candidate(&stranger);
    assert_path_eligibility(&eligible);
    std::fs::rename(f.repo.path(), s.work().join("moved")).unwrap();
    assert_retained(
        &f.candidate(&stranger),
        RetainKind::UnreadableMetadata,
        "not known or not available",
    );
    assert_kept(f.remove(&eligible), RetainKind::UnreadableMetadata, "");
    assert!(broken.exists() && stranger.exists());
}

#[test]
fn an_orphan_holding_a_resumable_workflow_is_retained() {
    let s = sandbox!("an_orphan_holding_a_resumable_workflow_is_retained");
    let f = Fixture::new(&s);
    let path = f.worktree("resumable");
    f.repo.bare_remote("origin");
    let mut state = WorkflowState::new("wf".into(), &[], "hash".into(), None);
    state.set_status(
        "build",
        StepState::Failed {
            exit_code: 1,
            error_message: None,
        },
    );
    WorkflowStateStore::at_git_root(&path).save(&state).unwrap();
    f.orphan(&path);

    let candidate = f.candidate(&path);
    assert!(!candidate.is_eligible(), "{candidate:#?}");
    assert!(matches!(f.remove(&candidate), RemovalOutcome::Retained(_)));
    assert!(path.exists());
}

#[test]
fn an_orphan_that_changed_after_review_is_retained() {
    let s = sandbox!("an_orphan_that_changed_after_review_is_retained");
    let f = Fixture::new(&s);
    let [edited, replaced, busy] = ["edited", "replaced", "busy"].map(|n| f.worktree(n));
    f.repo.bare_remote("origin");
    for path in [&edited, &replaced, &busy] {
        f.orphan(path);
    }
    let [edited_c, replaced_c, busy_c] = [&edited, &replaced, &busy].map(|p| f.candidate(p));

    std::fs::create_dir(edited.join("target")).unwrap();
    std::fs::write(edited.join("target/out"), "ignored, but new").unwrap();
    assert_kept(
        f.remove(&edited_c),
        RetainKind::UnpublishedWork,
        "untracked",
    );

    // An identical tree under a new directory is still another object.
    let aside = s.work().join("aside");
    std::fs::rename(&replaced, &aside).unwrap();
    std::fs::create_dir(&replaced).unwrap();
    for file in ["a", ".gitignore"] {
        std::fs::rename(aside.join(file), replaced.join(file)).unwrap();
    }
    assert!(matches!(f.remove(&replaced_c), RemovalOutcome::Retained(_)));

    let lock = CheckoutAllocationStore::from_env(&f.inputs.env)
        .unwrap()
        .lock(&f.root)
        .unwrap();
    assert_kept(f.remove(&busy_c), RetainKind::LockBusy, "allocating");
    drop(lock);
    assert!(edited.exists() && replaced.exists() && busy.exists());
    assert_path_removal(f.remove(&busy_c), &busy);
}

#[cfg(unix)]
#[test]
fn a_symlinked_candidate_is_rejected_and_its_target_kept() {
    let s = sandbox!("a_symlinked_candidate_is_rejected_and_its_target_kept");
    let f = Fixture::new(&s);
    let path = f.worktree("swapped");
    f.repo.bare_remote("origin");
    f.orphan(&path);
    let reviewed = f.candidate(&path);
    assert_path_eligibility(&reviewed);
    let target = s.work().join("precious");
    std::fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();

    let candidate = f.candidate(&path);
    assert!(!candidate.is_eligible(), "{candidate:#?}");
    for candidate in [&reviewed, &candidate] {
        assert!(matches!(f.remove(candidate), RemovalOutcome::Retained(_)));
    }
    assert!(target.join("a").exists());
    assert!(path.symlink_metadata().unwrap().is_symlink());
}

/// The leftover of a teardown the user already asked for is finished, even
/// though its files were never published; new files in it are not.
#[cfg(unix)]
#[test]
fn a_recorded_incomplete_teardown_is_finished_later() {
    use crate::engine::git::TeardownMode;
    use std::os::unix::fs::PermissionsExt;

    let s = sandbox!("a_recorded_incomplete_teardown_is_finished_later");
    let f = Fixture::new(&s);
    let path = f.worktree("stuck");
    let parent = path.parent().unwrap().to_path_buf();
    let mode = |mode| {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
    let teardown = GitEngine::with_env(f.inputs.env.clone())
        .teardown_worktree(&f.root, &path, TeardownMode::Discard, None)
        .unwrap();
    mode(0o755);
    assert!(!teardown.is_complete());

    std::fs::write(path.join("later"), "new work").unwrap();
    assert!(!f.candidate(&path).is_eligible());
    std::fs::remove_file(path.join("later")).unwrap();

    let candidate = f.candidate(&path);
    assert_path_eligibility(&candidate);
    assert!(matches!(
        f.remove(&candidate),
        RemovalOutcome::Deleted { .. }
    ));
    assert!(!path.exists());
    assert!(TeardownStore::from_env(&f.inputs.env)
        .unwrap()
        .load(&path)
        .unwrap()
        .is_none());
}

#[test]
fn an_ignored_file_or_a_missing_tracked_file_is_not_proof_of_cleanliness() {
    let s = sandbox!("an_ignored_file_or_a_missing_tracked_file_is_not_proof_of_cleanliness");
    let f = Fixture::new(&s);
    let path = f.worktree("incomplete");
    f.repo.bare_remote("origin");
    f.orphan(&path);
    std::fs::create_dir(path.join("target")).unwrap();
    std::fs::write(path.join("target/notes"), "work").unwrap();
    assert_retained(
        &f.candidate(&path),
        RetainKind::UnpublishedWork,
        "untracked",
    );
    std::fs::remove_file(path.join("target/notes")).unwrap();
    std::fs::remove_file(path.join("a")).unwrap();
    assert_retained(
        &f.candidate(&path),
        RetainKind::UnpublishedWork,
        "uncommitted",
    );
}
