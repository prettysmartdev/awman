//! Read-only naming plans and exclusive, recorded allocation. No frontend policy lives here.
use std::path::{Path, PathBuf};

use crate::command::{error::CommandError, work_item::ResolvedWorkItem};
use crate::data::checkout_allocation::{
    AllocationOwner, AllocationOwnerKind, CheckoutAllocation, CheckoutAllocationStore, NameOrigin,
    CHECKOUT_ALLOCATION_SCHEMA,
};
use crate::data::checkout_paths::{
    generate_checkout_name, leaf_for_branch, repo_key, workflow_name_from_path, BranchCandidate,
    NamingPolicy, NamingPurpose, NamingRequest, WorktreeLeaf, WorktreePaths,
};
use crate::data::config::env::EnvSnapshot;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::naming_review::*;
use crate::engine::git::{
    BranchMode, CheckoutCreateError, GitEngine, NameConflict, ALLOCATION_RACE_RETRIES,
};

#[derive(Clone)]
pub struct CheckoutNameInputs {
    pub purpose: NamingPurpose,
    pub identifier: Option<String>,
    pub title: Option<String>,
    pub label: Option<String>,
    pub policy: NamingPolicy,
    pub owner: AllocationOwner,
    pub repositories: Vec<CheckoutRepository>,
    pub explicit_primary_branch: Option<ExplicitBranch>,
}
#[derive(Clone)]
pub struct CheckoutRepository {
    pub row: NamingRowId,
    pub label: String,
    pub binding: Option<String>,
    pub root: PathBuf,
    pub is_primary: bool,
}
#[derive(Clone)]
pub struct ExplicitBranch {
    pub name: String,
    pub origin: NamingFieldOrigin,
    pub exists_locally: bool,
}
impl CheckoutNameInputs {
    pub fn workflow(item: Option<&ResolvedWorkItem>, path: &Path, policy: NamingPolicy) -> Self {
        let label = workflow_name_from_path(path);
        Self {
            purpose: if item.is_some() {
                NamingPurpose::WorkItem
            } else {
                NamingPurpose::Workflow
            },
            identifier: item.and_then(ResolvedWorkItem::naming_identifier),
            title: item.map(|i| i.title.clone()),
            label: Some(label),
            policy,
            owner: AllocationOwner {
                // Two workflow files with the same stem (e.g. every squad
                // task's `workflow.toml`) are different sources: identify an
                // itemless run by its file, keeping the stem only as the label.
                kind: item.map_or_else(
                    || AllocationOwnerKind::Workflow {
                        name: path
                            .canonicalize()
                            .unwrap_or_else(|_| path.to_path_buf())
                            .display()
                            .to_string(),
                    },
                    |i| AllocationOwnerKind::WorkItem { key: i.key.clone() },
                ),
                project: None,
            },
            repositories: vec![],
            explicit_primary_branch: None,
        }
    }
    fn request(&self) -> NamingRequest<'_> {
        NamingRequest {
            purpose: self.purpose,
            identifier: self.identifier.as_deref(),
            title: self.title.as_deref(),
            label: self.label.as_deref(),
            policy: &self.policy,
            ordinal: None,
        }
    }
    pub fn single_repository(mut self, root: PathBuf) -> Self {
        self.repositories = vec![CheckoutRepository {
            row: NamingRowId("default".into()),
            label: root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            binding: None,
            root,
            is_primary: true,
        }];
        self
    }
}
#[derive(Clone)]
pub struct CheckoutNamePlan {
    pub inputs: CheckoutNameInputs,
    pub rows: Vec<PlannedCheckout>,
    // An explicitly selected primary is display-only when auxiliaries are created.
    pub(super) selected_primary: Option<NamingReviewRow>,
    parents: Vec<(NamingRowId, PathBuf)>,
}
#[derive(Clone)]
pub struct PlannedCheckout {
    pub repository: CheckoutRepository,
    pub existing: Option<CheckoutAllocation>,
    pub branch: PlannedName,
    pub leaf: PlannedName,
}
#[derive(Clone)]
pub struct PlannedName {
    pub value: String,
    pub suggested: String,
    pub origin: NamingFieldOrigin,
    pub conflict: Option<NameConflict>,
    pub error: Option<String>,
}
impl PlannedName {
    fn new(value: String, origin: NamingFieldOrigin, conflict: Option<NameConflict>) -> Self {
        Self {
            suggested: value.clone(),
            value,
            origin,
            conflict,
            error: None,
        }
    }
    /// The serializable field. `repository` names the repository in
    /// warnings and errors so a project review identifies the binding.
    fn field(&self, repository: &str) -> NamingField {
        let warning = self.conflict.as_ref().map(|conflict| {
            if self.error.is_none() && self.value != conflict_subject(conflict) {
                format!("{conflict} in {repository}; suggesting {}", self.value)
            } else {
                format!("{conflict} in {repository}")
            }
        });
        NamingField {
            value: self.value.clone(),
            origin: self.origin,
            editable: matches!(
                self.origin,
                NamingFieldOrigin::Generated | NamingFieldOrigin::Edited
            ),
            note: match self.origin {
                NamingFieldOrigin::Explicit => Some("given with --branch".into()),
                NamingFieldOrigin::PullRequestHead => Some("pull request head".into()),
                NamingFieldOrigin::Existing => Some("existing allocation".into()),
                _ => None,
            },
            // A conflict on the current value is reported once, as its error.
            warning: warning.filter(|_| self.error.is_none()),
            error: self
                .error
                .as_ref()
                .map(|error| format!("{error} (in {repository})")),
            suggestion: (self.error.is_some() && self.suggested != self.value)
                .then(|| self.suggested.clone()),
        }
    }
}
impl CheckoutNamePlan {
    /// Generates suggestions and inspects records/Git/filesystem. Writes nothing, takes no locks.
    pub fn plan(
        git: &GitEngine,
        env: &EnvSnapshot,
        mut inputs: CheckoutNameInputs,
    ) -> Result<Self, CommandError> {
        let store = CheckoutAllocationStore::from_env(env)?;
        inputs.repositories.sort_by_key(|repo| !repo.is_primary);
        let mut existing = Vec::new();
        for repo in &mut inputs.repositories {
            repo.root = repo
                .root
                .canonicalize()
                .map_err(|e| CommandError::Other(e.to_string()))?;
            let record = store.load(&repo.root, &inputs.owner)?;
            // A fully removed allocation is stale. Planning deliberately leaves its file alone.
            let record = match record {
                Some(a)
                    if !present(&a.worktree_path)
                        && !git.try_branch_exists(&repo.root, &a.branch)? =>
                {
                    None
                }
                other => other,
            };
            existing.push(record);
        }
        let roots: Vec<_> = inputs
            .repositories
            .iter()
            .zip(&existing)
            .filter(|(r, a)| {
                a.is_none() && !(r.is_primary && inputs.explicit_primary_branch.is_some())
            })
            .map(|(r, _)| r.root.as_path())
            .collect();
        let base = generate_checkout_name(&inputs.request());
        let shared = if roots.is_empty() {
            base.clone()
        } else {
            git.first_available_name(&roots, &inputs.request())?
        };
        let mut rows = Vec::new();
        for (repository, existing) in inputs.repositories.iter().cloned().zip(existing) {
            let (branch, leaf) = if let Some(a) = &existing {
                git.validate_branch_name(&repository.root, &a.branch)?;
                let leaf = WorktreeLeaf::parse(&a.leaf).map_err(other)?;
                if git.worktree_leaf_path(&repository.root, &leaf)? != a.worktree_path {
                    return Err(other("allocation path does not match its repository and leaf; open the work explicitly with --branch or --worktree"));
                }
                (
                    PlannedName::new(a.branch.clone(), NamingFieldOrigin::Existing, None),
                    PlannedName::new(a.leaf.clone(), NamingFieldOrigin::Existing, None),
                )
            } else if let Some(explicit) = inputs
                .explicit_primary_branch
                .as_ref()
                .filter(|_| repository.is_primary)
            {
                git.validate_branch_name(&repository.root, &explicit.name)?;
                let base_leaf = leaf_for_branch(&explicit.name, &inputs.policy);
                let probe = git.probe_checkout_name(&repository.root, None, Some(&base_leaf))?;
                let leaf =
                    git.first_available_leaf(&repository.root, &base_leaf, &inputs.policy)?;
                (
                    PlannedName::new(explicit.name.clone(), explicit.origin, None),
                    PlannedName::new(
                        leaf.as_str().into(),
                        NamingFieldOrigin::Generated,
                        probe.leaf,
                    ),
                )
            } else {
                let probe = git.probe_checkout_name(
                    &repository.root,
                    Some(base.branch.as_str()),
                    Some(&base.leaf),
                )?;
                (
                    PlannedName::new(
                        shared.branch.as_str().into(),
                        NamingFieldOrigin::Generated,
                        probe.branch,
                    ),
                    PlannedName::new(
                        shared.leaf.as_str().into(),
                        NamingFieldOrigin::Generated,
                        probe.leaf,
                    ),
                )
            };
            rows.push(PlannedCheckout {
                repository,
                existing,
                branch,
                leaf,
            });
        }
        let paths = WorktreePaths::from_env(env)?;
        let parents = inputs
            .repositories
            .iter()
            .map(|r| (r.row.clone(), paths.repository_parent(&r.root)))
            .collect();
        Ok(Self {
            inputs,
            rows,
            selected_primary: None,
            parents,
        })
    }
    pub fn creates_checkouts(&self) -> bool {
        self.rows.iter().any(|r| {
            r.existing
                .as_ref()
                .is_none_or(|a| !a.worktree_path.exists())
        })
    }
    pub fn review(&self) -> NamingReview {
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .map(|r| {
                // Destinations were validated by plan/refresh; their parent is never editable.
                let parent = r
                    .existing
                    .as_ref()
                    .map(|a| a.worktree_path.parent().unwrap().to_path_buf());
                let parent = parent.unwrap_or_else(|| self.parent_for(&r.repository));
                NamingReviewRow {
                    id: r.repository.row.clone(),
                    repository: r.repository.label.clone(),
                    is_primary: r.repository.is_primary,
                    branch: r.branch.field(&r.repository.label),
                    worktree: r.leaf.field(&r.repository.label),
                    parent: parent.display().to_string(),
                    destination: WorktreeLeaf::parse(&r.leaf.value)
                        .map(|leaf| parent.join(leaf.as_str()).display().to_string())
                        .unwrap_or_else(|_| format!("{} (invalid folder name)", parent.display())),
                }
            })
            .collect();
        if let Some(primary) = &self.selected_primary {
            rows.insert(0, primary.clone());
        }
        NamingReview {
            editable: rows
                .iter()
                .any(|r| r.branch.editable || r.worktree.editable),
            has_errors: rows
                .iter()
                .any(|r| r.branch.error.is_some() || r.worktree.error.is_some()),
            rows,
        }
    }
    fn parent_for(&self, repository: &CheckoutRepository) -> PathBuf {
        self.parents
            .iter()
            .find(|(id, _)| id == &repository.row)
            .expect("planned repository parent")
            .1
            .clone()
    }
    pub fn apply_edit(&mut self, git: &GitEngine, edit: &NamingEdit) -> Result<(), CommandError> {
        let row = self
            .rows
            .iter_mut()
            .find(|r| r.repository.row == edit.row)
            .ok_or_else(|| other("unknown naming row"))?;
        let field = match edit.field {
            NamingFieldKind::Branch => &mut row.branch,
            NamingFieldKind::Worktree => &mut row.leaf,
        };
        if !matches!(
            field.origin,
            NamingFieldOrigin::Generated | NamingFieldOrigin::Edited
        ) {
            return Err(other("this name is read-only"));
        }
        // Saving the current leaf explicitly pins it, even if the text was unchanged.
        field.origin = NamingFieldOrigin::Edited;
        field.value = edit.value.clone();
        field.conflict = None;
        if edit.field == NamingFieldKind::Branch && row.leaf.origin != NamingFieldOrigin::Edited {
            let leaf = leaf_for_branch(&edit.value, &self.inputs.policy);
            row.leaf = PlannedName::new(leaf.as_str().into(), NamingFieldOrigin::Generated, None);
        }
        self.refresh(git)
    }
    pub fn refresh(&mut self, git: &GitEngine) -> Result<(), CommandError> {
        for row in &mut self.rows {
            if row.existing.is_some() {
                continue;
            }
            let explicit = matches!(
                row.branch.origin,
                NamingFieldOrigin::Explicit | NamingFieldOrigin::PullRequestHead
            );
            // The bounded generated-name grammar does not constrain an explicit Git ref.
            row.branch.error = if explicit {
                Ok(())
            } else {
                BranchCandidate::parse(&row.branch.value).map(|_| ())
            }
            .map_err(other)
            .and_then(|_| {
                git.validate_branch_name(&row.repository.root, &row.branch.value)
                    .map_err(CommandError::from)
            })
            .err()
            .map(|e| e.to_string());
            row.leaf.error = WorktreeLeaf::parse(&row.leaf.value)
                .err()
                .map(|e| e.to_string());
            if row.branch.error.is_some() || row.leaf.error.is_some() {
                continue;
            }
            let probe = git.probe_checkout_name(
                &row.repository.root,
                (!explicit).then_some(row.branch.value.as_str()),
                Some(&WorktreeLeaf::parse(&row.leaf.value).map_err(other)?),
            )?;
            row.branch.error = probe.branch.as_ref().map(ToString::to_string);
            row.leaf.error = probe.leaf.as_ref().map(ToString::to_string);
            if probe.branch.is_some() {
                row.branch.conflict = probe.branch;
                if row.branch.origin == NamingFieldOrigin::Generated {
                    row.branch.suggested = git
                        .first_available_name(&[&row.repository.root], &self.inputs.request())?
                        .branch
                        .as_str()
                        .into();
                } else {
                    for n in 2..=crate::data::checkout_paths::NameOrdinal::MAX {
                        let ordinal = crate::data::checkout_paths::NameOrdinal::new(n).unwrap();
                        let alternative = crate::data::checkout_paths::suffixed_name(
                            &row.branch.value,
                            ordinal,
                            &self.inputs.policy,
                        );
                        if git
                            .probe_checkout_name(&row.repository.root, Some(&alternative), None)?
                            .is_available()
                        {
                            row.branch.suggested = alternative;
                            break;
                        }
                    }
                }
            }
            if probe.leaf.is_some() {
                row.leaf.conflict = probe.leaf;
                let base = if row.leaf.origin == NamingFieldOrigin::Generated {
                    if row.branch.origin == NamingFieldOrigin::Generated {
                        generate_checkout_name(&self.inputs.request()).leaf
                    } else {
                        leaf_for_branch(&row.branch.value, &self.inputs.policy)
                    }
                } else {
                    WorktreeLeaf::parse(&row.leaf.value).map_err(other)?
                };
                row.leaf.suggested = git
                    .first_available_leaf(&row.repository.root, &base, &self.inputs.policy)?
                    .as_str()
                    .into();
            }
        }
        Ok(())
    }
    pub fn mark_conflict(
        &mut self,
        id: &NamingRowId,
        field: NamingFieldKind,
        conflict: NameConflict,
    ) {
        if let Some(row) = self.rows.iter_mut().find(|r| &r.repository.row == id) {
            let name = match field {
                NamingFieldKind::Branch => &mut row.branch,
                NamingFieldKind::Worktree => &mut row.leaf,
            };
            name.error = Some(conflict.to_string());
            name.conflict = Some(conflict);
        }
    }
    pub fn is_acceptable(&self) -> bool {
        self.rows
            .iter()
            .all(|r| r.branch.error.is_none() && r.leaf.error.is_none())
    }
    pub fn accept(&self) -> Result<AcceptedCheckoutNames, CommandError> {
        if !self.is_acceptable() {
            return Err(other(
                "resolve the branch/worktree naming errors before continuing",
            ));
        }
        Ok(AcceptedCheckoutNames {
            inputs: self.inputs.clone(),
            owner: self.inputs.owner.clone(),
            policy: self.inputs.policy.clone(),
            rows: self
                .rows
                .iter()
                .map(|r| {
                    let explicit = self
                        .inputs
                        .explicit_primary_branch
                        .as_ref()
                        .filter(|_| r.repository.is_primary);
                    Ok(AcceptedCheckout {
                        repository: r.repository.clone(),
                        branch: r.branch.value.clone(),
                        branch_origin: r
                            .existing
                            .as_ref()
                            .map_or_else(|| origin(r.branch.origin), |a| a.branch_origin),
                        branch_exists: r.existing.is_some()
                            || explicit.is_some_and(|b| b.exists_locally),
                        leaf: WorktreeLeaf::parse(&r.leaf.value).map_err(other)?,
                        leaf_origin: r
                            .existing
                            .as_ref()
                            .map_or_else(|| origin(r.leaf.origin), |a| a.leaf_origin),
                        existing: r.existing.clone(),
                    })
                })
                .collect::<Result<_, CommandError>>()?,
        })
    }
}
fn origin(value: NamingFieldOrigin) -> NameOrigin {
    match value {
        NamingFieldOrigin::Edited => NameOrigin::Edited,
        NamingFieldOrigin::Explicit | NamingFieldOrigin::PullRequestHead => NameOrigin::Explicit,
        _ => NameOrigin::Generated,
    }
}
fn other(error: impl std::fmt::Display) -> CommandError {
    CommandError::Other(error.to_string())
}

#[derive(Clone)]
pub struct AcceptedCheckoutNames {
    inputs: CheckoutNameInputs,
    pub owner: AllocationOwner,
    pub policy: NamingPolicy,
    pub rows: Vec<AcceptedCheckout>,
}
#[derive(Clone)]
pub struct AcceptedCheckout {
    pub repository: CheckoutRepository,
    pub branch: String,
    pub branch_origin: NameOrigin,
    pub branch_exists: bool,
    pub leaf: WorktreeLeaf,
    pub leaf_origin: NameOrigin,
    pub existing: Option<CheckoutAllocation>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationMode {
    Interactive,
    Unattended,
}
#[derive(Debug)]
pub enum AllocationFailure {
    Conflict {
        row: NamingRowId,
        field: NamingFieldKind,
        conflict: NameConflict,
        retained: Vec<String>,
    },
    OwnerAlreadyAllocated,
    Other(CommandError),
}
impl From<CommandError> for AllocationFailure {
    fn from(e: CommandError) -> Self {
        Self::Other(e)
    }
}
impl From<crate::data::error::DataError> for AllocationFailure {
    fn from(e: crate::data::error::DataError) -> Self {
        Self::Other(e.into())
    }
}
impl From<crate::engine::error::EngineError> for AllocationFailure {
    fn from(e: crate::engine::error::EngineError) -> Self {
        Self::Other(e.into())
    }
}
impl AllocationFailure {
    pub fn into_command_error(self) -> CommandError {
        match self {
            Self::Other(e) => e,
            Self::OwnerAlreadyAllocated => {
                other("another invocation allocated this owner's checkout; retry to resume it")
            }
            Self::Conflict {
                conflict, retained, ..
            } => other(format!("{conflict}; retained: {}", retained.join(", "))),
        }
    }
}
/// Empty means the source repository's current HEAD; callers can pin fetched PR/worker commits.
#[derive(Default)]
pub struct CheckoutStarts(pub Vec<(NamingRowId, String)>);

/// Durable owner names plus creation evidence for this attempt only.
#[derive(Clone)]
pub struct AllocatedCheckout {
    pub allocation: CheckoutAllocation,
    pub created: Option<crate::command::project::worktree_guard::CreatedWorktree>,
}

pub fn allocate_checkouts(
    git: &GitEngine,
    env: &EnvSnapshot,
    accepted: AcceptedCheckoutNames,
    starts: &CheckoutStarts,
    mode: AllocationMode,
    sink: &mut dyn UserMessageSink,
) -> Result<Vec<CheckoutAllocation>, AllocationFailure> {
    allocate_checkouts_tracked(git, env, accepted, starts, mode, sink)
        .map(|receipts| receipts.into_iter().map(|r| r.allocation).collect())
}

pub fn allocate_checkouts_tracked(
    git: &GitEngine,
    env: &EnvSnapshot,
    mut accepted: AcceptedCheckoutNames,
    starts: &CheckoutStarts,
    mode: AllocationMode,
    sink: &mut dyn UserMessageSink,
) -> Result<Vec<AllocatedCheckout>, AllocationFailure> {
    for attempt in 0..=ALLOCATION_RACE_RETRIES {
        match allocate_attempt(git, env, accepted.clone(), starts, sink) {
            Err(AllocationFailure::Conflict { retained, .. })
                if mode == AllocationMode::Unattended
                    && retained.is_empty()
                    && attempt < ALLOCATION_RACE_RETRIES
                    && accepted.rows.iter().all(|r| {
                        r.existing.is_none()
                            && r.branch_origin != NameOrigin::Edited
                            && r.leaf_origin != NameOrigin::Edited
                    }) =>
            {
                let mut inputs = accepted.inputs.clone();
                inputs.repositories = accepted.rows.iter().map(|r| r.repository.clone()).collect();
                let plan = CheckoutNamePlan::plan(git, env, inputs)?;
                // A collision is never resolved by adopting an allocation that
                // another invocation for the same owner made in the meantime.
                if plan.rows.iter().any(|r| r.existing.is_some()) {
                    return Err(AllocationFailure::OwnerAlreadyAllocated);
                }
                accepted = plan.accept()?;
                sink.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: format!(
                        "Name is already in use; allocating {}",
                        accepted.rows[0].branch
                    ),
                });
            }
            result => return result,
        }
    }
    unreachable!()
}

fn allocate_attempt(
    git: &GitEngine,
    env: &EnvSnapshot,
    accepted: AcceptedCheckoutNames,
    starts: &CheckoutStarts,
    sink: &mut dyn UserMessageSink,
) -> Result<Vec<AllocatedCheckout>, AllocationFailure> {
    let mut guard = crate::command::project::worktree_guard::PrelaunchWorktreeGuard::new(
        std::sync::Arc::new(git.clone()),
        uuid::Uuid::new_v4(),
    );
    let store = CheckoutAllocationStore::from_env(env)?;
    let mut allocated = Vec::new();
    for row in &accepted.rows {
        match allocate_row(git, &store, &accepted, row, starts, sink) {
            Ok(receipt) => {
                let a = &receipt.allocation;
                if let Some(created) = &receipt.created {
                    guard.track(crate::data::project::worktree_guard::PrelaunchWorktree {
                        binding: None,
                        repo_root: a.repo_root.clone(),
                        path: a.worktree_path.clone(),
                        branch: a.branch.clone(),
                        origin:
                            crate::data::project::worktree_guard::WorktreeOrigin::CreatedByAttempt,
                        created_at_commit: a.base_commit.clone(),
                        branch_created: created.branch_created,
                    });
                }
                allocated.push(receipt);
            }
            Err(mut failure) => {
                let report = guard.cleanup(sink);
                let retained = report
                    .retained()
                    .map(|e| format!("{} ({})", e.path.display(), e.branch))
                    .collect();
                if let AllocationFailure::Conflict { retained: list, .. } = &mut failure {
                    *list = retained;
                }
                return Err(failure);
            }
        }
    }
    guard.transfer();
    Ok(allocated)
}
fn allocate_row(
    git: &GitEngine,
    store: &CheckoutAllocationStore,
    accepted: &AcceptedCheckoutNames,
    row: &AcceptedCheckout,
    starts: &CheckoutStarts,
    sink: &mut dyn UserMessageSink,
) -> Result<AllocatedCheckout, AllocationFailure> {
    let repo = &row.repository.root;
    let lock = store.lock(repo)?;
    let current = store.load(repo, &accepted.owner)?;
    let current = match current {
        Some(a) if !present(&a.worktree_path) && !git.try_branch_exists(repo, &a.branch)? => None,
        a => a,
    };
    if current != row.existing
        && current.as_ref().is_some_and(|a| {
            present(&a.worktree_path) || git.try_branch_exists(repo, &a.branch).unwrap_or(true)
        })
    {
        return Err(AllocationFailure::OwnerAlreadyAllocated);
    }
    if let Some(a) = &current {
        if a.worktree_path.exists() {
            validate_recorded_checkout(git, a)?;
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "Repository {}: using branch {} in worktree {}",
                    row.repository.label,
                    a.branch,
                    a.worktree_path.display()
                ),
            });
            return Ok(AllocatedCheckout {
                allocation: a.clone(),
                created: None,
            });
        }
    }
    let start = match starts.0.iter().find(|(id, _)| id == &row.repository.row) {
        Some((_, oid)) => oid.clone(),
        None => git.head_sha(repo)?,
    };
    let branch = row.branch.clone();
    let leaf = row.leaf.clone();
    let use_existing = git.try_branch_exists(repo, &branch)?
        && row.branch_exists
        && (row.branch_origin == NameOrigin::Explicit
            || current.as_ref().is_some_and(|a| a.branch == branch));
    let branch_mode = if use_existing {
        BranchMode::UseExisting
    } else {
        BranchMode::CreateNew { start: &start }
    };
    let path = git.worktree_leaf_path(repo, &leaf)?;
    // Retire any stale claim before reusing names whose resources are both
    // gone. Otherwise a failed earlier record cleanup could later make two
    // owners appear to own this newly created checkout.
    if !use_existing && !present(&path) && !git.try_branch_exists(repo, &branch)? {
        store.remove_completed_checkout(&lock, repo, &path, &branch)?;
    }
    let result = super::worktree_lifecycle::add_unadopted_worktree(git, &path, || {
        git.create_checkout_exclusive_locked(&lock, repo, &branch, &leaf, branch_mode)
    });
    match result {
        Ok(created) => {
            let allocation = CheckoutAllocation {
                schema_version: CHECKOUT_ALLOCATION_SCHEMA,
                owner: accepted.owner.clone(),
                repo_root: repo.clone(),
                repo_key: repo_key(repo),
                binding: row.repository.binding.clone(),
                branch: created.branch,
                branch_origin: row.branch_origin,
                branch_created: current
                    .as_ref()
                    .map_or(created.branch_created, |a| a.branch_created),
                worktree_path: created.path,
                leaf: leaf.as_str().into(),
                leaf_origin: row.leaf_origin,
                base_commit: Some(created.base_commit),
                policy: current
                    .as_ref()
                    .or(row.existing.as_ref())
                    .map_or_else(|| accepted.policy.clone(), |a| a.policy.clone()),
                created_at: awman_time::Utc::now(),
            };
            if let Err(error) = store.save(&allocation) {
                // Cleanup takes this lock itself to forget records.
                drop(lock);
                let mut guard =
                    crate::command::project::worktree_guard::PrelaunchWorktreeGuard::new(
                        std::sync::Arc::new(git.clone()),
                        uuid::Uuid::new_v4(),
                    );
                guard.track(crate::data::project::worktree_guard::PrelaunchWorktree {
                    binding: None,
                    repo_root: repo.clone(),
                    path: allocation.worktree_path.clone(),
                    branch: allocation.branch.clone(),
                    origin: crate::data::project::worktree_guard::WorktreeOrigin::CreatedByAttempt,
                    created_at_commit: allocation.base_commit.clone(),
                    branch_created: created.branch_created,
                });
                guard.cleanup(sink);
                return Err(other(format!(
                    "Could not record checkout {} (branch {}): {error}",
                    allocation.worktree_path.display(),
                    allocation.branch
                ))
                .into());
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "Repository {}: using branch {} in worktree {}",
                    row.repository.label,
                    allocation.branch,
                    allocation.worktree_path.display()
                ),
            });
            let creation = crate::command::project::worktree_guard::CreatedWorktree {
                branch: allocation.branch.clone(),
                commit: allocation.base_commit.clone(),
                branch_created: created.branch_created,
            };
            Ok(AllocatedCheckout {
                allocation,
                created: Some(creation),
            })
        }
        Err(CheckoutCreateError::Conflict(conflict)) => Err(AllocationFailure::Conflict {
            row: row.repository.row.clone(),
            field: if conflict.is_branch() {
                NamingFieldKind::Branch
            } else {
                NamingFieldKind::Worktree
            },
            conflict,
            retained: vec![],
        }),
        Err(CheckoutCreateError::Other(e)) => Err(e.into()),
    }
}
pub fn validate_recorded_checkout(
    git: &GitEngine,
    allocation: &CheckoutAllocation,
) -> Result<(), CommandError> {
    git.validate_worktree_owner(&allocation.repo_root, &allocation.worktree_path)?;
    if git.current_branch(&allocation.worktree_path).as_deref() != Some(&allocation.branch) {
        return Err(other(format!("recorded checkout {} is no longer on branch {}; open the work explicitly with --branch or --worktree", allocation.worktree_path.display(), allocation.branch)));
    }
    Ok(())
}
pub fn allocate_unattended(
    git: &GitEngine,
    env: &EnvSnapshot,
    inputs: CheckoutNameInputs,
    starts: &CheckoutStarts,
    sink: &mut dyn UserMessageSink,
) -> Result<Vec<CheckoutAllocation>, CommandError> {
    let plan = CheckoutNamePlan::plan(git, env, inputs)?;
    for row in &plan.rows {
        if row.branch.conflict.is_some() || row.leaf.conflict.is_some() {
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("Name is already in use; allocated {}", row.branch.value),
            });
        }
    }
    allocate_checkouts(
        git,
        env,
        plan.accept()?,
        starts,
        AllocationMode::Unattended,
        sink,
    )
    .map_err(AllocationFailure::into_command_error)
}

/// Worker identity stays in the owner record; only public item facts reach the generator.
pub fn worker_rehome_inputs(
    session: &crate::data::session::Session,
    item: &awman_wsp::WorkItem,
    run_id: &str,
) -> Result<CheckoutNameInputs, CommandError> {
    worker_names(session, &item.id, &item.title, run_id)
}

pub(crate) fn worker_names(
    session: &crate::data::session::Session,
    identifier: &str,
    title: &str,
    run_id: &str,
) -> Result<CheckoutNameInputs, CommandError> {
    let policy = session
        .effective_config()
        .worktree_naming_policy()
        .map_err(other)?;
    let mut inputs = CheckoutNameInputs::workflow(None, Path::new("work-item"), policy)
        .single_repository(session.git_root().to_path_buf());
    inputs.purpose = NamingPurpose::WorkerRun;
    inputs.identifier = Some(identifier.into());
    inputs.title = Some(title.into());
    inputs.owner = AllocationOwner {
        kind: AllocationOwnerKind::WorkerRun {
            run_id: run_id.into(),
        },
        project: session.project().map(|p| p.project_id.to_string()),
    };
    if let Some(project) = session.project() {
        let binding = project.primary.to_string();
        inputs.repositories[0].row = NamingRowId(binding.clone());
        inputs.repositories[0].binding = Some(binding);
    }
    Ok(inputs)
}

/// The name a conflict is about: a branch, or the final folder of a path.
fn conflict_subject(conflict: &NameConflict) -> String {
    match conflict {
        NameConflict::BranchExists { branch }
        | NameConflict::BranchCaseAlias { branch, .. }
        | NameConflict::BranchRefHierarchy { branch, .. } => branch.clone(),
        NameConflict::PathExists { path }
        | NameConflict::PathCaseAlias { path, .. }
        | NameConflict::WorktreeRegistered { path } => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

// ─── Review/editor driver (WI 0172 §8.2) ────────────────────────────────────
//
// Layer 2 owns the loop: frontends render `NamingEditorRequest`s and return
// `NamingEditorAction`s; every value is validated here against the draft.

/// Run the unified editor until the user is Done. Each `Commit` is validated
/// and applied to `plan` (problems are stored on the field, never returned),
/// and the editor is re-issued with the complete draft and the echoed
/// cursor. `cursor` survives across calls so reopening restores context.
/// Nothing here writes to disk or Git.
pub fn run_naming_editor(
    plan: &mut CheckoutNamePlan,
    git: &GitEngine,
    cursor: &mut NamingEditorCursor,
    ask: &mut dyn FnMut(&NamingEditorRequest) -> Result<NamingEditorAction, CommandError>,
) -> Result<(), CommandError> {
    loop {
        let request = crate::command::prompts::naming_editor(&plan.review(), cursor.clone());
        *cursor = request.cursor.clone();
        let action = ask(&request)?;
        *cursor = action.cursor().clone();
        match action {
            NamingEditorAction::Done { .. } => return Ok(()),
            // A frontend may only commit an editable field of this draft; any
            // other commit is ignored and the same draft is shown again.
            NamingEditorAction::Commit { ref edit, .. } if request.accepts(&action) => {
                plan.apply_edit(git, edit)?;
            }
            NamingEditorAction::Commit { .. } => {}
        }
    }
}

/// Retained interactive naming state across the review, the editor and a
/// later allocation conflict: the draft and where the editor was.
#[derive(Clone)]
pub struct NamingDraft {
    pub plan: CheckoutNamePlan,
    pub cursor: NamingEditorCursor,
}

impl NamingDraft {
    pub fn new(plan: CheckoutNamePlan) -> Self {
        Self {
            plan,
            cursor: NamingEditorCursor::default(),
        }
    }

    /// An allocation-time collision on an accepted value: record it on the
    /// field, re-probe so the field carries an available alternative, and
    /// move the editor cursor to it. Nothing is replaced silently.
    pub fn conflict(
        &mut self,
        git: &GitEngine,
        row: &NamingRowId,
        field: NamingFieldKind,
        conflict: NameConflict,
    ) -> Result<(), CommandError> {
        self.plan.refresh(git)?;
        self.plan.mark_conflict(row, field, conflict);
        if let Some(index) = self.plan.review().rows.iter().position(|r| &r.id == row) {
            self.cursor = NamingEditorCursor {
                row: index,
                field,
                scroll: self.cursor.scroll,
                inspecting: false,
            };
        }
        Ok(())
    }
}

/// Validate the whole draft before Continue may lead to remediation. `false`
/// leaves the errors on the fields and writes one message naming them.
pub fn accept_draft_or_explain(
    plan: &mut CheckoutNamePlan,
    git: &GitEngine,
    sink: &mut dyn UserMessageSink,
) -> Result<bool, CommandError> {
    plan.refresh(git)?;
    if plan.is_acceptable() {
        return Ok(true);
    }
    let review = plan.review();
    let problems: Vec<String> = review
        .rows
        .iter()
        .flat_map(|row| {
            [("branch", &row.branch), ("worktree", &row.worktree)]
                .into_iter()
                .filter_map(move |(label, field)| {
                    field
                        .error
                        .as_ref()
                        .map(|error| format!("{} {label}: {error}", row.repository))
                })
        })
        .collect();
    sink.write_message(UserMessage {
        level: MessageLevel::Warning,
        text: format!(
            "Correct the branch/worktree names before continuing: {}",
            problems.join("; ")
        ),
    });
    Ok(false)
}

/// The standalone review for session and worker hosts: review →
/// (EditNames → editor → review)* → Continue (only once the draft validates)
/// or Cancel (`CommandError::Aborted`). `action` names what Enter starts.
pub fn review_checkout_names(
    draft: &mut NamingDraft,
    git: &GitEngine,
    frontend: &mut dyn crate::command::commands::workflow_prerequisites::NamingReviewFrontend,
    action: &str,
) -> Result<AcceptedCheckoutNames, CommandError> {
    loop {
        let review = draft.plan.review();
        let prompt = crate::command::prompts::naming_review(&review, action);
        match frontend.review_checkout_names(&review, &prompt)? {
            PrerequisiteReviewDecision::Cancel => return Err(CommandError::Aborted),
            PrerequisiteReviewDecision::EditNames if review.editable => {
                run_naming_editor(&mut draft.plan, git, &mut draft.cursor, &mut |request| {
                    frontend.edit_checkout_names(request)
                })?;
            }
            PrerequisiteReviewDecision::EditNames => {}
            PrerequisiteReviewDecision::Continue => {
                if accept_draft_or_explain(&mut draft.plan, git, frontend)? {
                    return draft.plan.accept();
                }
            }
        }
    }
}

impl AllocationFailure {
    /// The error for `mode`: an interactive collision stays typed so the
    /// command can return to its review with the draft retained; everything
    /// else is the unattended error.
    pub fn into_error_for(self, mode: AllocationMode, plan: &CheckoutNamePlan) -> CommandError {
        match self {
            Self::Conflict {
                row,
                field,
                conflict,
                retained,
            } if mode == AllocationMode::Interactive => CommandError::CheckoutNameConflict {
                repository: plan
                    .rows
                    .iter()
                    .find(|r| r.repository.row == row)
                    .map(|r| r.repository.label.clone())
                    .unwrap_or_default(),
                row,
                field,
                conflict: Box::new(conflict),
                retained,
            },
            other => other.into_command_error(),
        }
    }
}

/// Whether a recorded path may still hold work. An I/O error is "present":
/// a failed probe must never make a record look stale or removable.
pub(crate) fn present(path: &Path) -> bool {
    path.try_exists().unwrap_or(true)
}
