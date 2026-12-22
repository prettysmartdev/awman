//! The reference-root inventory: everything that keeps an object alive.
//!
//! A [`ReferenceRoots`] value is a read-only snapshot assembled from several
//! authoritative sources (projects, workflow runs, worktrees, squad tasks,
//! leases, sessions, image preparations, API lifecycle state). Each source is
//! either complete or *unknown*. The one rule that matters:
//!
//! > Absence is established only by complete sources. A source that is
//! > missing, corrupt, unreachable or simply was not collected yields
//! > [`Reference::Unknown`], and unknown retains the candidate.
//!
//! So a default, empty inventory protects everything, and a collector can
//! only ever make something deletable by positively reporting a source as
//! complete.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::data::cleanup::plan::{Disposition, RetainKind, Retention, StoreKind};

/// What kind of object a root keeps alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    /// An image, keyed by tag, image id and digest (all are aliases).
    Image,
    /// An extracted layer, keyed by digest.
    Layer,
    /// An OCI archive cache entry, keyed by its cache key.
    OciArchive,
    /// A worktree directory, keyed by its absolute path.
    Worktree,
    /// A workflow run, keyed by invocation id.
    WorkflowRun,
    /// A container, sandbox or session, keyed by runtime id and name.
    RuntimeObject,
    /// An API session, keyed by session id.
    ApiSession,
}

/// An authoritative place references come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootSource {
    /// Registered projects and repositories with their setup, base and agent
    /// image identities.
    Projects,
    /// Workflow state: running, paused and resumable (including failed) runs.
    Workflows,
    /// Git worktree registrations plus awman's adoption and cleanup records.
    Worktrees,
    /// Squad tasks and their images and checkouts.
    SquadTasks,
    /// Worker leases and installed lease images.
    WorkerLeases,
    /// Live and stopped sessions and sandboxes, pending profile cleanup and
    /// native ownership records.
    Sessions,
    /// Image import, build and acquisition leases and pending receipts, and
    /// the builtin catalogue's registration-to-layer references.
    ImagePreparations,
    /// API session, terminal and execution lifecycle state.
    ApiSessions,
    /// Command-invocation pins on context directories.
    ContextPins,
}

impl RootSource {
    pub const ALL: [RootSource; 9] = [
        Self::Projects,
        Self::Workflows,
        Self::Worktrees,
        Self::SquadTasks,
        Self::WorkerLeases,
        Self::Sessions,
        Self::ImagePreparations,
        Self::ApiSessions,
        Self::ContextPins,
    ];

    /// The kinds of object this source can keep alive. A candidate of kind
    /// `k` is unreferenced only when every source covering `k` is complete.
    pub fn covers(self, kind: RootKind) -> bool {
        use RootKind::*;
        match self {
            Self::Projects => matches!(kind, Image),
            Self::Workflows => matches!(kind, Image | Worktree | WorkflowRun | RuntimeObject),
            Self::Worktrees => matches!(kind, Image | Worktree),
            Self::SquadTasks => matches!(kind, Image | RuntimeObject),
            Self::WorkerLeases => matches!(kind, Image),
            Self::Sessions => matches!(kind, Image | Worktree | RuntimeObject | ApiSession),
            Self::ImagePreparations => matches!(kind, Image | Layer | OciArchive),
            Self::ApiSessions => matches!(kind, ApiSession | WorkflowRun | RuntimeObject),
            Self::ContextPins => matches!(kind, WorkflowRun),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Projects => "registered projects",
            Self::Workflows => "workflow state",
            Self::Worktrees => "worktree registrations",
            Self::SquadTasks => "squad tasks",
            Self::WorkerLeases => "worker leases",
            Self::Sessions => "sessions and sandboxes",
            Self::ImagePreparations => "image preparations",
            Self::ApiSessions => "API session state",
            Self::ContextPins => "context pins",
        }
    }
}

/// Whether a source was read completely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SourceState {
    /// Every reference this source holds is in the inventory.
    Complete,
    /// The source could not be read (in full). Its absence of a reference
    /// proves nothing.
    Unknown { reason: String },
}

/// One live reference: `owner` keeps the object named by `keys` alive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootEntry {
    pub source: RootSource,
    pub kind: RootKind,
    /// Every spelling that names the object: for an image its tag, image id
    /// and digest. A candidate matching any one of them is referenced, so a
    /// renamed or retargeted tag does not remove liveness.
    pub keys: BTreeSet<String>,
    /// Name families the owner keeps alive without listing every member: a
    /// repository's image stem `awman-web` covers `awman-web:latest` and
    /// `awman-web-<agent>:latest`. A key belongs to a family when it equals
    /// the family or continues it with `-`, `:` or `@`. Deliberately broad:
    /// a family may protect a neighbour, never expose one.
    #[serde(default)]
    pub families: BTreeSet<String>,
    /// Who holds the reference, for the retained reason ("project web",
    /// "resumable workflow 3f2a…").
    pub owner: String,
}

impl RootEntry {
    pub fn new(
        source: RootSource,
        kind: RootKind,
        keys: impl IntoIterator<Item = impl Into<String>>,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            source,
            kind,
            keys: keys
                .into_iter()
                .map(Into::into)
                .filter(|k: &String| !k.is_empty())
                .collect(),
            families: BTreeSet::new(),
            owner: owner.into(),
        }
    }

    /// Also keep alive every name in `family` (see [`Self::families`]).
    pub fn family(mut self, family: impl Into<String>) -> Self {
        let family = family.into();
        if !family.is_empty() {
            self.families.insert(family);
        }
        self
    }

    /// Whether this entry keeps `key` alive.
    pub fn covers(&self, key: &str) -> bool {
        self.keys.contains(key)
            || self.families.iter().any(|family| {
                key.strip_prefix(family.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', ':', '@']))
            })
    }
}

/// The answer to "does anything still refer to this?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// A live owner refers to it.
    Referenced { source: RootSource, owner: String },
    /// No reference was found, but at least one covering source is not
    /// complete. Protects the candidate exactly like `Referenced`.
    Unknown { source: RootSource, reason: String },
    /// Every covering source is complete and none refers to it.
    Unreferenced { checked: Vec<RootSource> },
}

impl Reference {
    /// The only answer that permits deletion.
    pub fn is_unreferenced(&self) -> bool {
        matches!(self, Self::Unreferenced { .. })
    }

    /// The disposition this answer implies on its own. `Unreferenced` is
    /// necessary for eligibility, not sufficient: the category still has to
    /// prove ownership and its own lifecycle conditions.
    pub fn disposition(&self) -> Disposition {
        match self {
            Self::Referenced { owner, .. } => {
                Disposition::retained(RetainKind::Referenced, format!("in use by {owner}"))
            }
            Self::Unknown { source, reason } => Disposition::retained(
                RetainKind::UnknownReference,
                format!(
                    "cannot rule out a reference from {}: {reason}",
                    source.label()
                ),
            ),
            Self::Unreferenced { .. } => Disposition::Eligible,
        }
    }
}

/// Reason recorded for a source nobody reported on.
pub const NOT_COLLECTED: &str = "not inspected";

/// The snapshot. Starts with every source unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceRoots {
    /// State per source and, optionally, per kind within it. A source with
    /// no entry here is unknown ([`NOT_COLLECTED`]).
    #[serde(default)]
    sources: BTreeMap<RootSource, SourceState>,
    /// Kinds a source could not report on even though the rest of it was
    /// read (one unreadable repository's worktrees, say).
    #[serde(default)]
    partial: Vec<(RootSource, RootKind, String)>,
    #[serde(default)]
    entries: Vec<RootEntry>,
}

impl ReferenceRoots {
    /// An inventory in which nothing is known, so everything is protected.
    pub fn unknown() -> Self {
        Self::default()
    }

    /// Record a source that was read in full, with the references it holds.
    /// A source already marked unknown stays unknown: a later, luckier read
    /// does not erase an earlier failure within one snapshot.
    pub fn record_complete(&mut self, source: RootSource, entries: Vec<RootEntry>) {
        self.entries
            .extend(entries.into_iter().filter(|e| e.source == source));
        self.sources.entry(source).or_insert(SourceState::Complete);
    }

    /// Record a source that could not be read. Any references it did yield
    /// are kept (they still protect), and everything it covers is unknown.
    pub fn record_unknown(
        &mut self,
        source: RootSource,
        reason: impl Into<String>,
        entries: Vec<RootEntry>,
    ) {
        self.entries
            .extend(entries.into_iter().filter(|e| e.source == source));
        self.sources.insert(
            source,
            SourceState::Unknown {
                reason: reason.into(),
            },
        );
    }

    /// Record that `source` could not report on `kind` only.
    pub fn record_unknown_kind(
        &mut self,
        source: RootSource,
        kind: RootKind,
        reason: impl Into<String>,
    ) {
        self.partial.push((source, kind, reason.into()));
    }

    pub fn source_state(&self, source: RootSource) -> SourceState {
        self.sources
            .get(&source)
            .cloned()
            .unwrap_or_else(|| SourceState::Unknown {
                reason: NOT_COLLECTED.into(),
            })
    }

    pub fn entries(&self) -> &[RootEntry] {
        &self.entries
    }

    /// Sources that are not complete, with why.
    pub fn unknown_sources(&self) -> Vec<(RootSource, String)> {
        RootSource::ALL
            .into_iter()
            .filter_map(|source| match self.source_state(source) {
                SourceState::Complete => None,
                SourceState::Unknown { reason } => Some((source, reason)),
            })
            .collect()
    }

    /// Does anything refer to the object of `kind` named by any of `keys`?
    ///
    /// A positive reference wins. Otherwise the first covering source that
    /// is not complete makes the answer unknown. Only when every covering
    /// source is complete is the object unreferenced. An object with no keys
    /// cannot be matched against anything and is unknown.
    pub fn reference<'a>(
        &self,
        kind: RootKind,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Reference {
        let keys: BTreeSet<&str> = keys.into_iter().filter(|k| !k.is_empty()).collect();
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.kind == kind && keys.iter().any(|k| e.covers(k)))
        {
            return Reference::Referenced {
                source: entry.source,
                owner: entry.owner.clone(),
            };
        }
        let mut checked = Vec::new();
        for source in RootSource::ALL.into_iter().filter(|s| s.covers(kind)) {
            if let SourceState::Unknown { reason } = self.source_state(source) {
                return Reference::Unknown { source, reason };
            }
            if let Some((_, _, reason)) = self
                .partial
                .iter()
                .find(|(s, k, _)| *s == source && *k == kind)
            {
                return Reference::Unknown {
                    source,
                    reason: reason.clone(),
                };
            }
            checked.push(source);
        }
        if keys.is_empty() {
            return Reference::Unknown {
                source: checked.first().copied().unwrap_or(RootSource::Projects),
                reason: "the object has no stable identity to match".into(),
            };
        }
        Reference::Unreferenced { checked }
    }

    /// Give every root of `kind` that names `key` the further spellings in
    /// `aliases`. A store that knows which digest or image id a tag resolves
    /// to calls this before classifying, so another tag of the same content
    /// is recognized as live.
    pub fn add_aliases<'a>(
        &mut self,
        kind: RootKind,
        key: &str,
        aliases: impl IntoIterator<Item = &'a str> + Clone,
    ) {
        for entry in self
            .entries
            .iter_mut()
            .filter(|e| e.kind == kind && e.covers(key))
        {
            entry.keys.extend(
                aliases
                    .clone()
                    .into_iter()
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned),
            );
        }
    }

    /// All keys of `kind` that some owner refers to. For reachability
    /// computations (layers from retained registrations); completeness must
    /// still be checked with [`Self::reference`].
    pub fn keys_of(&self, kind: RootKind) -> BTreeSet<&str> {
        self.entries
            .iter()
            .filter(|e| e.kind == kind)
            .flat_map(|e| e.keys.iter().map(String::as_str))
            .collect()
    }
}

/// One image that must survive in a Docker or Apple store although nothing
/// in that store refers to it: a required source of the enabled builtin
/// builder (`source_freshness` rebuilds when it is missing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedImage {
    pub store: StoreKind,
    /// Tag, image id and digest; any match protects.
    pub keys: BTreeSet<String>,
    /// The project, workflow, worktree or squad task that needs it.
    pub owner: String,
}

/// The retained-image root set handed to runtime inventories.
///
/// Like [`ReferenceRoots`], it fails closed: a store whose required sources
/// could not be determined is protected as a whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedImages {
    #[serde(default)]
    images: Vec<ProtectedImage>,
    /// Stores in which every image is retained, with why.
    #[serde(default)]
    whole_stores: Vec<(StoreKind, String)>,
}

impl ProtectedImages {
    /// Nothing is protected: the builder is disabled or uses neither store.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn protect(
        &mut self,
        store: StoreKind,
        keys: impl IntoIterator<Item = impl Into<String>>,
        owner: impl Into<String>,
    ) {
        self.images.push(ProtectedImage {
            store,
            keys: keys
                .into_iter()
                .map(Into::into)
                .filter(|k: &String| !k.is_empty())
                .collect(),
            owner: owner.into(),
        });
    }

    /// The required sources in `store` are not known; keep every image in it.
    pub fn protect_store(&mut self, store: StoreKind, reason: impl Into<String>) {
        self.whole_stores.push((store, reason.into()));
    }

    pub fn images(&self) -> &[ProtectedImage] {
        &self.images
    }

    /// Why the image named by `keys` in `store` must be kept, if it must.
    pub fn retention<'a>(
        &self,
        store: StoreKind,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Option<Retention> {
        let keys: BTreeSet<&str> = keys.into_iter().collect();
        if let Some(image) = self
            .images
            .iter()
            .find(|i| i.store == store && i.keys.iter().any(|k| keys.contains(k.as_str())))
        {
            return Some(Retention::enabled_builder_source(&image.owner));
        }
        self.whole_stores
            .iter()
            .find(|(s, _)| *s == store)
            .map(|(_, reason)| {
                Retention::new(
                    RetainKind::UnknownReference,
                    format!("enabled builder sources could not be determined: {reason}"),
                )
            })
    }
}
