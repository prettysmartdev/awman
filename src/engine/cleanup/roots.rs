//! Reference-root readers that need more than a Layer 0 store.
//!
//! [`readers`] is the full set: the Layer 0 readers from
//! `data::cleanup::root_readers` plus the ones below. Collect them with
//! [`collect`], which runs off the async executor. A reader that fails leaves
//! its source unknown; unknown protects.

use std::path::PathBuf;
use std::sync::Arc;

use crate::data::cleanup::root_readers::{
    collect_roots, ContextPinRoots, ProjectRoots, RootReader, SharedDatabase, SquadTaskRoots,
    WorkerLeaseRoots,
};
use crate::data::cleanup::ReferenceRoots;
use crate::data::config::env::EnvSnapshot;
use crate::engine::cleanup::CleanupControl;

pub mod api_sessions;
pub mod image_preparations;
pub mod sessions;
pub mod workflows;
pub mod worktrees;

/// What the readers are given. Layer 2 resolves these from the session and
/// configuration; readers load no configuration themselves.
#[derive(Clone)]
pub struct RootInputs {
    pub env: EnvSnapshot,
    /// The repository the command runs in: always a live owner.
    pub invoking_repo: Option<PathBuf>,
    /// The resolved builtin `stateDir` (which may be outside the data home),
    /// when the builtin runtime is available in this build.
    pub builtin_state_dir: Option<PathBuf>,
}

/// Every reader, one per source.
pub fn readers(inputs: &RootInputs) -> Vec<Box<dyn RootReader>> {
    let env = &inputs.env;
    let db = SharedDatabase::open(env);
    vec![
        Box::new(ProjectRoots::new(env.clone(), inputs.invoking_repo.clone())),
        Box::new(SquadTaskRoots::new(env.clone(), db.clone())),
        Box::new(WorkerLeaseRoots::new(db)),
        Box::new(ContextPinRoots::new(env.clone())),
        Box::new(workflows::WorkflowRoots::new(inputs.clone())),
        Box::new(worktrees::WorktreeRoots::new(inputs.clone())),
        Box::new(sessions::SessionRoots::new(inputs.clone())),
        Box::new(api_sessions::ApiSessionRoots::new(inputs.clone())),
        Box::new(image_preparations::ImagePreparationRoots::new(
            inputs.clone(),
        )),
    ]
}

/// Read every source on the blocking pool. Interrupted or failed work
/// yields an inventory in which the unread sources are unknown.
pub async fn collect(
    readers: Vec<Box<dyn RootReader>>,
    control: CleanupControl,
) -> Arc<ReferenceRoots> {
    let work = control.clone();
    let task = tokio::task::spawn_blocking(move || {
        let refs: Vec<&dyn RootReader> = readers.iter().map(|r| r.as_ref()).collect();
        collect_roots(&refs, &mut work.data_check())
    });
    match control.bound(task).await {
        Ok(Ok(roots)) => Arc::new(roots),
        _ => Arc::new(ReferenceRoots::unknown()),
    }
}
