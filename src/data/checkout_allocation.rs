//! Per-binding checkout allocation records — Layer 0.
//!
//! A [`CheckoutAllocation`] remembers the branch and worktree path one owner
//! (work item, workflow, session selector, worker run …) actually received in
//! one repository. Resume, publication, merge-back and cleanup read the names
//! from here; nothing recomputes them from current titles or configuration.
//!
//! Records live at
//! `<data home>/worktree-allocations/<repo_key>/<owner-digest>.json`, are
//! owner-only (0700 directories, 0600 files) and are replaced atomically.
//! The same directory holds `allocate.lock`, the cross-process lock that
//! serializes exclusive branch/worktree creation for one repository.
//! An unreadable record or one with another schema version is an error that
//! names the file, never "no record".

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::data::checkout_paths::{repo_key, NamingPolicy};
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::data_paths::data_home;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::{
    create_private_dir, lock_private_timeout, read_private_json, remove_private_file,
    write_private_json_atomic, LockMode,
};

/// Who owns an allocation. Identity only — never rendered into a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocationOwner {
    pub kind: AllocationOwnerKind,
    /// `Some(project id as string)` for a named project; `None` for the Default project.
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AllocationOwnerKind {
    /// Stable work-item key (`ResolvedWorkItem::key`).
    WorkItem { key: String },
    /// Itemless workflow, by workflow name (file stem).
    Workflow { name: String },
    /// A session selector's generated checkout for an explicit branch.
    SessionBranch { branch: String },
    /// A session selector's pull-request checkout.
    PullRequest { remote: String, number: u32 },
    /// Auxiliary named-project session checkouts of one launch.
    SessionRun { run_id: String },
    /// A rehomed worker run.
    WorkerRun { run_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameOrigin {
    /// Suggested by the generator and accepted unchanged (possibly with an ordinal).
    Generated,
    /// Typed by the user in the naming editor.
    Edited,
    /// Given explicitly (`--branch`, PR head).
    Explicit,
}

pub const CHECKOUT_ALLOCATION_SCHEMA: u32 = 1;

/// Directory under the data home that holds every repository's records.
pub const CHECKOUT_ALLOCATIONS_DIR: &str = "worktree-allocations";

/// Lock file name inside `<root>/<repo_key>/`.
pub const CHECKOUT_ALLOCATION_LOCK_FILE: &str = "allocate.lock";

/// How long [`CheckoutAllocationStore::lock`] waits for another allocation.
pub const CHECKOUT_ALLOCATION_LOCK_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutAllocation {
    pub schema_version: u32,
    pub owner: AllocationOwner,
    /// Canonical source repository root and its `repo_key`.
    pub repo_root: PathBuf,
    pub repo_key: String,
    /// Project binding id (string form) when part of a named-project run.
    pub binding: Option<String>,
    pub branch: String,
    pub branch_origin: NameOrigin,
    /// True when this allocation created the branch (cleanup may delete only then).
    pub branch_created: bool,
    /// Resolved worktree path (`<repository parent>/<leaf>`) in the host's
    /// Git-compatible spelling, and its leaf.
    pub worktree_path: PathBuf,
    pub leaf: String,
    pub leaf_origin: NameOrigin,
    pub base_commit: Option<String>,
    /// Policy pinned when the names were generated (audit; never used to recompute).
    pub policy: NamingPolicy,
    pub created_at: awman_time::DateTime<awman_time::Utc>,
}

/// First 32 hex characters of SHA-256 over the JSON of `owner`. Struct and
/// enum fields serialize in declaration order, so the encoding is canonical.
pub fn owner_digest(owner: &AllocationOwner) -> String {
    let bytes = serde_json::to_vec(owner).expect("allocation owner serializes");
    sha256_hex(&bytes)[..32].to_string()
}

/// Owner-only store of [`CheckoutAllocation`] records and allocation locks.
#[derive(Debug, Clone)]
pub struct CheckoutAllocationStore {
    root: PathBuf,
}

/// Held exclusive allocation lock for one repository; released on drop.
#[derive(Debug)]
pub struct CheckoutAllocationLock {
    _file: File,
    repo_key: String,
}

impl CheckoutAllocationLock {
    /// The `repo_key` of the repository this lock serializes.
    pub fn repo_key(&self) -> &str {
        &self.repo_key
    }
}

impl CheckoutAllocationStore {
    /// `<data home>/worktree-allocations`.
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_home(env)?
                .beneath(CHECKOUT_ALLOCATIONS_DIR)
                .to_path_buf(),
        })
    }

    /// A store rooted at an explicit directory (tests and tools).
    pub fn at_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/<repo_key>/`. `repo_root` must be canonical.
    pub fn repo_dir(&self, repo_root: &Path) -> PathBuf {
        self.root.join(repo_key(repo_root))
    }

    /// `<root>/<repo_key>/<owner-digest>.json`.
    pub fn record_path(&self, repo_root: &Path, owner: &AllocationOwner) -> PathBuf {
        self.repo_dir(repo_root)
            .join(format!("{}.json", owner_digest(owner)))
    }

    /// The owner's record for `repo_root`, if any. A record with another
    /// schema version, another owner or another repository is an error.
    pub fn load(
        &self,
        repo_root: &Path,
        owner: &AllocationOwner,
    ) -> Result<Option<CheckoutAllocation>, DataError> {
        let path = self.record_path(repo_root, owner);
        // Read the version first so a future schema is reported as such, not
        // as an unparsable record.
        let Some(raw) = read_private_json::<serde_json::Value>(&path)? else {
            return Ok(None);
        };
        let version = raw.get("schemaVersion").and_then(serde_json::Value::as_u64);
        if version != Some(u64::from(CHECKOUT_ALLOCATION_SCHEMA)) {
            return Err(DataError::Other(format!(
                "checkout allocation record {} has unsupported schema version {}; expected {}",
                path.display(),
                version.map_or_else(|| "(missing)".to_string(), |v| v.to_string()),
                CHECKOUT_ALLOCATION_SCHEMA
            )));
        }
        let record: CheckoutAllocation = serde_json::from_value(raw).map_err(|e| {
            DataError::Other(format!(
                "checkout allocation record {} is not valid: {e}",
                path.display()
            ))
        })?;
        if &record.owner != owner
            || record.repo_key != repo_key(repo_root)
            || record.repo_root != repo_root
        {
            return Err(DataError::Other(format!(
                "checkout allocation record {} belongs to another owner or repository",
                path.display()
            )));
        }
        Ok(Some(record))
    }

    /// Every readable-as-a-whole record under `repo_key`. One record that
    /// cannot be read, or that belongs elsewhere, is an error.
    pub fn list_for_key(&self, repo_key: &str) -> Result<Vec<CheckoutAllocation>, DataError> {
        let dir = self.root.join(repo_key);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DataError::io(&dir, e)),
        };
        let mut records = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| DataError::io(&dir, e))?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(raw) = read_private_json::<CheckoutAllocation>(&path)? else {
                continue;
            };
            let record = self.load(&raw.repo_root, &raw.owner)?;
            match record {
                Some(record) if record.repo_key == repo_key => records.push(record),
                Some(_) => {
                    return Err(DataError::Other(format!(
                        "checkout allocation record {} belongs to another repository",
                        path.display()
                    )))
                }
                None => {}
            }
        }
        Ok(records)
    }

    /// Every record of every repository.
    pub fn list(&self) -> Result<Vec<CheckoutAllocation>, DataError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DataError::io(&self.root, e)),
        };
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| DataError::io(&self.root, e))?;
            if let Some(key) = entry.file_name().to_str() {
                if entry.path().is_dir() {
                    records.extend(self.list_for_key(key)?);
                }
            }
        }
        Ok(records)
    }

    /// Atomically write `allocation` as its owner's record.
    pub fn save(&self, allocation: &CheckoutAllocation) -> Result<(), DataError> {
        if allocation.schema_version != CHECKOUT_ALLOCATION_SCHEMA {
            return Err(DataError::Other(format!(
                "refusing to save checkout allocation with schema version {}",
                allocation.schema_version
            )));
        }
        if allocation.repo_key != repo_key(&allocation.repo_root) {
            return Err(DataError::Other(format!(
                "checkout allocation repo key '{}' does not match {}",
                allocation.repo_key,
                allocation.repo_root.display()
            )));
        }
        create_private_dir(&self.repo_dir(&allocation.repo_root))?;
        let path = self.record_path(&allocation.repo_root, &allocation.owner);
        write_private_json_atomic(&path, allocation, || Ok(()))
    }

    /// Remove the owner's record. Absent is success.
    pub fn remove(&self, repo_root: &Path, owner: &AllocationOwner) -> Result<(), DataError> {
        remove_private_file(&self.record_path(repo_root, owner))
    }

    /// Forget records for an exact recorded checkout after the caller proved both
    /// its directory and branch were removed. This never discovers or adopts work.
    ///
    /// The caller must hold this repository's allocation `lock` and make that
    /// proof while holding it: otherwise another process could re-create the
    /// same names and save a live record between the proof and this removal.
    pub fn remove_completed_checkout(
        &self,
        lock: &CheckoutAllocationLock,
        repo: &Path,
        path: &Path,
        branch: &str,
    ) -> Result<(), DataError> {
        self.remove_matching(lock, repo, path, branch, |_| true)
    }

    /// Forget records for an exact recorded checkout whose directory the caller
    /// proved removed while the branch remains, but only records whose
    /// allocation did not create that branch (an explicitly selected or
    /// pre-existing branch is not the record's work). A record that created
    /// its branch keeps it: that branch may hold the owner's commits.
    /// The same locking rule as [`Self::remove_completed_checkout`] applies.
    pub fn remove_released_checkout(
        &self,
        lock: &CheckoutAllocationLock,
        repo: &Path,
        path: &Path,
        branch: &str,
    ) -> Result<(), DataError> {
        self.remove_matching(lock, repo, path, branch, |a| !a.branch_created)
    }

    fn remove_matching(
        &self,
        lock: &CheckoutAllocationLock,
        repo: &Path,
        path: &Path,
        branch: &str,
        removable: impl Fn(&CheckoutAllocation) -> bool,
    ) -> Result<(), DataError> {
        if lock.repo_key() != repo_key(repo) {
            return Err(DataError::Other(format!(
                "allocation lock for '{}' does not cover {}",
                lock.repo_key(),
                repo.display()
            )));
        }
        let entries = match std::fs::read_dir(self.repo_dir(repo)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(DataError::Other(e.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| DataError::Other(e.to_string()))?;
            if entry.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(raw) = read_private_json::<serde_json::Value>(&entry.path())? else {
                continue;
            };
            if raw.get("worktreePath").and_then(|v| v.as_str()) != path.to_str()
                || raw.get("branch").and_then(|v| v.as_str()) != Some(branch)
            {
                continue;
            }
            let owner: AllocationOwner =
                serde_json::from_value(raw["owner"].clone()).map_err(|e| {
                    DataError::Other(format!(
                        "checkout allocation record {}: {e}",
                        entry.path().display()
                    ))
                })?;
            // The ordinary loader validates schema, owner and repository before removal.
            if self.load(repo, &owner)?.as_ref().is_some_and(&removable) {
                self.remove(repo, &owner)?;
            }
        }
        Ok(())
    }

    /// Exclusive cross-process lock `<root>/<repo_key>/allocate.lock`, waiting
    /// at most [`CHECKOUT_ALLOCATION_LOCK_WAIT`].
    pub fn lock(&self, repo_root: &Path) -> Result<CheckoutAllocationLock, DataError> {
        self.lock_with_wait(repo_root, CHECKOUT_ALLOCATION_LOCK_WAIT)
    }

    /// [`Self::lock_with_wait`] that tells "still held" (`Ok(None)`) from a
    /// failure.
    pub fn try_lock(
        &self,
        repo_root: &Path,
        wait: Duration,
    ) -> Result<Option<CheckoutAllocationLock>, DataError> {
        let dir = self.repo_dir(repo_root);
        create_private_dir(&dir)?;
        let path = dir.join(CHECKOUT_ALLOCATION_LOCK_FILE);
        Ok(
            lock_private_timeout(&path, LockMode::Exclusive, wait, || Ok(()))?.map(|file| {
                CheckoutAllocationLock {
                    _file: file,
                    repo_key: repo_key(repo_root),
                }
            }),
        )
    }

    /// [`Self::lock`] with an explicit bound.
    pub fn lock_with_wait(
        &self,
        repo_root: &Path,
        wait: Duration,
    ) -> Result<CheckoutAllocationLock, DataError> {
        match self.try_lock(repo_root, wait)? {
            Some(lock) => Ok(lock),
            None => Err(DataError::Other(format!(
                "another awman process is allocating a checkout in {} (lock {} still held after {}s); retry when it finishes",
                repo_root.display(),
                self.repo_dir(repo_root)
                    .join(CHECKOUT_ALLOCATION_LOCK_FILE)
                    .display(),
                wait.as_secs()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> AllocationOwner {
        AllocationOwner {
            kind: AllocationOwnerKind::WorkItem {
                key: "linear:ENG-123".into(),
            },
            project: None,
        }
    }

    #[test]
    fn owner_digest_is_stable_and_distinguishes_owners() {
        let a = owner_digest(&owner());
        assert_eq!(a.len(), 32);
        assert_eq!(a, owner_digest(&owner()));
        let mut other = owner();
        other.project = Some("p".into());
        assert_ne!(a, owner_digest(&other));
    }

    #[test]
    fn forgetting_a_completed_checkout_requires_its_lock_and_an_exact_match() {
        let sandbox = awman_test_support::TestSandbox::new();
        let store = CheckoutAllocationStore::at_root(sandbox.home().join("allocations"));
        let repo = sandbox.work().join("app");
        let other_repo = sandbox.work().join("other");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other_repo).unwrap();
        let record = |owner: AllocationOwner, leaf: &str, branch: &str| CheckoutAllocation {
            schema_version: CHECKOUT_ALLOCATION_SCHEMA,
            owner,
            repo_root: repo.clone(),
            repo_key: repo_key(&repo),
            binding: None,
            branch: branch.into(),
            branch_origin: NameOrigin::Generated,
            branch_created: true,
            worktree_path: sandbox.work().join("trees").join(leaf),
            leaf: leaf.into(),
            leaf_origin: NameOrigin::Generated,
            base_commit: None,
            policy: crate::data::checkout_paths::NamingPolicy::default(),
            created_at: awman_time::Utc::now(),
        };
        let mut second = owner();
        second.project = Some("p".into());
        let gone = record(owner(), "awman-ENG-1", "awman/ENG-1");
        let live = record(second.clone(), "awman-ENG-1-2", "awman/ENG-1-2");
        // Allocation records introduced with readable names must retain the
        // timestamp bytes already written by the former chrono backend.
        for timestamp in [
            "2026-12-18T12:34:56Z",
            "2026-12-18T12:34:56.123Z",
            "2026-12-18T12:34:56.123456Z",
            "2026-12-18T12:34:56.123456789Z",
        ] {
            let mut historical = serde_json::to_value(&gone).unwrap();
            historical["createdAt"] = serde_json::json!(timestamp);
            let decoded: CheckoutAllocation = serde_json::from_value(historical.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), historical);
        }
        store.save(&gone).unwrap();
        store.save(&live).unwrap();

        // Another repository's lock does not authorize the removal.
        let wrong = store.lock(&other_repo).unwrap();
        assert!(store
            .remove_completed_checkout(&wrong, &repo, &gone.worktree_path, &gone.branch)
            .is_err());
        drop(wrong);
        assert!(store.load(&repo, &owner()).unwrap().is_some());

        let lock = store.lock(&repo).unwrap();
        store
            .remove_completed_checkout(&lock, &repo, &gone.worktree_path, &gone.branch)
            .unwrap();
        assert!(store.load(&repo, &owner()).unwrap().is_none());
        // A record for other names (or another owner) is never touched.
        assert_eq!(store.load(&repo, &second).unwrap(), Some(live.clone()));

        // Releasing a checkout whose branch remains forgets only a record
        // that did not create that branch.
        store
            .remove_released_checkout(&lock, &repo, &live.worktree_path, &live.branch)
            .unwrap();
        assert_eq!(store.load(&repo, &second).unwrap(), Some(live.clone()));
        let mut explicit = live;
        explicit.branch_created = false;
        store.save(&explicit).unwrap();
        store
            .remove_released_checkout(&lock, &repo, &explicit.worktree_path, &explicit.branch)
            .unwrap();
        assert!(store.load(&repo, &second).unwrap().is_none());
    }

    #[test]
    fn owner_wire_shape_is_tagged() {
        let json = serde_json::to_value(AllocationOwner {
            kind: AllocationOwnerKind::PullRequest {
                remote: "origin".into(),
                number: 12,
            },
            project: Some("p".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": {"kind": "pull_request", "remote": "origin", "number": 12}, "project": "p"})
        );
    }
}
