//! Versioned timing wire types (WI 0097 design 1.2, 8): the schema-3 event
//! envelope, its identities, bindings, cohort context and the fixed event
//! catalogue of requirement set `release-current-v4`.
//!
//! JSON uses snake_case keys and kebab-case enum values. Unknown enum
//! strings fail to parse (a malformed value never silently becomes a
//! default); optional identity fields are omitted while unknown, never
//! filled with invented zero IDs or digests.

use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;

pub const EVENT_SCHEMA: u32 = 3;
pub const REPORT_SCHEMA: u32 = 2;
pub const REQUIREMENT_SET: &str = "release-current-v4";
pub const CLOCK_SKEW_TOLERANCE_MS: u64 = 5_000;
/// The GitHub API reports whole seconds.
pub const API_RESOLUTION_MS: u64 = 1_000;
/// `< 60 min` is the per-release objective; exactly 60 minutes misses it.
pub const HOUR_MS: u64 = 3_600_000;
/// The p95 objective (50 minutes, inclusive).
pub const P95_TARGET_MS: u64 = 3_000_000;
/// The normal-path target for one release (45 minutes, inclusive). A single
/// sample against it is a per-release miss/pass, never a percentile.
pub const NORMAL_PATH_TARGET_MS: u64 = 2_700_000;
/// Below this many qualified samples no percentile is published.
pub const MIN_PERCENTILE_SAMPLES: usize = 10;
/// The aggregate rollup needs this many strict-cold samples.
pub const MIN_COLD_SAMPLES: usize = 3;

pub type EventId = String;
pub type SpanId = String;
pub type Data = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Edge {
    Begin,
    End,
    Instant,
    Reuse,
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    ControllerMonotonic,
    ControllerUtc,
    GithubApiReported,
    HostReported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Measurement {
    Measured,
    SourceObserved,
    Estimated,
    Modelled,
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Blocked,
    Interrupted,
    Superseded,
    Running,
    Reused,
    NotApplicable,
    Unknown,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum CohortKind {
    Production,
    RehearsalRepo,
    Prepublication,
    FaultWorld,
    HistoricalPreGate,
    #[default]
    Unknown,
}

impl CohortKind {
    /// Only these kinds can ever enter a publication latency distribution.
    pub fn publication(self) -> bool {
        matches!(self, CohortKind::Production | CohortKind::RehearsalRepo)
    }
}

// Read-only compatibility type for schema-2 contexts.
pub use super::legacy::SbxSelection;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum Condition {
    Cold,
    Warm,
    Mixed,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Complete,
    Incomplete,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Acceptance {
    Pass,
    Miss,
    Unmeasured,
}

/// Identity of the work an event describes. `Default` means no identity is
/// known, never an invented zero ID or digest.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Binding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_asset_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kit_archive_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kit_metadata_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
}

macro_rules! binding_fields {
    ($m:ident) => {
        $m!(
            repository,
            repository_id,
            version,
            operation,
            generation,
            commit,
            tree,
            plan_sha256,
            policy_sha256,
            manifest_sha256,
            controller_sha256,
            workflow,
            workflow_sha256,
            run_id,
            run_attempt,
            job_id,
            job_role,
            step_number,
            artifact_id,
            release_id,
            release_asset_id,
            asset,
            asset_sha256,
            kit_id,
            kit_archive_sha256,
            kit_metadata_sha256,
            check_id,
            check_attempt,
            host_id,
            runner_id,
            seal_sha256,
            receipt_sha256
        )
    };
}

impl Binding {
    /// Merge `other` into `self`. Fields known on both sides must agree;
    /// the names of disagreeing fields are returned and `self` keeps its
    /// value (beginning and end merge only after immutable fields agree).
    pub fn merge(&mut self, other: &Binding) -> Vec<&'static str> {
        let mut conflicts = Vec::new();
        macro_rules! merge {
            ($($f:ident),*) => {$(
                match (&self.$f, &other.$f) {
                    (Some(a), Some(b)) if a != b => conflicts.push(stringify!($f)),
                    (None, Some(b)) => self.$f = Some(b.clone()),
                    _ => {}
                }
            )*};
        }
        binding_fields!(merge);
        conflicts
    }

    /// Every field `expected` knows is equal here (unknown here is a miss).
    pub fn satisfies(&self, expected: &Binding) -> Vec<&'static str> {
        let mut misses = Vec::new();
        macro_rules! check {
            ($($f:ident),*) => {$(
                if let Some(want) = &expected.$f {
                    if self.$f.as_ref() != Some(want) {
                        misses.push(stringify!($f));
                    }
                }
            )*};
        }
        binding_fields!(check);
        misses
    }

    pub fn asset(asset: &str) -> Binding {
        Binding {
            asset: Some(asset.into()),
            ..Default::default()
        }
    }

    pub fn check(check_id: &str) -> Binding {
        Binding {
            check_id: Some(check_id.into()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CohortKey {
    pub kind: CohortKind,
    /// Present only on historical schema-2 contexts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<SbxSelection>,
    pub condition: Condition,
    pub requirement_set: String,
    pub environment_id: String,
}

impl Default for CohortKey {
    fn default() -> Self {
        CohortKey {
            kind: CohortKind::Unknown,
            selection: None,
            condition: Condition::Unknown,
            requirement_set: REQUIREMENT_SET.into(),
            environment_id: "unknown".into(),
        }
    }
}

impl CohortKey {
    pub fn id(&self) -> String {
        let s = |v: &dyn erased::Kebab| v.kebab();
        let historical = self
            .selection
            .map(|selection| format!("{}/", s(&selection)))
            .unwrap_or_default();
        format!(
            "{}/{}{}/{}/{}",
            s(&self.kind),
            historical,
            s(&self.condition),
            self.requirement_set,
            self.environment_id
        )
    }
}

/// kebab-case display of the wire enums (their serde names).
pub(crate) mod erased {
    pub trait Kebab {
        fn kebab(&self) -> String;
    }
    impl<T: serde::Serialize> Kebab for T {
        fn kebab(&self) -> String {
            match serde_json::to_value(self) {
                Ok(serde_json::Value::String(s)) => s,
                Ok(other) => other.to_string(),
                Err(_) => "?".into(),
            }
        }
    }
}
pub use erased::Kebab;

/// When an event occurred, in which clock, and how it is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monotonic_ns: Option<u64>,
    pub clock_id: String,
    pub source: Source,
    pub measurement: Measurement,
    pub precision_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
}

impl Stamp {
    /// A GitHub API-reported timestamp (whole seconds).
    pub fn api(at: Option<DateTime<Utc>>, source_ref: Option<String>) -> Stamp {
        Stamp {
            at,
            monotonic_ns: None,
            clock_id: "github-api".into(),
            source: Source::GithubApiReported,
            measurement: Measurement::SourceObserved,
            precision_ms: API_RESOLUTION_MS,
            uncertainty_ms: None,
            source_ref,
        }
    }
}

/// What a caller records. `stamp: None` asks the recorder to stamp the
/// controller observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventInput {
    pub phase: String,
    pub event: String,
    pub edge: Edge,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<SpanId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<SpanId>,
    #[serde(default)]
    pub stamp: Option<Stamp>,
    #[serde(default)]
    pub binding: Binding,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub predecessors: Vec<EventId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub data: Data,
}

impl EventInput {
    pub fn instant(phase: &str, event: &str) -> Self {
        EventInput {
            phase: phase.into(),
            event: event.into(),
            edge: Edge::Instant,
            span_id: None,
            parent_span_id: None,
            stamp: None,
            binding: Binding::default(),
            predecessors: Vec::new(),
            lane: None,
            outcome: None,
            reason_code: None,
            data: Data::new(),
        }
    }

    pub fn interval(phase: &str, event: &str, binding: Binding) -> Self {
        EventInput {
            edge: Edge::Begin,
            binding,
            ..EventInput::instant(phase, event)
        }
    }

    /// A retained operation: `reused_from_*` data must name the original.
    pub fn reuse(phase: &str, event: &str, binding: Binding) -> Self {
        EventInput {
            edge: Edge::Reuse,
            binding,
            outcome: Some(Outcome::Reused),
            ..EventInput::instant(phase, event)
        }
    }

    pub fn with_data(mut self, data: Data) -> Self {
        self.data.extend(data);
        self
    }

    pub fn with_binding(mut self, binding: Binding) -> Self {
        self.binding = binding;
        self
    }

    pub fn with_outcome(mut self, outcome: Outcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    pub fn with_reason(mut self, code: &str) -> Self {
        self.reason_code = Some(code.into());
        self
    }

    pub fn with_stamp(mut self, stamp: Stamp) -> Self {
        self.stamp = Some(stamp);
        self
    }

    pub fn with_lane(mut self, lane: &str) -> Self {
        self.lane = Some(lane.into());
        self
    }

    pub fn with_parent(mut self, parent: Option<&str>) -> Self {
        self.parent_span_id = parent.map(str::to_string);
        self
    }

    pub fn with_predecessors(mut self, ids: Vec<EventId>) -> Self {
        self.predecessors = ids;
        self
    }

    /// Insert one `data` key (convenience for call sites).
    pub fn datum(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.data.insert(key.into(), value.into());
        self
    }
}

/// One persisted schema-3 line (schema-2 is read only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema: u32,
    pub event_id: EventId,
    pub sequence: u64,
    /// Empty until the invocation is attached to a lineage (`invocation.attached`).
    pub sample_id: String,
    /// Empty until the invocation is attached to an attempt.
    pub attempt_id: String,
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_attempt_id: Option<String>,
    pub context: CohortKey,
    pub observed_at: DateTime<Utc>,
    pub observed_monotonic_ns: u64,
    #[serde(flatten)]
    pub input: EventInput,
}

impl Event {
    pub fn at(&self) -> Option<DateTime<Utc>> {
        self.input.stamp.as_ref().and_then(|s| s.at)
    }
    pub fn name(&self) -> &str {
        &self.input.event
    }
    pub fn data_str(&self, key: &str) -> Option<&str> {
        self.input.data.get(key).and_then(Value::as_str)
    }
    pub fn data_u64(&self, key: &str) -> Option<u64> {
        self.input.data.get(key).and_then(Value::as_u64)
    }
}

/// The identities a recorder stamps on every line it writes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Identity {
    pub sample_id: String,
    pub attempt_id: String,
    pub invocation_id: String,
    #[serde(default)]
    pub supersedes_attempt_id: Option<String>,
    pub context: CohortKey,
    #[serde(default)]
    pub binding: Binding,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_ids: Vec<EventId>,
}

impl Diagnostic {
    pub fn new(code: &str, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            code: code.into(),
            message: message.into(),
            path: None,
            line: None,
            event_ids: Vec::new(),
        }
    }
    pub fn at(mut self, path: &std::path::Path, line: Option<u64>) -> Diagnostic {
        self.path = Some(path.to_path_buf());
        self.line = line;
        self
    }
    pub fn events(mut self, ids: impl IntoIterator<Item = EventId>) -> Diagnostic {
        self.event_ids.extend(ids);
        self
    }
}

/// Stable reason codes (design 3.1).
pub mod reason {
    pub const MIXED_REQUIREMENTS: &str = "mixed-historical-requirements";
    pub const DECISION_MISSING: &str = "decision-missing";
    pub const DECISION_CHANGED: &str = "decision-changed";
    pub const DECISION_AFTER_ADMISSION: &str = "decision-after-admission";
    pub const LEGACY_LEDGER: &str = "legacy-ledger";
    pub const HISTORICAL_PRE_GATE: &str = "historical-pre-gate";
    pub const UNKNOWN_SCHEMA: &str = "unknown-schema";
    pub const UNKNOWN_REQUIRED_EVENT: &str = "unknown-required-event";
    pub const SOURCE_TIME_MISSING: &str = "source-time-missing";
    pub const REQUIRED_EVENT_MISSING: &str = "required-event-missing";
    pub const REQUIRED_BINDING_MISSING: &str = "required-binding-missing";
    pub const SPAN_UNCLOSED: &str = "span-unclosed";
    pub const SPAN_CONFLICT: &str = "span-conflict";
    pub const CLOCK_SKEW: &str = "clock-skew";
    pub const CLOCK_DISCONTINUITY: &str = "clock-discontinuity";
    pub const DEPENDENCY_ORDER: &str = "dependency-order";
    pub const HOST_CAPACITY: &str = "host-capacity";
    pub const HOST_IDENTITY_CHANGED: &str = "host-identity-changed";
    pub const RETRY_HISTORY_MISSING: &str = "retry-history-missing";
    pub const INTERRUPTED_OPEN_INVOCATION: &str = "interrupted-open-invocation";
    pub const SUPERSEDED_ATTEMPT: &str = "superseded-attempt";
    pub const LEDGER_WRITE_FAILED: &str = "ledger-write-failed";
    pub const LEDGER_TRUNCATED: &str = "ledger-truncated";
    pub const LEDGER_HISTORY_LOST: &str = "ledger-history-lost";
    pub const SOURCE_EVIDENCE_MISSING: &str = "source-evidence-missing";
    pub const CONTEXT_UNKNOWN: &str = "context-unknown";
    pub const RECEIPT_MISSING: &str = "receipt-missing";
    pub const NOT_PUBLICATION_COHORT: &str = "not-publication-cohort";
    pub const INSUFFICIENT_SAMPLES: &str = "insufficient-samples";
    pub const INSUFFICIENT_COLD_SAMPLES: &str = "insufficient-cold-samples";
    /// Informational: a sub-resolution inversion was clamped, raw values kept.
    pub const NORMALIZED_WITHIN_RESOLUTION: &str = "normalized-within-resolution";

    /// Codes that make a breakdown invalid rather than merely incomplete.
    pub const INVALIDATING: &[&str] = &[
        SPAN_CONFLICT,
        CLOCK_SKEW,
        CLOCK_DISCONTINUITY,
        DEPENDENCY_ORDER,
        HOST_CAPACITY,
        DECISION_CHANGED,
        DECISION_AFTER_ADMISSION,
    ];
}

/// How an event name may appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Instant,
    Interval,
}

/// The reduced `release-current-v4` catalogue. Pair intervals by span ID.
pub const CATALOGUE: &[(&str, Shape)] = &[
    // lifecycle
    ("decision", Shape::Instant),
    ("preparation", Shape::Interval),
    ("preflight.check", Shape::Interval),
    ("sample.context", Shape::Instant),
    ("invocation", Shape::Interval),
    ("invocation.attached", Shape::Instant),
    ("invocation.interrupted", Shape::Instant),
    ("attempt.opened", Shape::Instant),
    ("attempt.pinned", Shape::Instant),
    ("admission", Shape::Interval),
    ("phase", Shape::Interval),
    ("attempt.stop", Shape::Instant),
    ("attempt.resumed", Shape::Instant),
    ("resume.recheck", Shape::Interval),
    ("attempt.superseded", Shape::Instant),
    ("retry.wait", Shape::Interval),
    ("controller.wait", Shape::Interval),
    ("prepublication.complete", Shape::Instant),
    ("receipt.created", Shape::Instant),
    ("ledger.checkpoint", Shape::Instant),
    ("ledger.history-lost", Shape::Instant),
    ("ledger.repaired", Shape::Instant),
    ("legacy.compat", Shape::Instant),
    ("recorder.diagnostic", Shape::Instant),
    ("trace.imported", Shape::Instant),
    ("trace.rejected", Shape::Instant),
    // hosted
    ("hosted.dispatch", Shape::Interval),
    ("hosted.run.attached", Shape::Instant),
    ("hosted.run", Shape::Interval),
    ("hosted.job.queued", Shape::Instant),
    ("hosted.job", Shape::Interval),
    ("hosted.job.dependency-wait", Shape::Interval),
    ("hosted.job.queue", Shape::Interval),
    ("hosted.job.unacquired", Shape::Instant),
    ("hosted.job.acquisition-wait", Shape::Interval),
    ("hosted.step", Shape::Interval),
    ("hosted.operation", Shape::Interval),
    ("hosted.retry", Shape::Instant),
    ("artifact.download", Shape::Interval),
    ("artifact.hash", Shape::Interval),
    ("artifact.authenticate", Shape::Interval),
    ("artifact.unpack", Shape::Interval),
    ("artifact.record-verify", Shape::Interval),
    ("artifact.available", Shape::Instant),
    ("asset.inputs-released", Shape::Instant),
    // default agent images: reported on their own line, never required
    ("images.run", Shape::Interval),
    ("images.tag-check", Shape::Interval),
    ("images.tag", Shape::Interval),
    ("images.verify", Shape::Interval),
    ("images.left-out", Shape::Instant),
    // real hosts
    ("check.inputs-ready", Shape::Instant),
    ("check.dependency-wait", Shape::Interval),
    ("check.slot-wait", Shape::Interval),
    ("check", Shape::Interval),
    ("check.transfer", Shape::Interval),
    ("check.start", Shape::Instant),
    ("check.ready", Shape::Interval),
    ("check.run", Shape::Interval),
    ("check.cleanup", Shape::Interval),
    ("check.result", Shape::Interval),
    ("check.slot-released", Shape::Instant),
    ("check.reuse", Shape::Instant),
    // seal, confirmation, publication
    ("seal.policy", Shape::Interval),
    ("seal.reauthenticate", Shape::Interval),
    ("seal.generate", Shape::Interval),
    ("seal.hash", Shape::Interval),
    ("seal.draft-api", Shape::Interval),
    ("seal.reconcile-file", Shape::Interval),
    ("seal.upload", Shape::Interval),
    ("seal.readback", Shape::Interval),
    ("seal.freeze", Shape::Interval),
    ("confirm.prompt", Shape::Interval),
    ("publish.land", Shape::Interval),
    ("publish.tag", Shape::Interval),
    ("publish.promote", Shape::Interval),
    ("verify.public-download", Shape::Interval),
    ("verify.hash", Shape::Interval),
    ("verify.checksums", Shape::Interval),
    ("verify.attestation", Shape::Interval),
    ("verify.identity", Shape::Interval),
    ("verify.receipt-write", Shape::Interval),
];

pub fn shape(event: &str) -> Option<Shape> {
    CATALOGUE
        .iter()
        .find(|(name, _)| *name == event)
        .map(|(_, s)| *s)
}

/// Mandatory hosted step roles per asset (design 2.2), `data.role`.
pub const PRODUCE_ROLES: &[&str] = &[
    "produce.build-sign",
    "produce.asset-attest",
    "produce.asset-checkpoint",
];
pub const VALIDATE_ROLES: &[&str] = &[
    "validate.download",
    "validate.authenticate",
    "validate.exact-asset",
    "validate.record",
    "validate.checkpoint",
    "validate.raw-evidence",
];
pub const PRIMARY_KIT_ROLES: &[&str] = &[
    "kit.primary.build",
    "kit.primary.attest",
    "kit.primary.checkpoint",
];
pub const ADDITIONAL_KIT_ROLES: &[&str] = &[
    "kit.additional.lookup",
    "kit.additional.build",
    "kit.additional.attest",
    "kit.additional.checkpoint",
];

/// Phases whose begin/end the driver records (design 2.1), in order.
/// `preflight` of a new attempt is the `admission` interval.
pub const DRIVER_PHASES: &[&str] = &[
    "pin", "push", "dispatch", "collect", "native", "seal", "confirm", "land", "tag", "publish",
    "verify",
];
/// Phases a prepublication rehearsal (REHEARSE=1) never runs.
pub const PUBLICATION_PHASES: &[&str] = &["confirm", "land", "tag", "publish", "verify"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_enums_are_kebab_case_and_unknown_values_are_rejected() {
        assert_eq!(
            serde_json::to_value(Source::GithubApiReported).unwrap(),
            "github-api-reported"
        );
        assert_eq!(CohortKind::RehearsalRepo.kebab(), "rehearsal-repo");
        assert_eq!(Edge::NotApplicable.kebab(), "not-applicable");
        assert!(serde_json::from_value::<Outcome>("great".into()).is_err());
    }

    #[test]
    fn event_flattens_input_and_keeps_identity_out_of_data() {
        let e = Event {
            schema: EVENT_SCHEMA,
            event_id: "i-0".into(),
            sequence: 0,
            sample_id: "s".into(),
            attempt_id: "a".into(),
            invocation_id: "i".into(),
            supersedes_attempt_id: None,
            context: CohortKey::default(),
            observed_at: "2026-11-28T10:00:00Z".parse().unwrap(),
            observed_monotonic_ns: 5,
            input: EventInput::instant("admission", "decision").datum("schema", 99),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["schema"], EVENT_SCHEMA);
        assert!(v["context"].get("selection").is_none());
        assert_eq!(v["data"]["schema"], 99);
        assert_eq!(v["event"], "decision");
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn binding_merge_reports_conflicts_and_fills_unknowns() {
        let mut a = Binding {
            run_id: Some(1),
            ..Default::default()
        };
        let b = Binding {
            run_id: Some(2),
            job_id: Some(7),
            ..Default::default()
        };
        assert_eq!(a.merge(&b), vec!["run_id"]);
        assert_eq!((a.run_id, a.job_id), (Some(1), Some(7)));
        assert_eq!(a.satisfies(&Binding::asset("x")), vec!["asset"]);
    }
}
