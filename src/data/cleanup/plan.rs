//! The cleanup plan: what discovery proposes and why.
//!
//! A plan is a proposal. It grants no permission over whatever later exists
//! at the same name or path: every eligible candidate carries the
//! [`SafetyFacts`] that removal must re-establish under the producer's lock.
//!
//! Wire shape: every record is `serde` in `snake_case`, every field added
//! later must be `#[serde(default)]`, and every kind enum has an
//! `#[serde(other)]` variant so an older peer decodes a newer plan instead of
//! rejecting it. An unknown kind is never eligible for deletion.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::data::cleanup::roots::RootSource;
use crate::data::error::DataError;

/// What kind of thing a candidate is. The category fixes the deletion stage
/// and which step owns its mechanics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupCategory {
    /// A stopped awman container, sandbox or builtin session (with its disk).
    StoppedRuntimeObject,
    /// An awman-owned image in a Docker or Apple store.
    RuntimeImage,
    /// An individually identifiable builder-cache entry.
    BuilderCache,
    /// An awman-created runtime volume.
    RuntimeVolume,
    /// The network awman's Docker containers join.
    RuntimeNetwork,
    /// An image built for a pulled worker lease.
    LeaseImage,
    /// A registration in the builtin image catalogue.
    BuiltinImageRegistration,
    /// An extracted layer in the builtin layer store.
    BuiltinLayer,
    /// An archive in the builtin OCI archive cache.
    BuiltinOciArchive,
    /// A directory under the worktree root with no Git registration.
    OrphanWorktree,
    /// Completed workflow state in a repository.
    WorkflowState,
    /// A `context/workflows/<run>` directory.
    WorkflowContext,
    /// An `api/sessions/<id>` payload directory of an ended session.
    ApiSessionData,
    /// A retained pre-migration database backup.
    MigrationBackup,
    /// The saved squad daemon environment in the OS keychain (`--squad-env`).
    SquadEnvironment,
    /// A category this build does not know. Never eligible.
    #[serde(other)]
    Unknown,
}

impl CleanupCategory {
    /// Every known category, in presentation order.
    pub const ALL: [CleanupCategory; 15] = [
        Self::StoppedRuntimeObject,
        Self::RuntimeImage,
        Self::BuilderCache,
        Self::RuntimeVolume,
        Self::RuntimeNetwork,
        Self::LeaseImage,
        Self::BuiltinImageRegistration,
        Self::BuiltinLayer,
        Self::BuiltinOciArchive,
        Self::OrphanWorktree,
        Self::WorkflowState,
        Self::WorkflowContext,
        Self::ApiSessionData,
        Self::MigrationBackup,
        Self::SquadEnvironment,
    ];

    /// When this category is removed relative to the others.
    pub fn stage(self) -> DeletionStage {
        match self {
            Self::StoppedRuntimeObject => DeletionStage::StoppedObjects,
            Self::RuntimeNetwork => DeletionStage::Networks,
            Self::RuntimeImage | Self::LeaseImage => DeletionStage::Images,
            Self::BuiltinImageRegistration => DeletionStage::Registrations,
            Self::BuiltinLayer => DeletionStage::Layers,
            Self::BuilderCache | Self::RuntimeVolume | Self::BuiltinOciArchive => {
                DeletionStage::Caches
            }
            Self::OrphanWorktree
            | Self::WorkflowState
            | Self::WorkflowContext
            | Self::ApiSessionData
            | Self::MigrationBackup => DeletionStage::Files,
            Self::SquadEnvironment | Self::Unknown => DeletionStage::Keychain,
        }
    }

    /// Heading used by every frontend.
    pub fn label(self) -> &'static str {
        match self {
            Self::StoppedRuntimeObject => "Stopped containers and sessions",
            Self::RuntimeImage => "Runtime images",
            Self::BuilderCache => "Builder cache",
            Self::RuntimeVolume => "Runtime volumes",
            Self::RuntimeNetwork => "Runtime networks",
            Self::LeaseImage => "Lease images",
            Self::BuiltinImageRegistration => "Builtin image registrations",
            Self::BuiltinLayer => "Builtin extracted layers",
            Self::BuiltinOciArchive => "Builtin archive cache",
            Self::OrphanWorktree => "Orphaned worktree directories",
            Self::WorkflowState => "Completed workflow state",
            Self::WorkflowContext => "Workflow context directories",
            Self::ApiSessionData => "Ended API session data",
            Self::MigrationBackup => "Pre-migration database backups",
            Self::SquadEnvironment => "Squad daemon environment",
            Self::Unknown => "Unrecognized",
        }
    }
}

/// Removal order. Dependents go first: stopped objects before the networks and
/// images they use, images and registrations before the layers they leave
/// unreferenced, files last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionStage {
    StoppedObjects,
    Networks,
    Images,
    Registrations,
    Layers,
    Caches,
    Files,
    Keychain,
}

/// Which runtime family or store a candidate lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    Docker,
    Apple,
    Builtin,
    /// The awman data home (worktrees, context, API sessions, backups).
    DataHome,
    /// Per-repository state under `<git root>/.awman`.
    Repository,
    Keychain,
    #[serde(other)]
    Unknown,
}

impl StoreKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Docker => "Docker",
            Self::Apple => "Apple Containers",
            Self::Builtin => "builtin",
            Self::DataHome => "awman data",
            Self::Repository => "repository",
            Self::Keychain => "OS keychain",
            Self::Unknown => "unknown store",
        }
    }
}

/// One concrete store: a runtime endpoint, a state root or the data home.
/// `location` distinguishes two stores of one kind (a Docker endpoint, a
/// custom builtin `stateDir`) and is shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CleanupStore {
    pub kind: StoreKind,
    #[serde(default)]
    pub location: String,
}

impl CleanupStore {
    pub fn new(kind: StoreKind, location: impl Into<String>) -> Self {
        Self {
            kind,
            location: location.into(),
        }
    }

    pub fn describe(&self) -> String {
        if self.location.is_empty() {
            self.kind.label().to_string()
        } else {
            format!("{} ({})", self.kind.label(), self.location)
        }
    }
}

/// Whether a filesystem node was a directory or a regular file when reviewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Directory,
    File,
}

/// The filesystem identity of a reviewed node. A different node at the same
/// path is a replacement and is never removed in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub device: u64,
    pub inode: u64,
    pub kind: NodeKind,
}

impl NodeIdentity {
    /// Identity from no-follow metadata. `None` for a symlink or special
    /// file (never a candidate) and on platforms without stable node ids.
    pub fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        let kind = if meta.file_type().is_symlink() {
            return None;
        } else if meta.is_dir() {
            NodeKind::Directory
        } else if meta.is_file() {
            NodeKind::File
        } else {
            return None;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                device: meta.dev(),
                inode: meta.ino(),
                kind,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = kind;
            None
        }
    }
}

/// The stable identity removal is allowed to act on. Never a bare name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceIdentity {
    /// A runtime object addressed by its immutable runtime id. `name` and
    /// `digest` are evidence that must still match that id at removal.
    RuntimeObject {
        id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        digest: Option<String>,
    },
    /// A path confined to an owned root: `root` is the owned root in its
    /// trusted spelling, `relative` has only normal components, and `node`
    /// (with `root_node`) is what was reviewed there.
    ConfinedPath {
        root: PathBuf,
        relative: PathBuf,
        #[serde(default)]
        root_node: Option<NodeIdentity>,
        #[serde(default)]
        node: Option<NodeIdentity>,
    },
    /// A record in an awman store (catalogue row, cache entry), addressed by
    /// its key and the revision or digest that was reviewed.
    StoreRecord {
        key: String,
        #[serde(default)]
        revision: Option<String>,
    },
    /// An OS keychain item. Its value is never part of a plan.
    KeychainItem { service: String, account: String },
}

impl ResourceIdentity {
    pub fn runtime_object(id: impl Into<String>) -> Self {
        Self::RuntimeObject {
            id: id.into(),
            name: None,
            digest: None,
        }
    }

    /// A confined path. Refuses an empty, absolute or traversing `relative`
    /// so a candidate can never name something outside its owned root.
    pub fn confined_path(
        root: impl Into<PathBuf>,
        relative: impl AsRef<Path>,
        root_node: Option<NodeIdentity>,
        node: Option<NodeIdentity>,
    ) -> Result<Self, DataError> {
        let root = root.into();
        let relative = relative.as_ref();
        let confined = relative.components().next().is_some()
            && relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
        if !root.is_absolute() || !confined {
            return Err(DataError::InvalidPath {
                path: root.join(relative),
                reason: "cleanup path must be a plain relative path under an absolute owned root"
                    .into(),
            });
        }
        Ok(Self::ConfinedPath {
            root,
            relative: relative.to_path_buf(),
            root_node,
            node,
        })
    }

    /// The lexical absolute path of a confined path. For display and for
    /// handing to the confined no-follow helpers; never to be canonicalized
    /// or followed.
    pub fn path(&self) -> Option<PathBuf> {
        match self {
            Self::ConfinedPath { root, relative, .. } => Some(root.join(relative)),
            _ => None,
        }
    }

    /// Stable key of this identity within its store.
    pub fn key(&self) -> String {
        match self {
            Self::RuntimeObject { id, .. } => format!("id:{id}"),
            Self::ConfinedPath { root, relative, .. } => {
                format!("path:{}", root.join(relative).display())
            }
            Self::StoreRecord { key, .. } => format!("record:{key}"),
            Self::KeychainItem { service, account } => format!("keychain:{service}/{account}"),
        }
    }
}

/// How much a byte figure can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateQuality {
    /// Measured from the store's own accounting.
    Exact,
    /// Derived (a logical size, a walk that could not see sharing).
    Estimated,
    /// No figure. Shown as the word "unknown", never as zero.
    #[serde(other)]
    Unknown,
}

/// A candidate's size. `logical_bytes` is what the object claims to be;
/// `reclaimable_bytes` is what removing it is expected to free. The two are
/// reported apart and never added together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteEstimate {
    #[serde(default)]
    pub logical_bytes: Option<u64>,
    #[serde(default)]
    pub reclaimable_bytes: Option<u64>,
    pub quality: EstimateQuality,
    /// Identifies storage shared with other candidates in the same store (a
    /// layer digest, a cache blob). Candidates with the same key are counted
    /// once in a total.
    #[serde(default)]
    pub dedup_key: Option<String>,
}

impl ByteEstimate {
    pub fn unknown() -> Self {
        Self {
            logical_bytes: None,
            reclaimable_bytes: None,
            quality: EstimateQuality::Unknown,
            dedup_key: None,
        }
    }

    /// Reclaimable and logical size are the same measured figure.
    pub fn exact(bytes: u64) -> Self {
        Self {
            logical_bytes: Some(bytes),
            reclaimable_bytes: Some(bytes),
            quality: EstimateQuality::Exact,
            dedup_key: None,
        }
    }

    pub fn estimated(bytes: u64) -> Self {
        Self {
            quality: EstimateQuality::Estimated,
            ..Self::exact(bytes)
        }
    }

    /// A logical size whose reclaimable share is not known (an image whose
    /// layers may be shared).
    pub fn logical_only(bytes: u64) -> Self {
        Self {
            logical_bytes: Some(bytes),
            reclaimable_bytes: None,
            quality: EstimateQuality::Unknown,
            dedup_key: None,
        }
    }

    pub fn shared(mut self, dedup_key: impl Into<String>) -> Self {
        self.dedup_key = Some(dedup_key.into());
        self
    }
}

impl Default for ByteEstimate {
    fn default() -> Self {
        Self::unknown()
    }
}

/// Deduplicated byte totals over a set of candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteTotals {
    /// Sum of reclaimable bytes, each shared unit counted once.
    #[serde(default)]
    pub reclaimable_bytes: u64,
    /// Sum of logical bytes, each shared unit counted once. Not comparable
    /// with, and never added to, `reclaimable_bytes`.
    #[serde(default)]
    pub logical_bytes: u64,
    /// Distinct storage units with no reclaimable figure. When non-zero the
    /// reclaimable total is a lower bound and must be presented as such.
    #[serde(default)]
    pub unknown: usize,
    /// Whether any counted figure was an estimate.
    #[serde(default)]
    pub estimated: bool,
}

impl ByteTotals {
    /// Total over `items`. Two items with the same dedup key in the same
    /// store are one storage unit; its largest reported figure is used.
    pub fn of<'a>(items: impl IntoIterator<Item = (&'a CleanupStore, &'a ByteEstimate)>) -> Self {
        #[derive(Default)]
        struct Unit {
            reclaimable: Option<u64>,
            logical: Option<u64>,
            estimated: bool,
        }
        let mut shared: BTreeMap<(&CleanupStore, &str), Unit> = BTreeMap::new();
        let mut single: Vec<Unit> = Vec::new();
        for (store, estimate) in items {
            let unit = match estimate.dedup_key.as_deref() {
                Some(key) => shared.entry((store, key)).or_default(),
                None => {
                    single.push(Unit::default());
                    single.last_mut().expect("just pushed")
                }
            };
            unit.reclaimable = unit.reclaimable.max(estimate.reclaimable_bytes);
            unit.logical = unit.logical.max(estimate.logical_bytes);
            unit.estimated |=
                estimate.reclaimable_bytes.is_some() && estimate.quality != EstimateQuality::Exact;
        }
        let mut totals = Self::default();
        for unit in shared.into_values().chain(single) {
            match unit.reclaimable {
                Some(bytes) => {
                    totals.reclaimable_bytes = totals.reclaimable_bytes.saturating_add(bytes)
                }
                None => totals.unknown += 1,
            }
            totals.logical_bytes = totals
                .logical_bytes
                .saturating_add(unit.logical.unwrap_or(0));
            totals.estimated |= unit.estimated;
        }
        totals
    }
}

/// Why a candidate is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainKind {
    /// A live owner refers to it.
    Referenced,
    /// A reference source could not be read, so absence is not established.
    UnknownReference,
    /// It is running, leased, pending or tied to resume/profile reconciliation.
    Active,
    /// Uncommitted, untracked or unpublished work, or no proof there is none.
    UnpublishedWork,
    /// A required source image of an enabled builtin builder.
    EnabledBuilderSource,
    /// Ownership was not proved (a name match alone is not proof).
    NotOwned,
    /// The backend cannot remove it by identity or cannot prove non-use.
    Unsupported,
    /// It differs from what was reviewed.
    Changed,
    /// The producer's lock could not be obtained within its bound.
    LockBusy,
    /// Metadata is missing, corrupt or from an incompatible protocol.
    UnreadableMetadata,
    #[serde(other)]
    Other,
}

/// A retention decision with the sentence shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    pub kind: RetainKind,
    pub detail: String,
}

impl Retention {
    pub fn new(kind: RetainKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// `retained: enabled builder source for <owner>`.
    pub fn enabled_builder_source(owner: &str) -> Self {
        Self::new(
            RetainKind::EnabledBuilderSource,
            format!("enabled builder source for {owner}"),
        )
    }
}

/// What discovery decided about a candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Disposition {
    /// Proposed for removal, subject to revalidation.
    Eligible,
    Retained {
        reason: Retention,
    },
    /// Could not be inspected (skipped). Never a deletion.
    Unavailable {
        reason: String,
    },
}

impl Disposition {
    pub fn retained(kind: RetainKind, detail: impl Into<String>) -> Self {
        Self::Retained {
            reason: Retention::new(kind, detail),
        }
    }

    pub fn is_eligible(&self) -> bool {
        matches!(self, Self::Eligible)
    }
}

/// How ownership was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipKind {
    /// An awman ownership label on the runtime object.
    Label,
    /// A record in an awman store names this exact identity.
    StoreRecord,
    /// A node of the expected type directly inside an awman-owned root.
    OwnedRoot,
    /// The established naming convention. Supporting evidence only: on its
    /// own it never makes a candidate eligible.
    NamingConvention,
    #[serde(other)]
    Other,
}

impl OwnershipKind {
    /// Whether this kind of evidence can, by itself, prove ownership.
    pub fn is_proof(self) -> bool {
        matches!(self, Self::Label | Self::StoreRecord | Self::OwnedRoot)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipEvidence {
    pub kind: OwnershipKind,
    pub detail: String,
}

impl OwnershipEvidence {
    pub fn new(kind: OwnershipKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

/// The producer exclusion a category's removal must hold while it
/// revalidates and deletes. See `engine::cleanup` for the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupLock {
    /// Builtin catalogue lock (`BuiltinState::lock`).
    BuiltinCatalog,
    /// Builtin import lock, then the catalogue lock, then the image's
    /// exclusive lease (`BuiltinState::import_lock_cancellable`, `lock`,
    /// `image_lease(image, true)`).
    BuiltinImport,
    /// The OCI cache entry's exclusive operation lock, the same one an
    /// acquisition holds.
    OciCacheEntry,
    /// The per-image build lock (`data::image_build_lock`).
    ImageBuild,
    /// The workflow run's state lock / ownership lease.
    WorkflowRun,
    /// The checkout allocation lock used when a worktree is created.
    WorktreeAllocation,
    /// A transaction on the shared database (sessions, leases, API
    /// lifecycle rows).
    SharedDatabase,
    /// The runtime's own atomic remove-by-id, which refuses an object in use.
    RuntimeAtomic,
    /// The lock held while migrating the shared database.
    DatabaseMigration,
    /// Serializes squad environment writes and cleanup.
    SquadEnvironment,
    /// No filesystem or runtime lock.
    None,
    #[serde(other)]
    Other,
}

/// What was true at review time and must be true again at removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyFacts {
    /// How ownership was proved. Empty means it was not.
    #[serde(default)]
    pub ownership: Vec<OwnershipEvidence>,
    /// A digest, generation, head commit or size+mtime that changes when the
    /// object does. Removal compares it and retains on a mismatch.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// The lifecycle state seen ("exited", "completed", "ended").
    #[serde(default)]
    pub observed_state: Option<String>,
    /// Reference sources that were complete and held no reference.
    #[serde(default)]
    pub checked_sources: Vec<RootSource>,
    /// The exclusion removal must hold.
    pub lock: CleanupLock,
}

impl SafetyFacts {
    pub fn new(lock: CleanupLock) -> Self {
        Self {
            ownership: Vec::new(),
            fingerprint: None,
            observed_state: None,
            checked_sources: Vec::new(),
            lock,
        }
    }

    pub fn owned_by(mut self, kind: OwnershipKind, detail: impl Into<String>) -> Self {
        self.ownership.push(OwnershipEvidence::new(kind, detail));
        self
    }

    pub fn fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.fingerprint = Some(fingerprint.into());
        self
    }

    pub fn observed(mut self, state: impl Into<String>) -> Self {
        self.observed_state = Some(state.into());
        self
    }

    pub fn checked(mut self, sources: impl IntoIterator<Item = RootSource>) -> Self {
        self.checked_sources.extend(sources);
        self
    }

    /// Ownership is proved by at least one kind that is proof on its own.
    pub fn ownership_proved(&self) -> bool {
        self.ownership.iter().any(|e| e.kind.is_proof())
    }
}

/// Stable id of a candidate within one plan and its results.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CandidateId(pub String);

impl std::fmt::Display for CandidateId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One entry of the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupCandidate {
    pub id: CandidateId,
    pub category: CleanupCategory,
    pub store: CleanupStore,
    pub identity: ResourceIdentity,
    /// Human-readable name. Never a secret value.
    pub label: String,
    #[serde(default)]
    pub bytes: ByteEstimate,
    pub disposition: Disposition,
    pub safety: SafetyFacts,
}

impl CleanupCandidate {
    /// Build a candidate. The requested disposition is downgraded to
    /// retained when the record itself cannot support a deletion: an unknown
    /// category, or ownership resting on nothing better than a name.
    pub fn new(
        category: CleanupCategory,
        store: CleanupStore,
        identity: ResourceIdentity,
        label: impl Into<String>,
        bytes: ByteEstimate,
        safety: SafetyFacts,
        disposition: Disposition,
    ) -> Self {
        let id = CandidateId(format!(
            "{}|{}|{}",
            serde_plain(&category),
            store.describe(),
            identity.key()
        ));
        let disposition = match disposition {
            Disposition::Eligible if category == CleanupCategory::Unknown => {
                Disposition::retained(RetainKind::Unsupported, "unrecognized cleanup category")
            }
            Disposition::Eligible if !safety.ownership_proved() => Disposition::retained(
                RetainKind::NotOwned,
                "ownership is not proved; a name match alone is not proof",
            ),
            Disposition::Eligible
                if !super::confined::REMOVAL_SUPPORTED
                    && matches!(identity, ResourceIdentity::ConfinedPath { .. }) =>
            {
                Disposition::retained(
                    RetainKind::Unsupported,
                    super::confined::UNSUPPORTED_REMOVAL,
                )
            }
            other => other,
        };
        Self {
            id,
            category,
            store,
            identity,
            label: label.into(),
            bytes,
            disposition,
            safety,
        }
    }

    pub fn is_eligible(&self) -> bool {
        self.disposition.is_eligible()
    }

    /// The same candidate, retained.
    pub fn retain(mut self, kind: RetainKind, detail: impl Into<String>) -> Self {
        self.disposition = Disposition::retained(kind, detail);
        self
    }
}

fn serde_plain(category: &CleanupCategory) -> String {
    serde_json::to_value(category)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// Whether a store (or one category in it) could be inspected at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreAvailability {
    Available,
    /// Not installed, not running, unreachable, timed out or cancelled.
    Unavailable,
    /// Reachable, but this category cannot be cleaned by identity there.
    Unsupported,
    #[serde(other)]
    Unknown,
}

/// A store-level line of the plan: a skipped runtime or an unsupported
/// category. `category: None` covers the whole store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStatus {
    pub store: CleanupStore,
    #[serde(default)]
    pub category: Option<CleanupCategory>,
    pub availability: StoreAvailability,
    #[serde(default)]
    pub reason: String,
}

impl StoreStatus {
    pub fn available(store: CleanupStore) -> Self {
        Self {
            store,
            category: None,
            availability: StoreAvailability::Available,
            reason: String::new(),
        }
    }

    pub fn unavailable(store: CleanupStore, reason: impl Into<String>) -> Self {
        Self {
            store,
            category: None,
            availability: StoreAvailability::Unavailable,
            reason: reason.into(),
        }
    }

    pub fn unsupported(
        store: CleanupStore,
        category: CleanupCategory,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            store,
            category: Some(category),
            availability: StoreAvailability::Unsupported,
            reason: reason.into(),
        }
    }

    /// Counts as "skipped" in the totals.
    pub fn is_skipped(&self) -> bool {
        self.availability != StoreAvailability::Available
    }
}

/// The whole proposal: every candidate with its disposition, plus the stores
/// and categories that were skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPlan {
    #[serde(default)]
    pub candidates: Vec<CleanupCandidate>,
    #[serde(default)]
    pub stores: Vec<StoreStatus>,
}

impl CleanupPlan {
    /// Append another inventory's findings. A candidate id already present is
    /// kept once, and a retained or unavailable sighting wins over an
    /// eligible one: two views that disagree protect the object.
    pub fn merge(&mut self, candidates: Vec<CleanupCandidate>, stores: Vec<StoreStatus>) {
        for candidate in candidates {
            match self.candidates.iter_mut().find(|c| c.id == candidate.id) {
                Some(existing) => {
                    if existing.is_eligible() && !candidate.is_eligible() {
                        *existing = candidate;
                    }
                }
                None => self.candidates.push(candidate),
            }
        }
        self.stores.extend(stores);
    }

    pub fn eligible(&self) -> impl Iterator<Item = &CleanupCandidate> {
        self.candidates.iter().filter(|c| c.is_eligible())
    }

    pub fn has_eligible(&self) -> bool {
        self.eligible().next().is_some()
    }

    /// Eligible candidates in removal order: by [`DeletionStage`], keeping
    /// discovery order within a stage.
    pub fn deletion_order(&self) -> Vec<&CleanupCandidate> {
        let mut ordered: Vec<&CleanupCandidate> = self.eligible().collect();
        ordered.sort_by_key(|c| c.category.stage());
        ordered
    }

    /// Deduplicated bytes the eligible candidates are expected to free.
    pub fn eligible_bytes(&self) -> ByteTotals {
        ByteTotals::of(self.eligible().map(|c| (&c.store, &c.bytes)))
    }

    /// Deduplicated bytes held by retained candidates.
    pub fn retained_bytes(&self) -> ByteTotals {
        ByteTotals::of(
            self.candidates
                .iter()
                .filter(|c| matches!(c.disposition, Disposition::Retained { .. }))
                .map(|c| (&c.store, &c.bytes)),
        )
    }
}
