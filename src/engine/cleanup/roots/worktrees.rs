//! Git worktree registrations of every known repository, plus awman's
//! checkout allocation records.
//!
//! Known repositories are the invoking one, local project bindings, and those
//! named by allocation and workflow run records. No list of every repository
//! exists; `WorktreeCleanup` therefore also asks a candidate's own repository
//! directly and keeps a candidate whose repository it cannot find.
//!
//! Adoption records are not references: they are written on every reuse and
//! say nothing about whether the worktree is still in use. A launch can only
//! adopt a registered worktree, and a registered one is a reference here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::data::checkout_allocation::CheckoutAllocationStore;
use crate::data::cleanup::root_readers::{RootCheck, RootReader, RootReading};
use crate::data::cleanup::{RootEntry, RootKind, RootSource};
use crate::data::error::DataError;
use crate::data::fs::context_dirs::ContextDirResolver;
use crate::data::image_tags::project_image_tag;
use crate::engine::cleanup::roots::RootInputs;
use crate::engine::git::GitEngine;

pub struct WorktreeRoots {
    inputs: RootInputs,
}

impl WorktreeRoots {
    pub fn new(inputs: RootInputs) -> Self {
        Self { inputs }
    }
}

/// An image reference for the image family of the checkout at `root`.
pub(crate) fn image_entry(source: RootSource, root: &Path, owner: &str) -> RootEntry {
    let tag = project_image_tag(root);
    let family = tag.strip_suffix(":latest").unwrap_or(&tag).to_string();
    RootEntry::new(source, RootKind::Image, [tag], owner).family(family)
}

/// Every repository awman has a record of, canonical where it exists. A
/// source that cannot be read in full is an error.
pub(crate) fn known_repositories(inputs: &RootInputs) -> Result<BTreeSet<PathBuf>, DataError> {
    use crate::data::project::{BindingSource, ProjectStore};

    let mut roots: BTreeSet<PathBuf> = inputs.invoking_repo.iter().cloned().collect();
    let discovery = ProjectStore::from_env(&inputs.env)?.discover();
    if let Some(bad) = discovery.malformed.first() {
        return Err(DataError::Other(format!(
            "project {} cannot be read: {}",
            bad.dir.display(),
            bad.error
        )));
    }
    for project in &discovery.projects {
        for binding in &project.metadata.repos {
            if let BindingSource::Local { root } = &binding.source {
                roots.insert(root.clone());
            }
        }
    }
    for allocation in CheckoutAllocationStore::from_env(&inputs.env)?.list()? {
        roots.insert(allocation.repo_root);
    }
    let contexts = ContextDirResolver::from_env(&inputs.env)?;
    for run in contexts.workflow_run_ids()? {
        if let Some(record) = contexts.workflow_run_record(run)? {
            roots.insert(record.state_root);
        }
    }
    Ok(roots
        .into_iter()
        .map(|root| root.canonicalize().unwrap_or(root))
        .collect())
}

/// Whether `root` is a Git checkout that is there now. A root that is gone
/// registers nothing that could be used.
pub(crate) fn is_checkout(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(".git")).is_ok()
}

impl RootReader for WorktreeRoots {
    fn source(&self) -> RootSource {
        RootSource::Worktrees
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let git = GitEngine::with_env(self.inputs.env.clone());
        let mut entries = Vec::new();
        for repo in known_repositories(&self.inputs)? {
            check()?;
            if !is_checkout(&repo) {
                continue;
            }
            let listed = git.list_worktree_entries(&repo).map_err(|e| {
                DataError::Other(format!(
                    "worktrees of {} cannot be listed: {e}",
                    repo.display()
                ))
            })?;
            for worktree in listed.into_iter().filter(|w| !w.bare) {
                let owner = format!("a registered worktree of {}", repo.display());
                let resolved = crate::engine::git::teardown::trusted(&worktree.path);
                entries.push(image_entry(RootSource::Worktrees, &resolved, &owner));
                entries.push(RootEntry::new(
                    RootSource::Worktrees,
                    RootKind::Worktree,
                    [
                        resolved.to_string_lossy().into_owned(),
                        worktree.path.to_string_lossy().into_owned(),
                    ],
                    owner,
                ));
            }
        }
        // A checkout that is still on disk may have images of its own even
        // when Git no longer registers it.
        for allocation in CheckoutAllocationStore::from_env(&self.inputs.env)?.list()? {
            if std::fs::symlink_metadata(&allocation.worktree_path).is_ok() {
                entries.push(image_entry(
                    RootSource::Worktrees,
                    &allocation.worktree_path,
                    &format!("checkout {}", allocation.worktree_path.display()),
                ));
            }
        }
        Ok(RootReading {
            entries,
            unknown_kinds: Vec::new(),
        })
    }
}
