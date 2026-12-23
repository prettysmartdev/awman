//! Orphaned worktree directories under the configured worktree root.
//!
//! A candidate is `<worktree root>/<repository key>/<leaf>` that its
//! repository does not register. It is eligible only when deleting it
//! demonstrably loses nothing:
//!
//! - an authorised teardown already unregistered it and recorded exactly this
//!   directory with exactly these contents; or
//! - the complete file tree matches the tip of the branch awman
//!   allocated for it, and that commit is on a remote-tracking ref of a
//!   configured remote (nothing is fetched).
//!
//! Everything else is listed as retained with the reason, including any
//! directory that still has a `.git` entry: without a registration that
//! pointer is broken, and what was checked out there is unknown.

use std::path::{Path, PathBuf};

use crate::data::checkout_allocation::{CheckoutAllocation, CheckoutAllocationStore};
use crate::data::checkout_paths::repo_key;
use crate::data::checkout_paths::teardown::{TeardownStore, TreeSnapshot};
use crate::data::cleanup::{
    confined, ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, ConfinedRemoval,
    Disposition, NodeIdentity, NodeKind, OwnershipKind, Reference, RemovalOutcome,
    ResourceIdentity, RetainKind, Retention, RootKind, SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::error::DataError;
use crate::data::project::worktree_guard::WorktreeAdoptions;
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::control::DEFAULT_LOCK_WAIT;
use crate::engine::cleanup::roots::workflows::worktree_root;
use crate::engine::cleanup::roots::worktrees::{is_checkout, known_repositories};
use crate::engine::cleanup::roots::RootInputs;
use crate::engine::cleanup::{
    producer_lock, unsupported_inventory, unsupported_removal, CleanupRequest, CleanupSource,
    Inventory,
};
use crate::engine::git::teardown::remove_directory;
use crate::engine::git::GitEngine;

const CATEGORY: CleanupCategory = CleanupCategory::OrphanWorktree;

pub struct WorktreeCleanup {
    store: CleanupStore,
    inputs: Option<RootInputs>,
}

/// Why a directory is, or is not, safe to remove, and what that rests on.
struct Assessment {
    disposition: Disposition,
    /// Digest of the contents and of the evidence.
    fingerprint: String,
    ownership: Vec<(OwnershipKind, String)>,
    basis: &'static str,
}

impl Assessment {
    fn retained(kind: RetainKind, detail: impl Into<String>) -> Self {
        Self {
            disposition: Disposition::retained(kind, detail),
            fingerprint: String::new(),
            ownership: Vec::new(),
            basis: "",
        }
    }
}

/// `Ok(None)`: a registered worktree, which is not an orphan.
type Assessed = Result<Option<Assessment>, DataError>;

fn unreadable(error: impl std::fmt::Display) -> DataError {
    DataError::Other(error.to_string())
}

impl WorktreeCleanup {
    /// Categories this source is responsible for.
    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    /// A source with no environment: it lists nothing and removes nothing.
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::DataHome, location),
            inputs: None,
        }
    }

    /// The worktree root of `inputs.env`.
    pub fn with_inputs(inputs: RootInputs) -> Result<Self, DataError> {
        Ok(Self {
            store: CleanupStore::new(
                StoreKind::DataHome,
                worktree_root(&inputs)?.display().to_string(),
            ),
            inputs: Some(inputs),
        })
    }

    fn assess(
        &self,
        inputs: &RootInputs,
        root: &Path,
        relative: &Path,
        repository: Result<Option<&Path>, &str>,
        request: &CleanupRequest,
    ) -> Assessed {
        let path = root.join(relative);
        let retained = |kind, detail: String| Ok(Some(Assessment::retained(kind, detail)));
        let repo = match repository {
            Ok(Some(repo)) => repo,
            Ok(None) => {
                return retained(
                    RetainKind::UnreadableMetadata,
                    "the repository it belongs to is not known or not available".into(),
                )
            }
            Err(e) => {
                return retained(
                    RetainKind::UnreadableMetadata,
                    format!("its repository cannot be determined: {e}"),
                )
            }
        };
        let git = GitEngine::with_env(inputs.env.clone());
        if git.registers_worktree(repo, &path).map_err(unreadable)? {
            return Ok(None);
        }
        let reference = request
            .roots
            .reference(RootKind::Worktree, [path.to_string_lossy().as_ref()]);
        if !matches!(reference, Reference::Unreferenced { .. }) {
            return Ok(Some(Assessment {
                disposition: reference.disposition(),
                ..Assessment::retained(RetainKind::Other, "")
            }));
        }

        let tree = TreeSnapshot::read(&path, &mut request.control.data_check())?;
        let contents = tree.fingerprint();
        let node = std::fs::symlink_metadata(&path)
            .ok()
            .and_then(|meta| NodeIdentity::from_metadata(&meta));
        let mut assessment = Assessment {
            disposition: Disposition::Eligible,
            fingerprint: contents.clone(),
            ownership: vec![(
                OwnershipKind::OwnedRoot,
                format!("inside awman's worktree root {}", root.display()),
            )],
            basis: "",
        };

        if let Some(record) = TeardownStore::from_env(&inputs.env)?.load(&path)? {
            let same_node = record.node == node && (node.is_some() || cfg!(not(unix)));
            if same_node && record.leftover.as_deref() == Some(contents.as_str()) {
                assessment.ownership.push((
                    OwnershipKind::StoreRecord,
                    "recorded by an incomplete worktree teardown".into(),
                ));
                assessment.basis = "left by an incomplete teardown";
                return Ok(Some(assessment));
            }
        }

        // The state store of this very directory, read again now.
        for (_, state) in WorkflowStateStore::list_states(&path)? {
            if !state.is_finished() {
                return retained(
                    RetainKind::Active,
                    format!("it holds the unfinished workflow {}", state.workflow_name),
                );
            }
        }
        if let Some(git_entry) = tree
            .entries
            .keys()
            .find(|p| p.file_name().is_some_and(|n| n == ".git"))
        {
            let detail = if git_entry.as_os_str() != ".git" {
                format!(
                    "it contains another Git repository at {}",
                    git_entry.display()
                )
            } else if tree.entries[git_entry].len == 0 {
                "it contains a Git repository of its own".into()
            } else {
                "its .git pointer is broken: the repository does not register it, so uncommitted or unpublished work cannot be ruled out".into()
            };
            return retained(RetainKind::UnpublishedWork, detail);
        }

        let Some(allocation) = self.allocation(inputs, repo, &path)? else {
            return retained(
                RetainKind::UnpublishedWork,
                "awman has no record of the branch it was created for, so its files cannot be compared with anything".into(),
            );
        };
        let branch = &allocation.branch;
        let Some(tip) = git.branch_tip(repo, branch).map_err(unreadable)? else {
            return retained(
                RetainKind::UnpublishedWork,
                format!("its branch '{branch}' is gone, so its files cannot be compared with it"),
            );
        };
        if let Some(difference) = git
            .work_beyond_commit(repo, &tip, &path)
            .map_err(unreadable)?
        {
            return retained(RetainKind::UnpublishedWork, difference);
        }
        if git.remote_names(repo).map_err(unreadable)?.is_empty() {
            return retained(
                RetainKind::UnpublishedWork,
                format!("its repository has no remote, so nothing shows that branch '{branch}' was published"),
            );
        }
        if git
            .publishing_ref(repo, &tip)
            .map_err(unreadable)?
            .is_none()
        {
            return retained(
                RetainKind::UnpublishedWork,
                format!("branch '{branch}' has commits that no remote-tracking branch contains"),
            );
        }
        assessment.ownership.push((
            OwnershipKind::StoreRecord,
            format!("allocated by awman for branch '{branch}'"),
        ));
        assessment.fingerprint = format!("{contents}:{tip}");
        assessment.basis = "all files are in a published commit";
        Ok(Some(assessment))
    }

    fn allocation(
        &self,
        inputs: &RootInputs,
        repo: &Path,
        path: &Path,
    ) -> Result<Option<CheckoutAllocation>, DataError> {
        Ok(CheckoutAllocationStore::from_env(&inputs.env)?
            .list_for_key(&repo_key(repo))?
            .into_iter()
            .find(|a| crate::engine::git::teardown::trusted(&a.worktree_path) == path))
    }

    fn candidate(
        &self,
        root: &Path,
        relative: &Path,
        assessed: Result<Assessment, DataError>,
        request: &CleanupRequest,
    ) -> Option<CleanupCandidate> {
        let (seen, bytes, assessment) =
            match confined::inspect(root, relative, &mut request.control.data_check()) {
                Ok(None) => return None,
                Ok(Some(node)) if node.node.is_some_and(|n| n.kind == NodeKind::File) => (
                    None,
                    node.estimate(),
                    Assessment::retained(RetainKind::NotOwned, "is a file, not a worktree"),
                ),
                Ok(Some(node)) => {
                    let bytes = node.estimate();
                    let assessment = assessed.unwrap_or_else(|e| {
                        Assessment::retained(
                            RetainKind::UnreadableMetadata,
                            format!("it cannot be inspected: {e}"),
                        )
                    });
                    (Some(node), bytes, assessment)
                }
                // A link or special file is never followed or removed.
                Err(e) => (
                    None,
                    ByteEstimate::unknown(),
                    Assessment::retained(RetainKind::NotOwned, e.to_string()),
                ),
            };
        let identity = ResourceIdentity::confined_path(
            root,
            relative,
            seen.as_ref().and_then(|n| n.root_node),
            seen.as_ref().and_then(|n| n.node),
        )
        .ok()?;
        let mut safety = SafetyFacts::new(producer_lock(CATEGORY))
            .fingerprint(assessment.fingerprint)
            .observed(assessment.basis);
        for (kind, detail) in assessment.ownership {
            safety = safety.owned_by(kind, detail);
        }
        if let Reference::Unreferenced { checked } = request.roots.reference(
            RootKind::Worktree,
            [root.join(relative).to_string_lossy().as_ref()],
        ) {
            safety = safety.checked(checked);
        }
        Some(CleanupCandidate::new(
            CATEGORY,
            self.store.clone(),
            identity,
            relative.display().to_string(),
            bytes,
            safety,
            assessment.disposition,
        ))
    }
}

/// Every entry two levels below the worktree root, whatever its type.
fn leaves(root: &Path) -> Result<Vec<PathBuf>, DataError> {
    let names = |dir: &Path| -> Result<Vec<std::fs::DirEntry>, DataError> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .collect::<Result<_, _>>()
                .map_err(|e| DataError::io(dir, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(DataError::io(dir, e)),
        }
    };
    let mut found = Vec::new();
    for repository in names(root)? {
        // Never look through a link; only awman's own parents count.
        let owned = repository
            .file_name()
            .to_str()
            .and_then(|n| n.rsplit_once('-'))
            .is_some_and(|(_, hash)| {
                hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())
            });
        if !owned || !repository.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for leaf in names(&repository.path())? {
            found.push(PathBuf::from(repository.file_name()).join(leaf.file_name()));
        }
    }
    found.sort();
    Ok(found)
}

/// The present repository whose worktrees live beside `relative`.
fn repository_of<'a>(
    known: &'a std::collections::BTreeSet<PathBuf>,
    relative: &Path,
) -> Option<&'a Path> {
    let key = relative.iter().next()?.to_str()?;
    known
        .iter()
        .find(|repo| repo_key(repo) == key && is_checkout(repo))
        .map(PathBuf::as_path)
}

impl CleanupSource for WorktreeCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        let Some(inputs) = &self.inputs else {
            return unsupported_inventory(&self.store, Self::CATEGORIES);
        };
        let listed = worktree_root(inputs)
            .and_then(|root| leaves(&root).map(|leaves| (root.to_path_buf(), leaves)));
        let (root, leaves) = match listed {
            Ok(listed) => listed,
            Err(e) => return Inventory::unavailable(self.store.clone(), e.to_string()),
        };
        let known = known_repositories(inputs).map_err(|e| e.to_string());
        let mut candidates = Vec::new();
        for relative in leaves {
            if let Err(interrupted) = request.control.check() {
                return Inventory::unavailable(self.store.clone(), interrupted.to_string());
            }
            let repository = match &known {
                Ok(known) => Ok(repository_of(known, &relative)),
                Err(e) => Err(e.as_str()),
            };
            let assessed = match self.assess(inputs, &root, &relative, repository, request) {
                Ok(None) => continue,
                Ok(Some(assessment)) => Ok(assessment),
                Err(e) => Err(e),
            };
            candidates.extend(self.candidate(&root, &relative, assessed, request));
        }
        Inventory {
            candidates,
            stores: vec![StoreStatus::available(self.store.clone())],
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        let Some(inputs) = &self.inputs else {
            return unsupported_removal();
        };
        self.remove(inputs, candidate, request)
            .unwrap_or_else(|outcome| outcome)
    }
}

impl WorktreeCleanup {
    /// `Err` is an early outcome; nothing was removed.
    fn remove(
        &self,
        inputs: &RootInputs,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> Result<RemovalOutcome, RemovalOutcome> {
        let retain = |kind, detail: String| RemovalOutcome::Retained(Retention::new(kind, detail));
        let unknown = |e: DataError| retain(RetainKind::UnreadableMetadata, e.to_string());
        let ResourceIdentity::ConfinedPath {
            root,
            relative,
            root_node,
            node,
        } = &candidate.identity
        else {
            return Err(retain(
                RetainKind::NotOwned,
                "is not a worktree path".into(),
            ));
        };
        if worktree_root(inputs).map_err(unknown)?.as_path() != root {
            return Err(retain(
                RetainKind::Changed,
                "the worktree root changed since it was reviewed".into(),
            ));
        }
        let path = root.join(relative);
        let absent = |path: &Path| {
            matches!(
                std::fs::symlink_metadata(path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        };
        if absent(&path) {
            return Err(RemovalOutcome::AlreadyAbsent);
        }
        let known = known_repositories(inputs).map_err(unknown)?;
        let Some(repo) = repository_of(&known, relative) else {
            return Err(retain(
                RetainKind::UnreadableMetadata,
                "the repository it belongs to is no longer available".into(),
            ));
        };

        // The locks a new checkout takes, in the same order.
        let allocations = CheckoutAllocationStore::from_env(&inputs.env).map_err(unknown)?;
        let Some(lock) = allocations
            .try_lock(repo, DEFAULT_LOCK_WAIT)
            .map_err(unknown)?
        else {
            return Err(retain(
                RetainKind::LockBusy,
                "another awman process is allocating a checkout in its repository".into(),
            ));
        };
        let adoptions = WorktreeAdoptions::from_env(&inputs.env).map_err(unknown)?;
        let outcome = adoptions.while_locked(&path, |_adopted| {
            if absent(&path) {
                return RemovalOutcome::AlreadyAbsent;
            }
            let assessment = match self.assess(inputs, root, relative, Ok(Some(repo)), request) {
                Ok(Some(assessment)) => assessment,
                Ok(None) => return retain(RetainKind::Referenced, "Git registers it again".into()),
                Err(e) => return unknown(e),
            };
            if let Disposition::Retained { reason } = assessment.disposition {
                return RemovalOutcome::Retained(reason);
            }
            if candidate.safety.fingerprint.as_deref() != Some(assessment.fingerprint.as_str()) {
                return retain(
                    RetainKind::Changed,
                    "its contents changed since it was reviewed".into(),
                );
            }
            match remove_directory(
                root,
                relative,
                *root_node,
                *node,
                &mut request.control.data_check(),
            ) {
                Ok(ConfinedRemoval::Removed { .. }) => RemovalOutcome::Deleted { reclaimed: None },
                Ok(ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
                Ok(ConfinedRemoval::Unsupported) => retain(
                    RetainKind::Unsupported,
                    confined::UNSUPPORTED_REMOVAL.into(),
                ),
                Ok(ConfinedRemoval::Changed { reason }) => retain(RetainKind::Changed, reason),
                Err(e) => RemovalOutcome::Failed {
                    error: self.renew_teardown(inputs, &path, e),
                },
            }
        });
        let outcome = outcome.map_err(|e| retain(RetainKind::LockBusy, e.to_string()))?;
        if matches!(
            outcome,
            RemovalOutcome::Deleted { .. } | RemovalOutcome::AlreadyAbsent
        ) {
            self.forget(inputs, &allocations, &lock, repo, &path);
        }
        Ok(outcome)
    }

    /// A removal that failed half way changed the leftover. When it was a
    /// recorded teardown, describe what is left now (still under both locks),
    /// so the next clean recognises it.
    fn renew_teardown(&self, inputs: &RootInputs, path: &Path, error: DataError) -> String {
        let renewed = TeardownStore::from_env(&inputs.env).and_then(|store| {
            let Some(mut record) = store.load(path)? else {
                return Ok(());
            };
            record.leftover = Some(TreeSnapshot::read(path, &mut || Ok(()))?.fingerprint());
            record.reason = error.to_string();
            store.save(&record)
        });
        match renewed {
            Ok(()) => error.to_string(),
            Err(e) => format!("{error}; its cleanup record could not be updated: {e}"),
        }
    }

    /// Drop the records of a directory that is gone. A stale record only ever
    /// keeps a name reserved, so a failure is logged.
    fn forget(
        &self,
        inputs: &RootInputs,
        allocations: &CheckoutAllocationStore,
        lock: &crate::data::checkout_allocation::CheckoutAllocationLock,
        repo: &Path,
        path: &Path,
    ) {
        let forget = || -> Result<(), DataError> {
            TeardownStore::from_env(&inputs.env)?.remove(path)?;
            let Some(record) = self.allocation(inputs, repo, path)? else {
                return Ok(());
            };
            let exists = GitEngine::with_env(inputs.env.clone())
                .try_branch_exists(repo, &record.branch)
                .map_err(unreadable)?;
            let (recorded, branch) = (&record.worktree_path, record.branch.as_str());
            match exists {
                false => allocations.remove_completed_checkout(lock, repo, recorded, branch),
                true => allocations.remove_released_checkout(lock, repo, recorded, branch),
            }
        };
        if let Err(error) = forget() {
            tracing::warn!(%error, "could not forget the records of a removed worktree");
        }
    }
}

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
