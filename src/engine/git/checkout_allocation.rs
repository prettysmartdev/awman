//! Availability probing and exclusive creation of generated branch/worktree
//! names (Layer 1).
//!
//! Two separate operations share one set of collision rules:
//!
//! * **Probing** ([`GitEngine::probe_checkout_name`],
//!   [`GitEngine::first_available_name`], [`GitEngine::first_available_leaf`])
//!   is read-only. It checks local branch refs (exact, case aliases and
//!   ref directory/file conflicts), the destination on disk (exact and case
//!   aliases among its siblings) and `git worktree list` registrations. A query
//!   that fails is an error, never "available".
//! * **Creation** ([`GitEngine::create_checkout_exclusive`]) runs under the
//!   per-repository allocation lock of
//!   [`CheckoutAllocationStore`](crate::data::checkout_allocation::CheckoutAllocationStore),
//!   re-probes, and then claims each resource with an operation that cannot
//!   take over an existing one: the leaf directory with an exclusive
//!   `mkdir`, the branch with `git update-ref refs/heads/<b> <start> ""`
//!   (create-only compare-and-swap), and finally
//!   `git worktree add <path> <branch>` into the directory it just created.
//!   It never uses `-B`, `--force`, a reset, or attaches to an existing branch
//!   in place of creating one. On failure it removes exactly the resources it
//!   created and proves whether the cause was a collision.
//!
//! The leaf is always a direct child of the repository-key parent
//! (`~/.awman/worktrees/<dirname>-<hash8>/`); that parent and the leaf may not
//! be symlinks.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::session_worktree::{failed, git_ok, is_full_oid, run_git};
use super::GitEngine;
use crate::data::checkout_allocation::{CheckoutAllocationLock, CheckoutAllocationStore};
use crate::data::checkout_paths::{
    generate_checkout_name, repo_key, suffixed_name, GeneratedCheckoutName, NameOrdinal,
    NamingPolicy, NamingRequest, WorktreeLeaf, WorktreePaths,
};
use crate::data::mount_authority::session_spelling;
use crate::engine::error::EngineError;

/// How many times unattended allocation re-plans after a proven collision race.
pub const ALLOCATION_RACE_RETRIES: usize = 8;

/// Why a candidate is not available. `Display` is user-facing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NameConflict {
    BranchExists {
        branch: String,
    },
    /// Differs from an existing branch only by case (the whole name, or a
    /// shared directory component such as `Awman/x` vs `awman/y`).
    BranchCaseAlias {
        branch: String,
        existing: String,
    },
    /// Ref directory/file conflict: `a` vs `a/b` in either direction.
    BranchRefHierarchy {
        branch: String,
        existing: String,
    },
    /// The path exists on disk (file, dir or symlink).
    PathExists {
        path: PathBuf,
    },
    /// Differs from an existing sibling folder only by case.
    PathCaseAlias {
        path: PathBuf,
        existing: PathBuf,
    },
    /// Registered in `git worktree list` (even if the directory is gone/prunable).
    WorktreeRegistered {
        path: PathBuf,
    },
}

impl fmt::Display for NameConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BranchExists { branch } => write!(f, "branch '{branch}' already exists"),
            Self::BranchCaseAlias { branch, existing } => write!(
                f,
                "branch '{branch}' differs only in letter case from existing branch '{existing}'"
            ),
            Self::BranchRefHierarchy { branch, existing } => write!(
                f,
                "branch '{branch}' cannot coexist with existing branch '{existing}' (one name is a folder of the other)"
            ),
            Self::PathExists { path } => write!(f, "{} already exists", path.display()),
            Self::PathCaseAlias { path, existing } => write!(
                f,
                "{} differs only in letter case from existing {}",
                path.display(),
                existing.display()
            ),
            Self::WorktreeRegistered { path } => write!(
                f,
                "{} is already registered as a Git worktree",
                path.display()
            ),
        }
    }
}

impl NameConflict {
    /// True for the branch-side variants.
    pub fn is_branch(&self) -> bool {
        matches!(
            self,
            Self::BranchExists { .. }
                | Self::BranchCaseAlias { .. }
                | Self::BranchRefHierarchy { .. }
        )
    }
}

/// Result of [`GitEngine::probe_checkout_name`]. `None` = available (or not probed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutNameProbe {
    pub branch: Option<NameConflict>,
    pub leaf: Option<NameConflict>,
}

impl CheckoutNameProbe {
    pub fn is_available(&self) -> bool {
        self.branch.is_none() && self.leaf.is_none()
    }

    /// The first conflict, branch side first.
    pub fn conflict(&self) -> Option<&NameConflict> {
        self.branch.as_ref().or(self.leaf.as_ref())
    }
}

/// What [`GitEngine::create_checkout_exclusive`] does with the branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMode<'a> {
    /// Create a new branch at this full commit OID; fails if the name is taken.
    CreateNew { start: &'a str },
    /// Check out an existing local branch (explicit `--branch`, same-repo PR head, or the
    /// owner's own recorded branch). Only the leaf is allocated.
    UseExisting,
}

/// A worktree created by [`GitEngine::create_checkout_exclusive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedCheckout {
    /// Resolved worktree path in the host's Git-compatible spelling.
    pub path: PathBuf,
    pub branch: String,
    /// True when this call created the branch.
    pub branch_created: bool,
    /// The commit the worktree was created at.
    pub base_commit: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CheckoutCreateError {
    /// Proven name collision (found under the lock, or confirmed by re-probing after Git refused).
    #[error("{0}")]
    Conflict(NameConflict),
    #[error(transparent)]
    Other(#[from] EngineError),
}

impl From<crate::data::error::DataError> for CheckoutCreateError {
    fn from(error: crate::data::error::DataError) -> Self {
        Self::Other(EngineError::Data(error))
    }
}

/// Everything a probe needs from one repository, gathered once so that many
/// candidates (ordinals) can be evaluated without re-running Git.
struct RepoNames {
    /// Canonical repository root.
    root: PathBuf,
    /// Canonical repository-key parent (may not exist yet).
    parent: PathBuf,
    /// Local branch names (without `refs/heads/`).
    branches: Vec<String>,
    /// Registered worktree paths with canonical parents.
    worktrees: Vec<PathBuf>,
    /// Entries of `parent`; empty when it does not exist.
    siblings: Vec<OsString>,
}

impl RepoNames {
    fn branch_conflict(&self, candidate: &str) -> Option<NameConflict> {
        branch_conflict(candidate, &self.branches)
    }

    fn leaf_path(&self, leaf: &WorktreeLeaf) -> PathBuf {
        self.parent.join(leaf.as_str())
    }

    fn leaf_conflict(&self, leaf: &WorktreeLeaf) -> Result<Option<NameConflict>, EngineError> {
        let path = self.leaf_path(leaf);
        let wanted = leaf.as_str();
        let folded = wanted.to_lowercase();
        let mut alias = None;
        for sibling in &self.siblings {
            let name = sibling.to_string_lossy();
            if name == wanted {
                return Ok(Some(NameConflict::PathExists { path }));
            }
            if alias.is_none() && name.to_lowercase() == folded {
                alias = Some(self.parent.join(sibling));
            }
        }
        if let Some(existing) = alias {
            return Ok(Some(NameConflict::PathCaseAlias { path, existing }));
        }
        // The sibling listing is a snapshot; ask the filesystem directly too.
        // NotFound is the only "absent".
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(Some(NameConflict::PathExists { path })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(EngineError::io(&path, e)),
        }
        for registered in &self.worktrees {
            let same_parent = registered.parent() == Some(self.parent.as_path());
            let same_name = registered
                .file_name()
                .is_some_and(|name| name.to_string_lossy().to_lowercase() == folded);
            if same_parent && same_name {
                return Ok(Some(NameConflict::WorktreeRegistered { path }));
            }
        }
        Ok(None)
    }
}

/// Branch collision rules against the full list of local branch names.
/// Exact match wins over a case alias, which wins over a ref hierarchy conflict.
fn branch_conflict(candidate: &str, existing: &[String]) -> Option<NameConflict> {
    if existing.iter().any(|e| e == candidate) {
        return Some(NameConflict::BranchExists {
            branch: candidate.to_string(),
        });
    }
    let folded: Vec<String> = candidate.split('/').map(str::to_lowercase).collect();
    let mut case_alias = None;
    let mut hierarchy = None;
    for name in existing {
        let other: Vec<String> = name.split('/').map(str::to_lowercase).collect();
        let shared = folded
            .iter()
            .zip(&other)
            .take_while(|(a, b)| a == b)
            .count();
        if shared == folded.len() && shared == other.len() {
            case_alias.get_or_insert_with(|| name.clone());
        } else if shared == folded.len() || shared == other.len() {
            hierarchy.get_or_insert_with(|| name.clone());
        } else if shared > 0 {
            // Shared folder components spelled with different case alias the
            // same loose-ref directory on a case-insensitive filesystem.
            let exact_dirs = candidate
                .split('/')
                .zip(name.split('/'))
                .take(shared)
                .all(|(a, b)| a == b);
            if !exact_dirs {
                case_alias.get_or_insert_with(|| name.clone());
            }
        }
    }
    if let Some(existing) = case_alias {
        return Some(NameConflict::BranchCaseAlias {
            branch: candidate.to_string(),
            existing,
        });
    }
    hierarchy.map(|existing| NameConflict::BranchRefHierarchy {
        branch: candidate.to_string(),
        existing,
    })
}

/// Canonicalize `path`, or, when it does not exist yet, its deepest existing
/// ancestor with the remaining components appended.
fn canonical_lenient(path: &Path) -> Result<PathBuf, EngineError> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match current.canonicalize() {
            Ok(mut base) => {
                for component in missing.iter().rev() {
                    base.push(component);
                }
                return Ok(base);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (current.parent(), current.file_name()) else {
                    return Err(EngineError::io(current, e));
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            Err(e) => return Err(EngineError::io(current, e)),
        }
    }
}

/// Refuse a symlink (or Windows reparse point) at `path`; absent is fine.
fn refuse_link(path: &Path, what: &str) -> Result<(), EngineError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || is_reparse_point(&meta) => {
            Err(EngineError::Git(format!(
                "{what} {} is a symbolic link; awman will not create worktrees through it",
                path.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EngineError::io(path, e)),
    }
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Remove `dir` only if it is still an empty directory.
fn remove_empty_dir(dir: &Path) {
    let _ = std::fs::remove_dir(dir);
}

impl GitEngine {
    /// Canonical repository root; an unreadable or missing root is an error.
    fn allocation_root(&self, repo: &Path) -> Result<PathBuf, EngineError> {
        repo.canonicalize().map_err(|e| EngineError::io(repo, e))
    }

    /// Canonical repository-key parent for `root`, after refusing a symlink.
    fn repository_parent_checked(&self, root: &Path) -> Result<PathBuf, EngineError> {
        let paths = WorktreePaths::from_env(self.env()).map_err(EngineError::Data)?;
        let lexical = paths.repository_parent(root);
        refuse_link(&lexical, "worktree parent")?;
        canonical_lenient(&lexical)
    }

    /// `repository_parent/leaf`, after proving the result is a direct child of the canonical
    /// repository-key parent and the leaf is not a symlink/reparse point. Creates nothing.
    pub fn worktree_leaf_path(
        &self,
        repo: &Path,
        leaf: &WorktreeLeaf,
    ) -> Result<PathBuf, EngineError> {
        let path = self.contained_leaf_path(repo, leaf)?;
        refuse_link(&path, "worktree")?;
        // Keep canonical identities for containment and collision checks, but
        // don't pass Windows verbatim paths to Git (including on later retries).
        let paths = WorktreePaths::from_env(self.env()).map_err(EngineError::Data)?;
        let lexical = paths.leaf_path(&self.allocation_root(repo)?, leaf);
        Ok(session_spelling(&path, &lexical))
    }

    /// Containment only: an existing entry at the leaf (including a symlink) is a
    /// name conflict for a probe to report, not a reason to fail the probe.
    fn contained_leaf_path(
        &self,
        repo: &Path,
        leaf: &WorktreeLeaf,
    ) -> Result<PathBuf, EngineError> {
        let root = self.allocation_root(repo)?;
        let parent = self.repository_parent_checked(&root)?;
        let path = parent.join(leaf.as_str());
        let mut components = Path::new(leaf.as_str()).components();
        let single = matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(c)), None) if c == OsStr::new(leaf.as_str())
        );
        if !single || path.parent() != Some(parent.as_path()) {
            return Err(EngineError::Git(format!(
                "worktree name '{}' does not stay inside {}",
                leaf.as_str().escape_debug(),
                parent.display()
            )));
        }
        Ok(path)
    }

    /// Gather the facts every probe of `repo` reads. Read-only.
    fn repo_names(&self, repo: &Path) -> Result<RepoNames, EngineError> {
        let root = self.allocation_root(repo)?;
        let branches = git_ok(
            self.env(),
            &root,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        )?
        .lines()
        .filter_map(|line| line.strip_prefix("refs/heads/"))
        .map(str::to_string)
        .collect();
        let worktrees = self
            .list_worktree_entries(&root)?
            .into_iter()
            .map(|entry| canonical_lenient(&entry.path))
            .collect::<Result<Vec<_>, _>>()?;
        let parent = self.repository_parent_checked(&root)?;
        let siblings = match std::fs::read_dir(&parent) {
            Ok(entries) => entries
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| EngineError::io(&parent, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(EngineError::io(&parent, e)),
        };
        Ok(RepoNames {
            root,
            parent,
            branches,
            worktrees,
            siblings,
        })
    }

    /// Read-only. Either side may be skipped with `None` (explicit branch → probe leaf only).
    /// Any failed query is `Err`, never "available".
    pub fn probe_checkout_name(
        &self,
        repo: &Path,
        branch: Option<&str>,
        leaf: Option<&WorktreeLeaf>,
    ) -> Result<CheckoutNameProbe, EngineError> {
        if let Some(branch) = branch {
            self.validate_branch_name(repo, branch)?;
        }
        if let Some(leaf) = leaf {
            self.contained_leaf_path(repo, leaf)?;
        }
        let names = self.repo_names(repo)?;
        Ok(CheckoutNameProbe {
            branch: branch.and_then(|b| names.branch_conflict(b)),
            leaf: match leaf {
                Some(leaf) => names.leaf_conflict(leaf)?,
                None => None,
            },
        })
    }

    /// Read-only. Lowest ordinal (None = base, then 2, 3, …) for which the generated branch
    /// AND leaf are available in every repository in `repos`. `Err` when ordinals are exhausted.
    /// `request.ordinal` is ignored.
    pub fn first_available_name(
        &self,
        repos: &[&Path],
        request: &NamingRequest<'_>,
    ) -> Result<GeneratedCheckoutName, EngineError> {
        if repos.is_empty() {
            return Err(EngineError::Git(
                "no repository to allocate a checkout name in".into(),
            ));
        }
        let names = repos
            .iter()
            .map(|repo| self.repo_names(repo))
            .collect::<Result<Vec<_>, _>>()?;
        let mut ordinal = None;
        loop {
            let candidate = generate_checkout_name(&NamingRequest {
                ordinal,
                ..request.clone()
            });
            let mut conflict = None;
            for repo in &names {
                conflict = repo.branch_conflict(candidate.branch.as_str());
                if conflict.is_none() {
                    conflict = repo.leaf_conflict(&candidate.leaf)?;
                }
                if conflict.is_some() {
                    break;
                }
            }
            let last = match conflict {
                None => {
                    for repo in &names {
                        self.validate_branch_name(&repo.root, candidate.branch.as_str())?;
                        self.worktree_leaf_path(&repo.root, &candidate.leaf)?;
                    }
                    return Ok(candidate);
                }
                Some(conflict) => conflict,
            };
            ordinal = match ordinal {
                None => Some(NameOrdinal::FIRST),
                Some(current) => match current.next() {
                    Some(next) => Some(next),
                    None => {
                        let base = generate_checkout_name(&NamingRequest {
                            ordinal: None,
                            ..request.clone()
                        });
                        return Err(EngineError::Git(format!(
                            "no free branch/worktree name for '{}': ordinals up to {} are all taken (last: {}); remove unused branches or worktrees, or choose a different name",
                            base.branch.as_str(),
                            NameOrdinal::MAX,
                            last
                        )));
                    }
                },
            };
        }
    }

    /// Read-only. Lowest ordinal for which `base` (unsuffixed), else
    /// `suffixed_name(base, n)`, is free as a worktree leaf in `repo`.
    pub fn first_available_leaf(
        &self,
        repo: &Path,
        base: &WorktreeLeaf,
        policy: &NamingPolicy,
    ) -> Result<WorktreeLeaf, EngineError> {
        let names = self.repo_names(repo)?;
        if names.leaf_conflict(base)?.is_none() {
            self.worktree_leaf_path(repo, base)?;
            return Ok(base.clone());
        }
        let mut ordinal = Some(NameOrdinal::FIRST);
        while let Some(current) = ordinal {
            let text = suffixed_name(base.as_str(), current, policy);
            let leaf = WorktreeLeaf::parse(&text).map_err(|e| EngineError::Git(e.to_string()))?;
            if names.leaf_conflict(&leaf)?.is_none() {
                self.worktree_leaf_path(repo, &leaf)?;
                return Ok(leaf);
            }
            ordinal = current.next();
        }
        Err(EngineError::Git(format!(
            "no free worktree name for '{}': ordinals up to {} are all taken; remove unused worktrees or choose a different name",
            base.as_str(),
            NameOrdinal::MAX
        )))
    }

    /// Exclusive creation. Takes the per-repository allocation lock, validates the branch
    /// with `validate_branch_name`, re-probes, then creates the leaf directory exclusively,
    /// creates the branch with a create-only `update-ref` (CreateNew) and attaches it with
    /// `git worktree add <path> <branch>`. Never `-B`, never `--force`, never falls back from
    /// CreateNew to attaching. A collision is `Conflict`; anything else `Other`. On failure
    /// nothing this call created is left behind.
    pub fn create_checkout_exclusive(
        &self,
        repo: &Path,
        branch: &str,
        leaf: &WorktreeLeaf,
        mode: BranchMode<'_>,
    ) -> Result<CreatedCheckout, CheckoutCreateError> {
        let root = self.allocation_root(repo)?;
        let lock = CheckoutAllocationStore::from_env(self.env())?.lock(&root)?;
        self.create_checkout_exclusive_locked(&lock, &root, branch, leaf, mode)
    }

    /// [`Self::create_checkout_exclusive`] for a caller that already holds
    /// this repository's allocation lock (Layer 2 re-reads and saves the
    /// owner record under the same lock). A lock for another repository is
    /// refused.
    pub fn create_checkout_exclusive_locked(
        &self,
        lock: &CheckoutAllocationLock,
        repo: &Path,
        branch: &str,
        leaf: &WorktreeLeaf,
        mode: BranchMode<'_>,
    ) -> Result<CreatedCheckout, CheckoutCreateError> {
        let root = self.allocation_root(repo)?;
        if lock.repo_key() != repo_key(&root) {
            return Err(EngineError::Git(format!(
                "allocation lock for '{}' does not cover {}",
                lock.repo_key(),
                root.display()
            ))
            .into());
        }
        self.validate_branch_name(&root, branch)?;
        let start = match mode {
            BranchMode::CreateNew { start } => {
                if !is_full_oid(start) || self.resolve_commit(&root, start)? != start {
                    return Err(
                        EngineError::Git(format!("'{start}' is not a full commit id")).into(),
                    );
                }
                Some(start)
            }
            BranchMode::UseExisting => {
                if !self.local_branch_exists(&root, branch)? {
                    return Err(EngineError::Git(format!(
                        "local branch '{branch}' does not exist"
                    ))
                    .into());
                }
                None
            }
        };
        let path = self.worktree_leaf_path(&root, leaf)?;
        let probe = self.probe_checkout_name(&root, start.map(|_| branch), Some(leaf))?;
        if let Some(conflict) = probe.branch.or(probe.leaf) {
            return Err(CheckoutCreateError::Conflict(conflict));
        }

        // 1. The repository-key parent (shared; created private, never removed
        //    unless this call created it and it is still empty).
        let parent = path.parent().expect("leaf path has a parent").to_path_buf();
        let parent_created = match std::fs::symlink_metadata(&parent) {
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                crate::data::fs::private_files::create_private_dir(&parent)?;
                true
            }
            Err(e) => return Err(EngineError::io(&parent, e).into()),
        };
        let cleanup_parent = |created: bool| {
            if created {
                remove_empty_dir(&parent);
            }
        };
        if let Err(e) = refuse_link(&parent, "worktree parent") {
            return Err(e.into());
        }

        // 2. The leaf directory: exclusive mkdir proves nobody else has it.
        if let Err(e) = std::fs::create_dir(&path) {
            cleanup_parent(parent_created);
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(CheckoutCreateError::Conflict(NameConflict::PathExists {
                    path,
                }));
            }
            return Err(EngineError::io(&path, e).into());
        }
        let undo_dir = || {
            remove_empty_dir(&path);
            cleanup_parent(parent_created);
        };

        // 3. The branch: create-only compare-and-swap.
        let mut branch_created = false;
        if let Some(start) = start {
            let reference = format!("refs/heads/{branch}");
            let args = [
                "update-ref",
                "-m",
                "awman: create checkout branch",
                reference.as_str(),
                start,
                "",
            ];
            let output = match run_git(self.env(), &root, &args) {
                Ok(output) => output,
                Err(e) => {
                    undo_dir();
                    return Err(e.into());
                }
            };
            if !output.status.success() {
                undo_dir();
                let error = failed(&args, &output);
                return Err(match self.probe_checkout_name(&root, Some(branch), None) {
                    Ok(CheckoutNameProbe {
                        branch: Some(conflict),
                        ..
                    }) => CheckoutCreateError::Conflict(conflict),
                    Ok(_) => error.into(),
                    Err(probe_error) => EngineError::Git(format!(
                        "{error}; checking whether the branch name was taken also failed: {probe_error}"
                    ))
                    .into(),
                });
            }
            branch_created = true;
        }
        let undo = |created_branch: bool| -> Option<EngineError> {
            let mut problem = None;
            if created_branch {
                if let Some(start) = start {
                    match self.delete_branch_at(&root, branch, start) {
                        Ok(true) => {}
                        Ok(false) => {
                            problem = Some(EngineError::Git(format!(
                                "branch '{branch}' created by this attempt moved or is checked out; it was kept"
                            )))
                        }
                        Err(e) => problem = Some(e),
                    }
                }
            }
            undo_dir();
            problem
        };

        // 4. Attach the branch in the directory this call created.
        let args: Vec<&OsStr> = vec![
            OsStr::new("worktree"),
            OsStr::new("add"),
            path.as_os_str(),
            OsStr::new(branch),
        ];
        let added = run_git(self.env(), &root, &args).and_then(|output| {
            if output.status.success() {
                Ok(())
            } else {
                Err(failed(&args, &output))
            }
        });
        if let Err(error) = added {
            let leftover = undo(branch_created);
            // Git refused the add: if the destination became registered or
            // taken by someone else, that is a collision; otherwise report it.
            // While this attempt's own directory or branch is still left
            // behind, the probe would only see that residue, which is not a
            // proven collision: report the failure and what was kept.
            if leftover.is_none() {
                if let Ok(CheckoutNameProbe {
                    leaf: Some(conflict),
                    ..
                }) = self.probe_checkout_name(&root, None, Some(leaf))
                {
                    return Err(CheckoutCreateError::Conflict(conflict));
                }
            }
            return Err(with_leftover(error, leftover).into());
        }

        // 5. Verify the worktree really has the branch checked out.
        let head = git_ok(self.env(), &path, &["symbolic-ref", "--quiet", "HEAD"]).ok();
        let base_commit = self.resolve_commit(&path, "HEAD");
        let expected = format!("refs/heads/{branch}");
        let verified = match (&head, &base_commit, start) {
            (Some(head), Ok(commit), Some(start)) => head == &expected && commit == start,
            (Some(head), Ok(_), None) => head == &expected,
            _ => false,
        };
        if !verified {
            let removed = self.remove_clean_worktree(&root, &path);
            let leftover = match removed {
                Ok(()) => undo(branch_created),
                Err(e) => Some(e),
            };
            let error = EngineError::Git(format!(
                "worktree at {} did not check out branch '{branch}' (HEAD is {})",
                path.display(),
                head.as_deref().unwrap_or("detached")
            ));
            return Err(with_leftover(error, leftover).into());
        }
        let resolved = path.canonicalize().map_err(|e| EngineError::io(&path, e))?;
        let path = session_spelling(&resolved, &path);
        Ok(CreatedCheckout {
            path,
            branch: branch.to_string(),
            branch_created,
            base_commit: base_commit?,
        })
    }

    /// Unattended allocation for one repository: `first_available_name` then
    /// `create_checkout_exclusive(CreateNew)`, retrying on `Conflict` at most
    /// [`ALLOCATION_RACE_RETRIES`] times. Exhaustion → `EngineError::Git` naming the base and
    /// the last conflict. `Other` errors are returned immediately.
    pub fn allocate_checkout_unattended(
        &self,
        repo: &Path,
        request: &NamingRequest<'_>,
        start: &str,
    ) -> Result<(GeneratedCheckoutName, CreatedCheckout), EngineError> {
        let mut last = None;
        for _ in 0..=ALLOCATION_RACE_RETRIES {
            let name = self.first_available_name(&[repo], request)?;
            match self.create_checkout_exclusive(
                repo,
                name.branch.as_str(),
                &name.leaf,
                BranchMode::CreateNew { start },
            ) {
                Ok(created) => return Ok((name, created)),
                Err(CheckoutCreateError::Conflict(conflict)) => last = Some(conflict),
                Err(CheckoutCreateError::Other(error)) => return Err(error),
            }
        }
        let base = generate_checkout_name(&NamingRequest {
            ordinal: None,
            ..request.clone()
        });
        Err(EngineError::Git(format!(
            "could not allocate a branch/worktree name for '{}' after {} collisions with concurrent allocations (last: {}); retry the command",
            base.branch.as_str(),
            ALLOCATION_RACE_RETRIES + 1,
            last.map_or_else(String::new, |c| c.to_string())
        )))
    }
}

fn with_leftover(error: EngineError, leftover: Option<EngineError>) -> EngineError {
    match leftover {
        None => error,
        Some(cleanup) => EngineError::Git(format!(
            "{error}; cleaning up this attempt also failed: {cleanup}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn branch_conflict_rules() {
        let existing = names(&["main", "awman/ENG-1-x", "team", "Feature/a"]);
        assert_eq!(branch_conflict("awman/ENG-1-y", &existing), None);
        assert_eq!(
            branch_conflict("main", &existing),
            Some(NameConflict::BranchExists {
                branch: "main".into()
            })
        );
        assert_eq!(
            branch_conflict("Main", &existing),
            Some(NameConflict::BranchCaseAlias {
                branch: "Main".into(),
                existing: "main".into()
            })
        );
        assert_eq!(
            branch_conflict("team/x", &existing),
            Some(NameConflict::BranchRefHierarchy {
                branch: "team/x".into(),
                existing: "team".into()
            })
        );
        assert_eq!(
            branch_conflict("awman", &existing),
            Some(NameConflict::BranchRefHierarchy {
                branch: "awman".into(),
                existing: "awman/ENG-1-x".into()
            })
        );
        assert_eq!(
            branch_conflict("feature/b", &existing),
            Some(NameConflict::BranchCaseAlias {
                branch: "feature/b".into(),
                existing: "Feature/a".into()
            })
        );
        assert_eq!(branch_conflict("Feature/b", &existing), None);
    }

    #[test]
    fn conflict_wire_shape_is_tagged() {
        let json = serde_json::to_value(NameConflict::BranchExists { branch: "a".into() }).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "branch_exists", "branch": "a"})
        );
    }
}
