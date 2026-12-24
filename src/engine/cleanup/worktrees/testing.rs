//! Shared setup for the worktree, workflow context and API session tests:
//! real sources and real reference roots over one private data home.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use awman_test_support::TestSandbox;

use crate::data::cleanup::{
    collect_roots, CleanupCandidate, Disposition, ProtectedImages, RemovalOutcome, RetainKind,
    Retention,
};
use crate::data::config::env::EnvSnapshot;
use crate::engine::cleanup::roots::{readers, RootInputs};
use crate::engine::cleanup::{CleanupControl, CleanupRequest, CleanupSource};

pub(crate) fn inputs(s: &TestSandbox, repo: Option<&Path>) -> RootInputs {
    #[cfg(windows)]
    crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
    let env: BTreeMap<String, String> = s
        .env()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    RootInputs {
        env: EnvSnapshot::from_full_env(env),
        invoking_repo: repo.map(Path::to_path_buf),
        builtin_state_dir: None,
    }
}

/// Filesystem cleanup is offered only where removal can bind to the reviewed node.
#[track_caller]
pub(crate) fn assert_path_eligibility(candidate: &CleanupCandidate) {
    if cfg!(unix) {
        assert!(candidate.is_eligible(), "{candidate:#?}");
    } else {
        assert_retained(candidate, RetainKind::Unsupported, "identity-bound");
    }
}

#[track_caller]
pub(crate) fn assert_path_removal(outcome: RemovalOutcome, path: &Path) {
    if cfg!(unix) {
        assert!(
            matches!(outcome, RemovalOutcome::Deleted { .. }),
            "{outcome:?}"
        );
        assert!(!path.exists());
    } else {
        assert_kept(outcome, RetainKind::Unsupported, "identity-bound");
        assert!(
            path.exists(),
            "unsupported removal changed {}",
            path.display()
        );
    }
}

/// A request over the reference roots as they are now.
pub(crate) fn request(inputs: &RootInputs) -> CleanupRequest {
    let readers = readers(inputs);
    let refs: Vec<_> = readers.iter().map(|r| r.as_ref()).collect();
    CleanupRequest::new(
        Arc::new(collect_roots(&refs, &mut || Ok(()))),
        Arc::new(ProtectedImages::none()),
        CleanupControl::unbounded(),
    )
}

/// The candidate labelled `label`, which must be listed.
pub(crate) fn candidate(
    source: &dyn CleanupSource,
    inputs: &RootInputs,
    label: &str,
) -> CleanupCandidate {
    let found = source.inventory(&request(inputs));
    found
        .candidates
        .iter()
        .find(|c| c.label == label)
        .unwrap_or_else(|| panic!("{label} is not listed in {found:#?}"))
        .clone()
}

#[track_caller]
pub(crate) fn assert_retained(candidate: &CleanupCandidate, kind: RetainKind, detail: &str) {
    let Disposition::Retained { reason } = &candidate.disposition else {
        panic!("not retained: {candidate:#?}");
    };
    assert_reason(reason, kind, detail);
}

#[track_caller]
pub(crate) fn assert_reason(reason: &Retention, kind: RetainKind, detail: &str) {
    assert_eq!(reason.kind, kind, "{reason:?}");
    assert!(reason.detail.contains(detail), "{reason:?}");
}

#[track_caller]
pub(crate) fn assert_kept(outcome: RemovalOutcome, kind: RetainKind, detail: &str) {
    let RemovalOutcome::Retained(reason) = outcome else {
        panic!("not retained: {outcome:?}");
    };
    assert_reason(&reason, kind, detail);
}
