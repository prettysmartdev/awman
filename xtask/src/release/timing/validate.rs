//! Completeness and validity (design 3): attribution of events to decision
//! lineages, span pairing, clock/skew checks, lifecycle outcome, pinned
//! inventory and the required catalogue for the executed path, and the
//! independent verdict fields. A successful release can have an incomplete
//! measurement; a failed attempt never yields a finite success duration.

use super::ledger::Ledger;
use super::schema::*;
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The pinned required inventory of one attempt (`attempt.pinned`
/// `data.inventory`). Validation never infers it from the events present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedPath {
    pub requirement_set: String,
    pub assets: Vec<String>,
    /// asset -> required native IDs (each one kit)
    pub kits: BTreeMap<String, Vec<String>>,
    pub checks: Vec<String>,
    pub sealed_files: Vec<String>,
    pub selection: SbxSelection,
    /// asset -> its primary native kit (the plan's `assets[].native`).
    #[serde(default)]
    pub primary_kits: BTreeMap<String, String>,
    /// check -> physical host class (`local`, `ssh`).
    #[serde(default)]
    pub check_hosts: BTreeMap<String, String>,
    /// check -> asset whose bytes it runs.
    #[serde(default)]
    pub check_assets: BTreeMap<String, String>,
    /// check -> checks whose terminal result must be observed first.
    #[serde(default)]
    pub check_dependencies: BTreeMap<String, Vec<String>>,
}

pub fn expected_path(plan: &crate::release::plan::Plan, selection: SbxSelection) -> ExpectedPath {
    use crate::manifest::release_policy::DOCKER_NATIVE;
    let mut kits = BTreeMap::new();
    let mut primary_kits = BTreeMap::new();
    for a in &plan.assets {
        let ids: Vec<String> = plan
            .native
            .iter()
            .filter(|n| n.asset == a.asset)
            .map(|n| n.id.clone())
            .collect();
        if !ids.is_empty() {
            kits.insert(a.asset.clone(), ids);
        }
        if let Some(n) = &a.native {
            primary_kits.insert(a.asset.clone(), n.clone());
        }
    }
    let mut checks = Vec::new();
    let mut check_hosts = BTreeMap::new();
    let mut check_assets = BTreeMap::new();
    let mut check_dependencies = BTreeMap::new();
    for n in &plan.native {
        checks.push(n.id.clone());
        check_hosts.insert(n.id.clone(), n.host.clone());
        check_assets.insert(n.id.clone(), n.asset.clone());
    }
    for s in &plan.sbx_smoke {
        let selected = s.selection == "always"
            || (s.selection == "explicit-linux-host" && selection == SbxSelection::LinuxSelected);
        if !selected {
            continue;
        }
        checks.push(s.id.clone());
        check_hosts.insert(s.id.clone(), s.host.clone());
        check_assets.insert(s.id.clone(), s.asset.clone());
        if s.host == "ssh" {
            check_dependencies.insert(s.id.clone(), vec![DOCKER_NATIVE.to_string()]);
        }
    }
    let mut sealed_files: Vec<String> = plan.assets.iter().map(|a| a.asset.clone()).collect();
    sealed_files.push(plan.checksums.clone());
    sealed_files.push(plan.evidence.clone());
    ExpectedPath {
        requirement_set: REQUIREMENT_SET.into(),
        assets: plan.assets.iter().map(|a| a.asset.clone()).collect(),
        kits,
        checks,
        sealed_files,
        selection,
        primary_kits,
        check_hosts,
        check_assets,
        check_dependencies,
    }
}

/// The recognized `release-current-v2` policy minimum. A pinned inventory
/// that is shorter is never trusted.
fn policy_problems(e: &ExpectedPath) -> Vec<String> {
    use crate::manifest::release_policy::{
        APPLE_NATIVE, DOCKER_NATIVE, SBX_SMOKE_LINUX, SBX_SMOKE_MAC,
    };
    let mut out = Vec::new();
    if e.requirement_set != REQUIREMENT_SET {
        out.push(format!(
            "requirement set {} is not supported",
            e.requirement_set
        ));
        return out;
    }
    let mut required = vec![APPLE_NATIVE, DOCKER_NATIVE, SBX_SMOKE_MAC];
    match e.selection {
        SbxSelection::LinuxSelected => required.push(SBX_SMOKE_LINUX),
        SbxSelection::MacOnly => {}
        other => out.push(format!("SBX selection {} is not frozen", other.kebab())),
    }
    for id in required {
        if !e.checks.iter().any(|c| c == id) {
            out.push(format!("pinned inventory lacks {id}"));
        }
    }
    if e.selection == SbxSelection::MacOnly && e.checks.iter().any(|c| c == SBX_SMOKE_LINUX) {
        out.push("Linux SBX pinned without an explicit selection".into());
    }
    let kit_count: usize = e.kits.values().map(Vec::len).sum();
    let want_checks = 5 + usize::from(e.selection == SbxSelection::LinuxSelected);
    if e.assets.len() != 4 || kit_count != 4 || e.checks.len() != want_checks {
        out.push(format!(
            "pinned inventory has {} assets, {kit_count} kits, {} checks (want 4, 4, {want_checks})",
            e.assets.len(),
            e.checks.len()
        ));
    }
    if e.sealed_files.len() != e.assets.len() + 2 {
        out.push(format!(
            "pinned inventory seals {} files",
            e.sealed_files.len()
        ));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationOptions {
    /// Default 5000; a report cannot loosen it for acceptance.
    pub skew_tolerance_ms: u64,
}

impl Default for ValidationOptions {
    fn default() -> Self {
        ValidationOptions {
            skew_tolerance_ms: CLOCK_SKEW_TOLERANCE_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SampleOutcome {
    Verified,
    Prepublication,
    Failed,
    Blocked,
    Interrupted,
    Superseded,
    Running,
    /// Legacy pre-schema ledger: outcome not established by schema-2 events.
    Historical,
    /// Ended without an observed finish or stop (for example before the
    /// finish was instrumented). Never a success.
    Unknown,
}

impl SampleOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            SampleOutcome::Verified => "verified",
            SampleOutcome::Prepublication => "prepublication",
            SampleOutcome::Failed => "failed",
            SampleOutcome::Blocked => "blocked",
            SampleOutcome::Interrupted => "interrupted",
            SampleOutcome::Superseded => "superseded",
            SampleOutcome::Running => "running",
            SampleOutcome::Historical => "historical",
            SampleOutcome::Unknown => "unknown",
        }
    }
}

/// A paired begin/end (either may be missing).
#[derive(Debug, Clone, PartialEq)]
pub struct Interval {
    pub span_id: SpanId,
    pub phase: String,
    pub event: String,
    pub start: Option<DateTime<Utc>>,
    pub finish: Option<DateTime<Utc>>,
    pub begin_id: Option<EventId>,
    pub end_id: Option<EventId>,
    pub outcome: Option<Outcome>,
    pub binding: Binding,
    pub lane: Option<String>,
    pub parent: Option<SpanId>,
    pub data: Data,
    pub source: Source,
    pub measurement: Measurement,
    pub uncertainty_ms: u64,
    pub attempt_id: String,
    pub invocation_id: String,
    /// Same-clock monotonic duration, when both edges carry one. It is the
    /// operation cost; UTC endpoints only place the interval in the graph.
    pub monotonic_ms: Option<u64>,
}

impl Interval {
    pub fn closed(&self) -> bool {
        self.start.is_some() && self.finish.is_some()
    }
    pub fn duration_ms(&self) -> Option<u64> {
        let (a, b) = (self.start?, self.finish?);
        Some(
            self.monotonic_ms
                .unwrap_or_else(|| u64::try_from((b - a).num_milliseconds()).unwrap_or(0)),
        )
    }
    pub fn ok(&self) -> bool {
        matches!(
            self.outcome,
            Some(Outcome::Succeeded | Outcome::Reused | Outcome::NotApplicable)
        )
    }
    pub fn event_ids(&self) -> Vec<EventId> {
        self.begin_id
            .iter()
            .chain(self.end_id.iter())
            .cloned()
            .collect()
    }
    pub fn role(&self) -> Option<&str> {
        self.data.get("role").and_then(|v| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InvocationInfo {
    pub id: String,
    pub attempt_ids: Vec<String>,
    pub begin: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub begin_monotonic_ns: Option<u64>,
    pub end_monotonic_ns: Option<u64>,
    pub clock_id: Option<String>,
    pub outcome: Outcome,
    pub stop_code: Option<String>,
    /// Latest durable observation in this invocation.
    pub last_observed: DateTime<Utc>,
    pub last_observed_monotonic_ns: u64,
    pub first_observed: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stop {
    pub at: DateTime<Utc>,
    pub outcome: Outcome,
    pub code: Option<String>,
    pub event_id: EventId,
    pub recovery: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttemptInfo {
    pub id: String,
    pub supersedes: Option<String>,
    pub superseded_by: Option<String>,
    pub outcome: Outcome,
    pub invocations: Vec<String>,
    pub stops: Vec<Stop>,
    pub binding: Binding,
    pub context: CohortKey,
    pub first_observed: DateTime<Utc>,
    pub inventory: Option<ExpectedPath>,
}

/// One validated decision lineage (or one unattached refused invocation,
/// or one legacy ledger). The name means validation ran, not that it passed.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedSample {
    pub sample_id: String,
    pub events: Vec<Event>,
    pub intervals: Vec<Interval>,
    pub attempts: Vec<AttemptInfo>,
    pub invocations: Vec<InvocationInfo>,
    pub final_attempt: Option<String>,
    pub expected: Option<ExpectedPath>,
    pub cohort: CohortKey,
    pub outcome: SampleOutcome,
    pub breakdown: Verdict,
    pub endpoint_valid: bool,
    pub percentile_eligible: bool,
    pub reasons: Vec<Diagnostic>,
    pub decision: Option<DateTime<Utc>>,
    pub first_admission: Option<DateTime<Utc>>,
    /// The first `receipt.created` (or `prepublication.complete`).
    pub finish: Option<(DateTime<Utc>, EventId)>,
    pub legacy: bool,
    pub tolerance_ms: u64,
}

impl ValidatedSample {
    pub fn has_reason(&self, code: &str) -> bool {
        self.reasons.iter().any(|d| d.code == code)
    }
    pub(crate) fn final_events(&self) -> impl Iterator<Item = &Event> {
        let fin = self.final_attempt.clone();
        self.events
            .iter()
            .filter(move |e| fin.as_deref().is_none_or(|f| e.attempt_id == f))
    }
    pub(crate) fn final_intervals(&self) -> impl Iterator<Item = &Interval> {
        let fin = self.final_attempt.clone();
        self.intervals
            .iter()
            .filter(move |i| fin.as_deref().is_none_or(|f| i.attempt_id == f))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Validation {
    pub samples: Vec<ValidatedSample>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Informational or cohort-eligibility reasons that do not make the
/// breakdown itself incomplete.
const NON_BREAKDOWN: &[&str] = &[
    reason::CONTEXT_UNKNOWN,
    reason::NOT_PUBLICATION_COHORT,
    reason::NORMALIZED_WITHIN_RESOLUTION,
    reason::SUPERSEDED_ATTEMPT,
];

pub fn validate(ledger: &Ledger, options: &ValidationOptions) -> Validation {
    // Explicit attachment: an invocation's first identified line names its
    // lineage/attempt; earlier provisional lines inherit it.
    let mut attach: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    let mut ordered: Vec<&Event> = ledger.events.iter().collect();
    ordered.sort_by(|a, b| (&a.invocation_id, a.sequence).cmp(&(&b.invocation_id, b.sequence)));
    for e in &ordered {
        if !e.sample_id.is_empty() {
            attach
                .entry(e.invocation_id.as_str())
                .or_insert((e.sample_id.as_str(), e.attempt_id.as_str()));
        }
    }
    let mut groups: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for e in ordered {
        let mut e = e.clone();
        let key = if e.sample_id.is_empty() {
            match attach.get(e.invocation_id.as_str()) {
                Some((s, a)) => {
                    e.sample_id = s.to_string();
                    e.attempt_id = a.to_string();
                    s.to_string()
                }
                None => format!("unattached:{}", e.invocation_id),
            }
        } else {
            e.sample_id.clone()
        };
        groups.entry(key).or_default().push(e);
    }
    let mut samples: Vec<ValidatedSample> = groups
        .into_iter()
        .map(|(id, events)| validate_sample(id, events, ledger, options))
        .collect();
    // Legacy ledgers: one historical/incomplete sample per file.
    let mut legacy: BTreeMap<&std::path::Path, Vec<&super::ledger::LegacyLine>> = BTreeMap::new();
    for l in &ledger.legacy {
        legacy.entry(l.path.as_path()).or_default().push(l);
    }
    for (path, lines) in legacy {
        samples.push(legacy_sample(path, &lines, options));
    }
    Validation {
        samples,
        diagnostics: ledger.diagnostics.clone(),
    }
}

fn legacy_sample(
    path: &std::path::Path,
    lines: &[&super::ledger::LegacyLine],
    options: &ValidationOptions,
) -> ValidatedSample {
    let mut events = Vec::new();
    for l in lines {
        let at = l.value["at"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        let s = |k: &str| l.value[k].as_str().unwrap_or_default().to_string();
        let mut input = EventInput::instant(&s("phase"), "legacy.compat")
            .datum("phase", s("phase"))
            .datum("event", s("event"))
            .datum("detail", s("detail"));
        input.stamp = Some(Stamp {
            at,
            monotonic_ns: None,
            clock_id: "legacy".into(),
            source: Source::ControllerUtc,
            measurement: Measurement::Legacy,
            precision_ms: 1_000,
            uncertainty_ms: None,
            source_ref: Some(format!("{}:{}", path.display(), l.line)),
        });
        events.push(Event {
            schema: 0,
            event_id: format!("legacy:{}:{}", path.display(), l.line),
            sequence: l.line,
            sample_id: format!("legacy:{}", path.display()),
            attempt_id: String::new(),
            invocation_id: String::new(),
            supersedes_attempt_id: None,
            context: CohortKey::default(),
            observed_at: at.unwrap_or_default(),
            observed_monotonic_ns: 0,
            input,
        });
    }
    ValidatedSample {
        sample_id: format!("legacy:{}", path.display()),
        events,
        intervals: Vec::new(),
        attempts: Vec::new(),
        invocations: Vec::new(),
        final_attempt: None,
        expected: None,
        cohort: CohortKey {
            kind: CohortKind::Unknown,
            ..Default::default()
        },
        outcome: SampleOutcome::Historical,
        breakdown: Verdict::Incomplete,
        endpoint_valid: false,
        percentile_eligible: false,
        reasons: vec![Diagnostic::new(
            reason::LEGACY_LEDGER,
            "pre-schema timing ledger: historical reference only, never a current-path sample",
        )
        .at(path, None)],
        decision: None,
        first_admission: None,
        finish: None,
        legacy: true,
        tolerance_ms: options.skew_tolerance_ms,
    }
}

struct Reasons(Vec<Diagnostic>);
impl Reasons {
    fn add(&mut self, code: &str, message: impl Into<String>, ids: Vec<EventId>) {
        self.0.push(Diagnostic::new(code, message).events(ids));
    }
}

fn validate_sample(
    sample_id: String,
    mut events: Vec<Event>,
    ledger: &Ledger,
    options: &ValidationOptions,
) -> ValidatedSample {
    let tol = options.skew_tolerance_ms;
    let mut r = Reasons(Vec::new());
    events.sort_by(|a, b| {
        (a.observed_at, &a.invocation_id, a.sequence).cmp(&(
            b.observed_at,
            &b.invocation_id,
            b.sequence,
        ))
    });

    // ── ledger integrity ───────────────────────────────────────────────
    let mut seqs: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for e in &events {
        seqs.entry(e.invocation_id.as_str())
            .or_default()
            .push(e.sequence);
    }
    for (inv, mut s) in seqs {
        s.sort_unstable();
        let dup = s.windows(2).any(|w| w[0] == w[1]);
        if dup {
            r.add(
                reason::SPAN_CONFLICT,
                format!("invocation {inv} reuses a sequence number"),
                vec![],
            );
        }
        s.dedup();
        if s.iter().enumerate().any(|(i, v)| *v != i as u64) {
            r.add(
                reason::LEDGER_TRUNCATED,
                format!("invocation {inv} has a sequence gap (lost or unloaded lines)"),
                vec![],
            );
        }
        if let Some(n) = ledger.lossy_invocations.get(inv) {
            r.add(
                reason::LEDGER_WRITE_FAILED,
                format!("invocation {inv} latched {n} lost write(s)"),
                vec![],
            );
        }
    }
    let mut files = BTreeSet::new();
    for e in &events {
        if ledger.conflicts.contains(&e.event_id) {
            r.add(
                reason::SPAN_CONFLICT,
                "conflicting duplicate event",
                vec![e.event_id.clone()],
            );
        }
        for (f, _) in ledger.origins.get(&e.event_id).into_iter().flatten() {
            files.insert(f.clone());
        }
    }
    for f in &files {
        if let Some(codes) = ledger.damaged_files.get(f) {
            let codes: BTreeSet<_> = codes.iter().collect();
            for c in codes {
                r.0.push(Diagnostic::new(c, "ledger file is damaged").at(f, None));
            }
        }
        if ledger.legacy_files.contains(f) {
            r.0.push(
                Diagnostic::new(reason::LEGACY_LEDGER, "ledger mixes pre-schema lines").at(f, None),
            );
        }
    }

    // ── per-event checks ───────────────────────────────────────────────
    for e in &events {
        let id = || vec![e.event_id.clone()];
        match shape(e.name()) {
            None => r.add(
                reason::UNKNOWN_REQUIRED_EVENT,
                format!("event `{}` is not in catalogue {REQUIREMENT_SET}", e.name()),
                id(),
            ),
            Some(Shape::Instant) if matches!(e.input.edge, Edge::Begin | Edge::End) => r.add(
                reason::SPAN_CONFLICT,
                format!("instant `{}` recorded as an interval edge", e.name()),
                id(),
            ),
            Some(Shape::Interval) if e.input.edge == Edge::Instant => r.add(
                reason::SPAN_CONFLICT,
                format!("interval `{}` recorded as an instant", e.name()),
                id(),
            ),
            _ => {}
        }
        match &e.input.stamp {
            None => r.add(
                reason::SOURCE_TIME_MISSING,
                format!("{} has no stamp", e.name()),
                id(),
            ),
            Some(s) if s.at.is_none() && !matches!(e.input.edge, Edge::NotApplicable) => r.add(
                reason::SOURCE_TIME_MISSING,
                format!("{} has no source time", e.name()),
                id(),
            ),
            Some(s) => {
                if let Some(at) = s.at {
                    let slack = tol + s.uncertainty_ms.unwrap_or(0) + s.precision_ms;
                    let ahead = (at - e.observed_at).num_milliseconds();
                    if ahead > slack as i64 {
                        r.add(
                            reason::CLOCK_SKEW,
                            format!("{} occurred {ahead} ms after it was observed", e.name()),
                            id(),
                        );
                    }
                }
            }
        }
        for key in ["clock_offset_ms"] {
            if let Some(off) = e.input.data.get(key).and_then(|v| v.as_i64()) {
                if off.unsigned_abs() > tol {
                    r.add(
                        reason::CLOCK_SKEW,
                        format!("observed clock offset {off} ms"),
                        id(),
                    );
                }
            }
        }
        if let Some(code) = &e.input.reason_code {
            if matches!(
                e.name(),
                "recorder.diagnostic" | "ledger.repaired" | "ledger.history-lost"
            ) {
                r.add(
                    code,
                    format!("{}: {}", e.name(), e.data_str("reason").unwrap_or("")),
                    id(),
                );
            }
        }
        match e.name() {
            "trace.rejected" => r.add(
                reason::SPAN_CONFLICT,
                format!(
                    "source trace rejected: {}",
                    e.data_str("reason").unwrap_or("")
                ),
                id(),
            ),
            "trace.imported"
                if e.input.data.get("complete") != Some(&true.into())
                    || e.data_u64("loss_count").unwrap_or(0) > 0 =>
            {
                r.add(
                    reason::SOURCE_EVIDENCE_MISSING,
                    "imported source trace is incomplete",
                    id(),
                )
            }
            _ => {}
        }
    }

    // ── interval pairing ───────────────────────────────────────────────
    let mut intervals: BTreeMap<SpanId, Interval> = BTreeMap::new();
    for e in events
        .iter()
        .filter(|e| matches!(e.input.edge, Edge::Begin | Edge::End))
    {
        let Some(span) = e.input.span_id.clone() else {
            r.add(
                reason::SPAN_CONFLICT,
                format!("{} edge without a span ID", e.name()),
                vec![e.event_id.clone()],
            );
            continue;
        };
        let stamp = e.input.stamp.clone();
        let iv = intervals.entry(span.clone()).or_insert_with(|| Interval {
            span_id: span.clone(),
            phase: e.input.phase.clone(),
            event: e.input.event.clone(),
            start: None,
            finish: None,
            begin_id: None,
            end_id: None,
            outcome: None,
            binding: Binding::default(),
            lane: e.input.lane.clone(),
            parent: e.input.parent_span_id.clone(),
            data: Data::new(),
            source: stamp
                .as_ref()
                .map(|s| s.source)
                .unwrap_or(Source::ControllerUtc),
            measurement: Measurement::Measured,
            uncertainty_ms: 0,
            attempt_id: e.attempt_id.clone(),
            invocation_id: e.invocation_id.clone(),
            monotonic_ms: None,
        });
        if iv.event != e.input.event || iv.phase != e.input.phase {
            r.add(
                reason::SPAN_CONFLICT,
                format!("span {span} names two operations"),
                vec![e.event_id.clone()],
            );
        }
        let conflicts = iv.binding.merge(&e.input.binding);
        if !conflicts.is_empty() {
            r.add(
                reason::SPAN_CONFLICT,
                format!("span {span} begin/end disagree on {}", conflicts.join(",")),
                vec![e.event_id.clone()],
            );
        }
        for (k, v) in &e.input.data {
            iv.data.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if iv.lane.is_none() {
            iv.lane = e.input.lane.clone();
        }
        if let Some(s) = &stamp {
            iv.measurement = iv.measurement.max(s.measurement);
            iv.uncertainty_ms = iv
                .uncertainty_ms
                .max(s.uncertainty_ms.unwrap_or(0))
                .max(s.precision_ms);
        }
        let at = stamp.as_ref().and_then(|s| s.at);
        let slot = if e.input.edge == Edge::Begin {
            (&mut iv.begin_id, &mut iv.start)
        } else {
            iv.outcome = e.input.outcome;
            (&mut iv.end_id, &mut iv.finish)
        };
        if slot.0.is_some() {
            r.add(
                reason::SPAN_CONFLICT,
                format!("span {span} has two {:?} edges", e.input.edge),
                vec![e.event_id.clone()],
            );
            continue;
        }
        *slot.0 = Some(e.event_id.clone());
        *slot.1 = at;
    }
    let by_id: BTreeMap<&str, &Event> = events.iter().map(|e| (e.event_id.as_str(), e)).collect();
    for iv in intervals.values_mut() {
        match (&iv.begin_id, &iv.end_id) {
            (None, Some(end)) => r.add(
                reason::SPAN_CONFLICT,
                format!("{} ended without a begin", iv.event),
                vec![end.clone()],
            ),
            (Some(b), None) => r.add(
                reason::SPAN_UNCLOSED,
                format!("{} ({}) never ended", iv.event, iv.phase),
                vec![b.clone()],
            ),
            _ => {}
        }
        if let (Some(a), Some(b)) = (iv.start, iv.finish) {
            let back = (a - b).num_milliseconds();
            if back > iv.uncertainty_ms as i64 {
                r.add(
                    reason::SPAN_CONFLICT,
                    format!("{} ends {back} ms before it begins", iv.event),
                    iv.event_ids(),
                );
            } else if back > 0 {
                r.add(
                    reason::NORMALIZED_WITHIN_RESOLUTION,
                    format!(
                        "{} end precedes begin by {back} ms within resolution; duration 0",
                        iv.event
                    ),
                    iv.event_ids(),
                );
                iv.finish = Some(a);
            }
            // Same clock: wall and monotonic deltas must agree.
            let stamps = (
                iv.begin_id
                    .as_deref()
                    .and_then(|i| by_id.get(i))
                    .and_then(|e| e.input.stamp.as_ref()),
                iv.end_id
                    .as_deref()
                    .and_then(|i| by_id.get(i))
                    .and_then(|e| e.input.stamp.as_ref()),
            );
            if let (Some(s1), Some(s2)) = stamps {
                if let (Some(m1), Some(m2)) = (s1.monotonic_ns, s2.monotonic_ns) {
                    if s1.clock_id == s2.clock_id {
                        let mono = (m2 as i128 - m1 as i128) / 1_000_000;
                        let wall = (b - a).num_milliseconds() as i128;
                        iv.monotonic_ms = u64::try_from(mono).ok();
                        if (mono - wall).unsigned_abs() > tol as u128 {
                            r.add(
                                reason::CLOCK_DISCONTINUITY,
                                format!("{}: wall {wall} ms vs monotonic {mono} ms", iv.event),
                                iv.event_ids(),
                            );
                        }
                    }
                }
            }
        }
    }
    let mut intervals: Vec<Interval> = intervals.into_values().collect();
    intervals.sort_by(|a, b| (a.start, &a.span_id).cmp(&(b.start, &b.span_id)));

    // ── invocations ────────────────────────────────────────────────────
    let mut invocations: BTreeMap<String, InvocationInfo> = BTreeMap::new();
    // The decision helper owns a preparation span, not a controller invocation.
    // Recognize only its exact lineage-bound writer IDs and event vocabulary;
    // a controller event hidden under such an ID still requires invocation edges.
    let helper_ids: BTreeSet<_> = events
        .iter()
        .filter(|e| {
            e.invocation_id == format!("prep-{sample_id}")
                || e.invocation_id == format!("prep-close-{sample_id}")
        })
        .map(|e| e.invocation_id.clone())
        .filter(|id| {
            events.iter().filter(|e| &e.invocation_id == id).all(|e| {
                e.attempt_id.is_empty()
                    && matches!(e.name(), "decision" | "preparation" | "ledger.checkpoint")
            })
        })
        .collect();
    for e in &events {
        if helper_ids.contains(&e.invocation_id) {
            continue;
        }
        let inv = invocations
            .entry(e.invocation_id.clone())
            .or_insert_with(|| InvocationInfo {
                id: e.invocation_id.clone(),
                attempt_ids: Vec::new(),
                begin: None,
                end: None,
                begin_monotonic_ns: None,
                end_monotonic_ns: None,
                clock_id: None,
                outcome: Outcome::Running,
                stop_code: None,
                last_observed: e.observed_at,
                last_observed_monotonic_ns: e.observed_monotonic_ns,
                first_observed: e.observed_at,
            });
        if !e.attempt_id.is_empty() && !inv.attempt_ids.contains(&e.attempt_id) {
            inv.attempt_ids.push(e.attempt_id.clone());
        }
        if e.observed_at >= inv.last_observed {
            inv.last_observed = e.observed_at;
            inv.last_observed_monotonic_ns = e.observed_monotonic_ns;
        }
        inv.first_observed = inv.first_observed.min(e.observed_at);
        if e.name() == "invocation" {
            let s = e.input.stamp.as_ref();
            if e.input.edge == Edge::Begin {
                inv.begin = s.and_then(|s| s.at);
                inv.begin_monotonic_ns = s.and_then(|s| s.monotonic_ns);
                inv.clock_id = s.map(|s| s.clock_id.clone());
            } else if e.input.edge == Edge::End {
                inv.end = s.and_then(|s| s.at);
                inv.end_monotonic_ns = s.and_then(|s| s.monotonic_ns);
                inv.outcome = e.input.outcome.unwrap_or(Outcome::Unknown);
                inv.stop_code = e.input.reason_code.clone();
            }
        }
    }
    let mut invocations: Vec<InvocationInfo> = invocations.into_values().collect();
    invocations.sort_by(|a, b| {
        (a.begin.unwrap_or(a.first_observed), &a.id)
            .cmp(&(b.begin.unwrap_or(b.first_observed), &b.id))
    });
    let history_lost = events.iter().any(|e| e.name() == "ledger.history-lost");
    for inv in &invocations {
        if inv.begin.is_none() && !history_lost {
            r.add(
                reason::REQUIRED_EVENT_MISSING,
                format!("invocation {} has no begin", inv.id),
                vec![],
            );
        }
    }

    // ── attempts ───────────────────────────────────────────────────────
    let mut attempts: BTreeMap<String, AttemptInfo> = BTreeMap::new();
    for e in events.iter().filter(|e| !e.attempt_id.is_empty()) {
        let a = attempts
            .entry(e.attempt_id.clone())
            .or_insert_with(|| AttemptInfo {
                id: e.attempt_id.clone(),
                supersedes: None,
                superseded_by: None,
                outcome: Outcome::Running,
                invocations: Vec::new(),
                stops: Vec::new(),
                binding: Binding::default(),
                context: e.context.clone(),
                first_observed: e.observed_at,
                inventory: None,
            });
        if a.supersedes.is_none() {
            a.supersedes = e.supersedes_attempt_id.clone();
        }
        if !a.invocations.contains(&e.invocation_id) {
            a.invocations.push(e.invocation_id.clone());
        }
        a.first_observed = a.first_observed.min(e.observed_at);
        match e.name() {
            "attempt.pinned" => {
                a.context = e.context.clone();
                a.binding.merge(&e.input.binding);
                match e
                    .input
                    .data
                    .get("inventory")
                    .cloned()
                    .map(serde_json::from_value::<ExpectedPath>)
                {
                    Some(Ok(inv)) => a.inventory = Some(inv),
                    Some(Err(err)) => r.add(
                        reason::REQUIRED_BINDING_MISSING,
                        format!("pinned inventory is malformed: {err}"),
                        vec![e.event_id.clone()],
                    ),
                    None => r.add(
                        reason::REQUIRED_BINDING_MISSING,
                        "attempt.pinned carries no inventory",
                        vec![e.event_id.clone()],
                    ),
                }
            }
            "attempt.superseded" => {
                a.superseded_by = e.data_str("successor_attempt_id").map(str::to_string);
                a.outcome = Outcome::Superseded;
            }
            "attempt.stop" => a.stops.push(Stop {
                at: e.at().unwrap_or(e.observed_at),
                outcome: e.input.outcome.unwrap_or(Outcome::Unknown),
                code: e.input.reason_code.clone(),
                event_id: e.event_id.clone(),
                recovery: e.data_str("recovery").map(str::to_string),
            }),
            _ => {}
        }
    }
    let links: Vec<(String, String)> = attempts
        .values()
        .filter_map(|a| a.supersedes.clone().map(|old| (old, a.id.clone())))
        .collect();
    for (old, new) in links {
        if !attempts.contains_key(&old) {
            r.add(
                reason::LEDGER_HISTORY_LOST,
                format!("superseded attempt {old} is referenced by {new} but its ledger is absent"),
                vec![],
            );
        }
        if let Some(a) = attempts.get_mut(&old) {
            a.superseded_by.get_or_insert(new);
            a.outcome = Outcome::Superseded;
        }
    }
    // Interrupted/hard-stopped invocations stay in the attempt's stops.
    let last_inv = invocations.last().map(|i| i.id.clone());
    for inv in &invocations {
        let Some(att) = inv.attempt_ids.last().and_then(|a| attempts.get_mut(a)) else {
            continue;
        };
        if inv.end.is_none() && Some(&inv.id) != last_inv.as_ref() {
            r.add(
                reason::INTERRUPTED_OPEN_INVOCATION,
                format!("invocation {} has no end; its stop time is unknown", inv.id),
                vec![],
            );
            att.stops.push(Stop {
                at: inv.last_observed,
                outcome: Outcome::Interrupted,
                code: Some("unknown-stop".into()),
                event_id: String::new(),
                recovery: None,
            });
        } else if inv.end.is_some()
            && matches!(
                inv.outcome,
                Outcome::Failed | Outcome::Blocked | Outcome::Interrupted
            )
            && !att
                .stops
                .iter()
                .any(|s| s.at == inv.end.unwrap_or_default())
            && !att
                .stops
                .iter()
                .any(|s| s.at >= inv.first_observed && s.at <= inv.last_observed)
        {
            att.stops.push(Stop {
                at: inv.end.unwrap_or(inv.last_observed),
                outcome: inv.outcome,
                code: inv.stop_code.clone(),
                event_id: String::new(),
                recovery: None,
            });
        }
    }
    let mut attempts: Vec<AttemptInfo> = attempts.into_values().collect();
    attempts.sort_by(|a, b| (a.first_observed, &a.id).cmp(&(b.first_observed, &b.id)));
    let live: Vec<&AttemptInfo> = attempts
        .iter()
        .filter(|a| a.superseded_by.is_none())
        .collect();
    if live.len() > 1 {
        r.add(
            reason::SPAN_CONFLICT,
            "more than one unsuperseded attempt in one lineage",
            vec![],
        );
    }
    let final_attempt = live.last().map(|a| a.id.clone());
    let fin = |e: &Event| final_attempt.as_deref().is_none_or(|f| e.attempt_id == f);
    for e in &events {
        if !fin(e) && matches!(e.name(), "receipt.created" | "prepublication.complete") {
            r.add(
                reason::SUPERSEDED_ATTEMPT,
                "a finish in a superseded attempt is ignored",
                vec![e.event_id.clone()],
            );
        }
    }

    // ── endpoints ──────────────────────────────────────────────────────
    let decisions: Vec<&Event> = events.iter().filter(|e| e.name() == "decision").collect();
    let mut decision_ats: Vec<DateTime<Utc>> = decisions.iter().filter_map(|e| e.at()).collect();
    decision_ats.sort();
    decision_ats.dedup();
    let mut decision = decision_ats.first().copied();
    if decisions.is_empty() {
        r.add(
            reason::DECISION_MISSING,
            "no DECIDED_AT decision was recorded",
            vec![],
        );
    } else if decision_ats.len() > 1 {
        r.add(
            reason::DECISION_CHANGED,
            "DECIDED_AT changed within one lineage; the earliest is kept",
            decisions.iter().map(|e| e.event_id.clone()).collect(),
        );
    }
    if let Some(version) = events
        .iter()
        .rev()
        .find_map(|e| e.input.binding.version.as_deref())
    {
        match decision_record_for(ledger, version, &sample_id) {
            Ok(Some((_record, source))) if source == "first-invocation" => {
                decision = None;
                r.add(
                    reason::SOURCE_TIME_MISSING,
                    "decision was first recorded during invocation; preparation and decision-to-publication are unavailable",
                    decisions.iter().map(|e| e.event_id.clone()).collect(),
                );
            }
            Ok(Some((record, _))) if decision.is_some_and(|d| d != record) => r.add(
                reason::DECISION_CHANGED,
                format!("ledger decision differs from durable decision record for {version}"),
                decisions.iter().map(|e| e.event_id.clone()).collect(),
            ),
            Err(()) => r.add(
                reason::DECISION_CHANGED,
                format!("durable decision record for {version} is malformed"),
                decisions.iter().map(|e| e.event_id.clone()).collect(),
            ),
            _ => {}
        }
    }
    let first_admission = intervals
        .iter()
        .filter(|i| i.event == "admission")
        .filter_map(|i| i.start)
        .min();
    if let (Some(d), Some(a)) = (decision, first_admission) {
        if (d - a).num_milliseconds() > tol as i64 {
            r.add(
                reason::DECISION_AFTER_ADMISSION,
                "DECIDED_AT is after admission began",
                vec![],
            );
        }
    }
    let finish_name = |e: &Event| matches!(e.name(), "receipt.created" | "prepublication.complete");
    let finish = events
        .iter()
        .filter(|e| fin(e) && finish_name(e))
        .filter_map(|e| {
            e.at()
                .map(|at| (at, e.event_id.clone(), e.name().to_string()))
        })
        .min();
    if let (Some(d), Some((f, _, _))) = (decision, &finish) {
        if *f < d {
            r.add(
                reason::DEPENDENCY_ORDER,
                "the finish precedes the decision",
                vec![],
            );
        }
    }
    if let Some(d) = decision {
        for e in &events {
            let lifecycle = matches!(
                e.name(),
                "decision" | "invocation" | "admission" | "sample.context" | "invocation.attached"
            );
            if lifecycle || matches!(e.input.edge, Edge::Reuse | Edge::NotApplicable) {
                continue;
            }
            if let Some(at) = e.at() {
                if (d - at).num_milliseconds() > tol as i64 {
                    r.add(
                        reason::DEPENDENCY_ORDER,
                        format!("{} occurred before the release decision", e.name()),
                        vec![e.event_id.clone()],
                    );
                }
            }
        }
    }

    // ── outcome ────────────────────────────────────────────────────────
    let unattached = sample_id.starts_with("unattached:");
    let fin_attempt = final_attempt
        .as_deref()
        .and_then(|f| attempts.iter().find(|a| a.id == f));
    let last_open = invocations.last().is_some_and(|i| i.end.is_none());
    let outcome = match (&finish, fin_attempt) {
        (Some((_, _, n)), _) if n == "receipt.created" => SampleOutcome::Verified,
        (Some(_), _) => SampleOutcome::Prepublication,
        _ if attempts.iter().all(|a| a.superseded_by.is_some()) && !attempts.is_empty() => {
            SampleOutcome::Superseded
        }
        _ if last_open => SampleOutcome::Running,
        _ => {
            // The latest invocation decides; a stop recorded earlier and
            // resumed past does not.
            let last_stop = fin_attempt
                .and_then(|a| a.stops.iter().max_by_key(|s| s.at))
                .map(|s| s.outcome);
            match invocations.last().map(|i| i.outcome).or(last_stop) {
                Some(Outcome::Failed) => SampleOutcome::Failed,
                Some(Outcome::Blocked) => SampleOutcome::Blocked,
                // Ended normally, but no finish was observed: never verified.
                Some(Outcome::Succeeded) => {
                    r.add(
                        reason::RECEIPT_MISSING,
                        "the invocation ended without an observed finish",
                        vec![],
                    );
                    SampleOutcome::Unknown
                }
                _ => SampleOutcome::Interrupted,
            }
        }
    };

    // ── cohort ─────────────────────────────────────────────────────────
    let contexts: Vec<&CohortKey> = attempts.iter().map(|a| &a.context).collect();
    let mut cohort = fin_attempt
        .map(|a| a.context.clone())
        .or_else(|| events.last().map(|e| e.context.clone()))
        .unwrap_or_default();
    if contexts.iter().any(|c| c.selection != cohort.selection) {
        cohort.selection = SbxSelection::Mixed;
    }
    if contexts.iter().any(|c| c.condition != cohort.condition) {
        cohort.condition = Condition::Mixed;
    }
    if contexts.iter().any(|c| c.kind != cohort.kind) {
        cohort.kind = CohortKind::Unknown;
    }
    if contexts
        .iter()
        .any(|c| c.environment_id != cohort.environment_id)
    {
        cohort.environment_id = "mixed".into();
    }
    if matches!(cohort.condition, Condition::Unknown | Condition::Mixed) {
        r.add(
            reason::CONTEXT_UNKNOWN,
            format!("condition is {}", cohort.condition.kebab()),
            vec![],
        );
    }
    if !cohort.kind.publication() {
        r.add(
            reason::NOT_PUBLICATION_COHORT,
            format!("cohort kind {}", cohort.kind.kebab()),
            vec![],
        );
    } else if events.iter().any(|e| {
        e.input
            .stamp
            .as_ref()
            .is_some_and(|s| s.measurement == Measurement::Modelled)
    }) {
        r.add(
            reason::NOT_PUBLICATION_COHORT,
            "modelled timings can never enter a publication cohort",
            vec![],
        );
        cohort.kind = CohortKind::FaultWorld;
    }

    // ── pinned inventory and required catalogue ────────────────────────
    let expected = fin_attempt.and_then(|a| a.inventory.clone());
    match &expected {
        Some(e) => {
            for p in policy_problems(e) {
                r.add(reason::REQUIRED_BINDING_MISSING, p, vec![]);
            }
            if cohort.selection != SbxSelection::Mixed && e.selection != cohort.selection {
                r.add(
                    reason::REQUIRED_BINDING_MISSING,
                    "pinned selection differs from the context",
                    vec![],
                );
            }
        }
        None if !unattached => r.add(
            reason::REQUIRED_EVENT_MISSING,
            "attempt.pinned with inventory",
            vec![],
        ),
        None => {}
    }
    if let Some(e) = &expected {
        if matches!(
            outcome,
            SampleOutcome::Verified | SampleOutcome::Prepublication
        ) {
            let fin_events: Vec<&Event> = events.iter().filter(|e| fin(e)).collect();
            // Work that ended after the claimed finish cannot have supported
            // it: a later re-verification (or a misplaced stamp) never
            // satisfies a requirement. Only phase envelopes span the finish.
            let finish_at = finish.as_ref().map(|(at, _, _)| *at);
            let before_finish = |i: &Interval| {
                i.event == "phase"
                    || match (finish_at, i.finish) {
                        (Some(f), Some(end)) => (end - f).num_milliseconds() <= tol as i64,
                        _ => true,
                    }
            };
            let fin_ivs: Vec<&Interval> = intervals
                .iter()
                .filter(|i| final_attempt.as_deref().is_none_or(|f| i.attempt_id == f))
                .filter(|i| before_finish(i))
                .collect();
            let missing = required_missing(
                e,
                &fin_events,
                &fin_ivs,
                &intervals,
                &events,
                outcome == SampleOutcome::Verified,
            );
            let (unbound, contradictory) =
                binding_problems(e, &fin_events, &fin_ivs, outcome == SampleOutcome::Verified);
            for m in unbound.into_iter().take(40) {
                r.add(reason::REQUIRED_BINDING_MISSING, m, vec![]);
            }
            for m in contradictory {
                r.add(reason::SPAN_CONFLICT, m, vec![]);
            }
            let n = missing.len();
            for m in missing.into_iter().take(40) {
                r.add(reason::REQUIRED_EVENT_MISSING, m, vec![]);
            }
            if n > 40 {
                r.add(
                    reason::REQUIRED_EVENT_MISSING,
                    format!("… and {} more", n - 40),
                    vec![],
                );
            }
        }
    }
    if outcome == SampleOutcome::Verified || outcome == SampleOutcome::Prepublication {
        // A loss-free checkpoint after the finish, covering every
        // invocation up to the finish, in the same file.
        let (_, finish_id, _) = finish.clone().unwrap_or_default();
        let finish_origins = ledger.origins.get(&finish_id).cloned().unwrap_or_default();
        let covered = events
            .iter()
            .filter(|c| c.name() == "ledger.checkpoint")
            .any(|c| {
                ledger.verified_checkpoints.contains(&c.event_id)
                    && c.data_u64("loss_count") == Some(0)
                    && ledger
                        .origins
                        .get(&c.event_id)
                        .into_iter()
                        .flatten()
                        .any(|(cf, cl)| {
                            finish_origins.iter().any(|(ff, fl)| ff == cf && fl < cl)
                                && invocations
                                    .iter()
                                    .filter(|i| {
                                        i.first_observed
                                            <= finish.as_ref().map(|f| f.0).unwrap_or_default()
                                    })
                                    .all(|i| {
                                        events.iter().filter(|e| e.invocation_id == i.id).any(|e| {
                                            ledger
                                                .origins
                                                .get(&e.event_id)
                                                .into_iter()
                                                .flatten()
                                                .any(|(f, l)| f == cf && l < cl)
                                        })
                                    })
                        })
            });
        if !covered {
            r.add(
                reason::LEDGER_TRUNCATED,
                "no verified loss-free ledger.checkpoint covers the finish",
                vec![],
            );
        }
    }
    if outcome == SampleOutcome::Verified && finish.is_none() {
        r.add(reason::RECEIPT_MISSING, "no receipt.created", vec![]);
    }

    for a in &mut attempts {
        if a.superseded_by.is_some() {
            a.outcome = Outcome::Superseded;
        } else if Some(&a.id) == final_attempt.as_ref() {
            a.outcome = match outcome {
                SampleOutcome::Verified | SampleOutcome::Prepublication => Outcome::Succeeded,
                SampleOutcome::Failed => Outcome::Failed,
                SampleOutcome::Blocked => Outcome::Blocked,
                SampleOutcome::Running => Outcome::Running,
                _ => Outcome::Interrupted,
            };
        }
    }

    let mut sample = ValidatedSample {
        sample_id,
        events,
        intervals,
        attempts,
        invocations,
        final_attempt,
        expected,
        cohort,
        outcome,
        breakdown: Verdict::Complete,
        endpoint_valid: false,
        percentile_eligible: false,
        reasons: r.0,
        decision,
        first_admission,
        finish: finish.map(|(at, id, _)| (at, id)),
        legacy: false,
        tolerance_ms: tol,
    };
    // Structural graph checks (host capacity, dependency order).
    let structural = super::critical_path::structural(&sample);
    sample.reasons.extend(structural);
    finalize(&mut sample);
    sample
}

fn decision_record_for(
    ledger: &Ledger,
    version: &str,
    sample_id: &str,
) -> Result<Option<(DateTime<Utc>, String)>, ()> {
    for file in &ledger.paths {
        let mut parent = file.parent();
        while let Some(dir) = parent {
            for prefix in ["production-", "rehearsal-", "disposable-", ""] {
                let candidate = dir
                    .join("decisions")
                    .join(format!("{prefix}{version}.json"));
                if candidate.exists() {
                    let bytes = std::fs::read(candidate).map_err(|_| ())?;
                    let value =
                        serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|_| ())?;
                    let recorded_sample =
                        value.get("sample_id").and_then(|v| v.as_str()).ok_or(())?;
                    if recorded_sample != sample_id {
                        continue;
                    }
                    if value.get("version").and_then(|v| v.as_str()) != Some(version)
                        || value.get("schema").and_then(|v| v.as_u64()) != Some(1)
                    {
                        return Err(());
                    }
                    let raw = value
                        .get("decided_at_raw")
                        .and_then(|v| v.as_str())
                        .ok_or(())?;
                    let at = DateTime::parse_from_rfc3339(raw).map_err(|_| ())?;
                    let source = value
                        .get("source")
                        .and_then(|v| v.as_str())
                        .ok_or(())?
                        .to_string();
                    if !matches!(
                        source.as_str(),
                        "helper" | "operator-supplied" | "first-invocation"
                    ) {
                        return Err(());
                    }
                    return Ok(Some((at.with_timezone(&Utc), source)));
                }
            }
            parent = dir.parent();
        }
    }
    Ok(None)
}

/// Derive the independent verdict fields from the collected reasons.
fn finalize(s: &mut ValidatedSample) {
    let mut seen = BTreeSet::new();
    s.reasons
        .retain(|d| seen.insert((d.code.clone(), d.message.clone(), d.event_ids.clone())));
    s.breakdown = if s
        .reasons
        .iter()
        .any(|d| reason::INVALIDATING.contains(&d.code.as_str()))
    {
        Verdict::Invalid
    } else if s
        .reasons
        .iter()
        .any(|d| !NON_BREAKDOWN.contains(&d.code.as_str()))
    {
        Verdict::Incomplete
    } else {
        Verdict::Complete
    };
    let endpoint_blockers = [
        reason::DECISION_MISSING,
        reason::DECISION_CHANGED,
        reason::DECISION_AFTER_ADMISSION,
        reason::CLOCK_SKEW,
        reason::RECEIPT_MISSING,
    ];
    s.endpoint_valid = s.outcome == SampleOutcome::Verified
        && s.decision.is_some()
        && s.finish
            .as_ref()
            .is_some_and(|(f, _)| s.decision.is_some_and(|d| *f >= d))
        && !s
            .reasons
            .iter()
            .any(|d| endpoint_blockers.contains(&d.code.as_str()));
    s.percentile_eligible = s.outcome == SampleOutcome::Verified
        && s.breakdown == Verdict::Complete
        && s.endpoint_valid
        && s.cohort.kind.publication()
        && matches!(s.cohort.condition, Condition::Cold | Condition::Warm)
        && matches!(
            s.cohort.selection,
            SbxSelection::MacOnly | SbxSelection::LinuxSelected
        )
        && s.cohort.requirement_set == REQUIREMENT_SET
        && !s.has_reason(reason::NOT_PUBLICATION_COHORT);
}

/// Identity a complete sample must carry so each duration traces to the
/// exact run, kit and shipping bytes: (missing fields, contradictions).
/// Missing identity is incomplete; contradictory identity is invalid.
fn binding_problems(
    e: &ExpectedPath,
    events: &[&Event],
    ivs: &[&Interval],
    publication: bool,
) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let mut conflicts = Vec::new();
    // A check outside the pinned inventory never belongs to this sample: a
    // Linux SBX trace under a Mac-only pin (or any unselected obligation) is
    // unbound work, so the breakdown cannot be COMPLETE.
    let unexpected: BTreeSet<&str> = events
        .iter()
        .map(|ev| &ev.input.binding)
        .chain(ivs.iter().map(|i| &i.binding))
        .filter_map(|b| b.check_id.as_deref())
        .filter(|id| !e.checks.iter().any(|c| c == id))
        .collect();
    for id in unexpected {
        missing.push(format!(
            "check {id} is outside the pinned {} inventory",
            e.selection.kebab()
        ));
    }
    let mut require = |what: String, fields: &[(&str, bool)]| {
        let absent = fields
            .iter()
            .filter(|(_, present)| !present)
            .map(|(f, _)| *f)
            .collect::<Vec<_>>();
        if !absent.is_empty() {
            missing.push(format!("{what} lacks {}", absent.join(",")));
        }
    };
    for job in ivs.iter().filter(|i| i.event == "hosted.job" && i.closed()) {
        let b = &job.binding;
        require(
            format!("hosted.job {}", b.job_role.as_deref().unwrap_or("?")),
            &[
                ("run_id", b.run_id.is_some()),
                ("run_attempt", b.run_attempt.is_some()),
                ("job_id", b.job_id.is_some()),
            ],
        );
    }
    let natives = e.kits.values().flatten().collect::<Vec<_>>();
    for check in &e.checks {
        for iv in ivs.iter().filter(|i| {
            i.event == "check" && i.closed() && i.binding.check_id.as_deref() == Some(check)
        }) {
            let b = &iv.binding;
            let mut fields = vec![
                ("asset_sha256", b.asset_sha256.is_some()),
                ("host_id", b.host_id.is_some()),
            ];
            if natives.contains(&check) {
                fields.push(("kit_metadata_sha256", b.kit_metadata_sha256.is_some()));
            }
            require(format!("check {check}"), &fields);
            // The check ran the bytes the hosted validation made available.
            let asset = b
                .asset
                .as_deref()
                .or(e.check_assets.get(check).map(String::as_str));
            let available = events
                .iter()
                .filter(|ev| {
                    ev.name() == "artifact.available"
                        && ev.input.binding.kit_id.is_none()
                        && ev.input.binding.asset.as_deref() == asset
                })
                .filter_map(|ev| ev.input.binding.asset_sha256.as_deref())
                .collect::<Vec<_>>();
            if let Some(ran) = b.asset_sha256.as_deref() {
                if !available.is_empty() && !available.contains(&ran) {
                    conflicts.push(format!(
                        "check {check} ran asset bytes other than the validated artifact"
                    ));
                }
            }
        }
    }
    if publication {
        let frozen = ivs
            .iter()
            .filter(|i| i.event == "seal.freeze" && i.closed())
            .filter_map(|i| i.binding.seal_sha256.as_deref())
            .collect::<Vec<_>>();
        for receipt in events.iter().filter(|ev| ev.name() == "receipt.created") {
            let b = &receipt.input.binding;
            require(
                "receipt.created".into(),
                &[
                    ("receipt_sha256", b.receipt_sha256.is_some()),
                    ("seal_sha256", b.seal_sha256.is_some()),
                ],
            );
            if let Some(seal) = b.seal_sha256.as_deref() {
                if !frozen.is_empty() && !frozen.contains(&seal) {
                    conflicts.push("receipt.created names a seal other than the frozen one".into());
                }
            }
        }
    }
    (missing, conflicts)
}

/// What the executed path still lacks (design 2), as readable items.
fn required_missing(
    e: &ExpectedPath,
    events: &[&Event],
    ivs: &[&Interval],
    all_ivs: &[Interval],
    all_events: &[Event],
    publication: bool,
) -> Vec<String> {
    let mut missing = Vec::new();
    let instant = |name: &str, f: &dyn Fn(&Binding) -> bool| {
        events
            .iter()
            .any(|ev| ev.name() == name && f(&ev.input.binding))
    };
    let reuse = |name: &str, f: &dyn Fn(&Binding) -> bool| {
        events
            .iter()
            .any(|ev| ev.name() == name && ev.input.edge == Edge::Reuse && f(&ev.input.binding))
    };
    let closed = |name: &str, f: &dyn Fn(&Interval) -> bool| {
        ivs.iter()
            .any(|i| i.event == name && i.closed() && i.ok() && f(i))
    };
    let any = |_: &Binding| true;
    let anyi = |_: &Interval| true;
    let mut need = |ok: bool, what: String| {
        if !ok {
            missing.push(what);
        }
    };
    // Lifecycle (decision is reported separately).
    for name in ["sample.context", "attempt.opened", "attempt.pinned"] {
        need(
            all_events.iter().any(|ev| ev.name() == name),
            name.to_string(),
        );
    }
    need(
        all_ivs.iter().any(|i| i.event == "admission" && i.closed()),
        "admission interval".into(),
    );
    // A Linux-selected attempt proves its disposable OCI export before pin
    // (requirement set v3). The interval must have succeeded, name the Linux
    // obligation and sit inside an admission interval of this attempt. A
    // reused admission is still timed by the controller under its own span.
    if e.selection == SbxSelection::LinuxSelected {
        use crate::manifest::release_policy::SBX_SMOKE_LINUX;
        let admissions: Vec<&SpanId> = all_ivs
            .iter()
            .filter(|i| i.event == "admission" && i.closed())
            .map(|i| &i.span_id)
            .collect();
        need(
            all_ivs.iter().any(|i| {
                i.event == "admission.sbx-export"
                    && i.closed()
                    && i.ok()
                    && i.data.get("obligation").and_then(serde_json::Value::as_str)
                        == Some(SBX_SMOKE_LINUX)
                    && i.parent.as_ref().is_some_and(|p| admissions.contains(&p))
            }),
            format!("admission.sbx-export {SBX_SMOKE_LINUX} inside an admission interval"),
        );
    }
    for p in DRIVER_PHASES {
        if !publication && PUBLICATION_PHASES.contains(p) {
            continue;
        }
        let ok = ivs
            .iter()
            .any(|i| i.event == "phase" && i.phase == *p && i.closed() && i.ok())
            || events.iter().any(|ev| {
                ev.name() == "phase" && ev.input.phase == *p && ev.input.edge == Edge::Reuse
            });
        need(ok, format!("phase {p}"));
    }
    // Hosted CI and assets.
    let ci = |b: &Binding| b.job_role.as_deref() == Some("ci");
    let ci_reused = reuse("hosted.dispatch", &ci);
    need(
        ci_reused || closed("hosted.dispatch", &|i| ci(&i.binding)),
        "hosted.dispatch ci".into(),
    );
    need(
        ci_reused || closed("hosted.job", &|i| ci(&i.binding)),
        "hosted.job ci".into(),
    );
    for asset in &e.assets {
        let a = |b: &Binding| b.asset.as_deref() == Some(asset.as_str()) && b.kit_id.is_none();
        let ai = |i: &Interval| a(&i.binding);
        need(
            closed("hosted.dispatch", &ai) || reuse("hosted.dispatch", &a),
            format!("hosted.dispatch {asset}"),
        );
        for role in ["produce", "validate"] {
            need(
                closed("hosted.job", &|i| {
                    i.binding.asset.as_deref() == Some(asset.as_str())
                        && i.binding.job_role.as_deref() == Some(role)
                }),
                format!("hosted.job {role} {asset}"),
            );
        }
        let step = |role: &str, kit: Option<&str>| {
            ivs.iter().any(|i| {
                i.event == "hosted.step"
                    && i.closed()
                    && i.ok()
                    && i.binding.asset.as_deref() == Some(asset.as_str())
                    && i.role() == Some(role)
                    && (kit.is_none() || i.binding.kit_id.as_deref() == kit)
            })
        };
        for role in PRODUCE_ROLES.iter().chain(VALIDATE_ROLES) {
            need(step(role, None), format!("hosted.step {role} {asset}"));
        }
        for kit in e.kits.get(asset).into_iter().flatten() {
            let primary = e.primary_kits.get(asset) == Some(kit);
            let roles = if primary {
                PRIMARY_KIT_ROLES
            } else {
                ADDITIONAL_KIT_ROLES
            };
            for role in roles {
                need(step(role, Some(kit)), format!("hosted.step {role} {kit}"));
            }
            let k = |b: &Binding| b.kit_id.as_deref() == Some(kit.as_str());
            for name in [
                "artifact.download",
                "artifact.authenticate",
                "artifact.unpack",
            ] {
                need(
                    closed(name, &|i| k(&i.binding)) || reuse(name, &k),
                    format!("{name} kit {kit}"),
                );
            }
        }
        for name in [
            "artifact.download",
            "artifact.hash",
            "artifact.authenticate",
            "artifact.record-verify",
        ] {
            need(
                closed(name, &ai) || reuse(name, &a),
                format!("{name} {asset}"),
            );
        }
        for name in ["artifact.available", "asset.inputs-released"] {
            need(
                instant(name, &|b| b.asset.as_deref() == Some(asset.as_str())),
                format!("{name} {asset}"),
            );
        }
    }
    // Every executed hosted job carries its queue estimate, and a validate
    // job released by a produce job of the same run attempt its dependency.
    for job in ivs.iter().filter(|i| i.event == "hosted.job" && i.closed()) {
        let b = &job.binding;
        let same = |o: &Binding| {
            o.run_id == b.run_id && o.run_attempt == b.run_attempt && o.job_id == b.job_id
        };
        let id = b.job_id.map(|j| j.to_string()).unwrap_or_default();
        need(
            instant("hosted.job.queued", &same),
            format!("hosted.job.queued {id}"),
        );
        let unacquired = !job.ok() && instant("hosted.job.unacquired", &same);
        need(
            unacquired
                || ivs
                    .iter()
                    .any(|i| i.event == "hosted.job.queue" && i.closed() && same(&i.binding)),
            format!("hosted.job.queue {id}"),
        );
        let released_by_produce = b.job_role.as_deref() == Some("validate")
            && ivs.iter().any(|i| {
                i.event == "hosted.job"
                    && i.closed()
                    && i.binding.job_role.as_deref() == Some("produce")
                    && i.binding.asset == b.asset
                    && i.binding.run_id == b.run_id
                    && i.binding.run_attempt == b.run_attempt
            });
        if released_by_produce {
            need(
                ivs.iter().any(|i| {
                    i.event == "hosted.job.dependency-wait" && i.closed() && same(&i.binding)
                }),
                format!("hosted.job.dependency-wait {id}"),
            );
        }
    }
    // Real-host checks.
    for check in &e.checks {
        let c = |b: &Binding| b.check_id.as_deref() == Some(check.as_str());
        let ci = |i: &Interval| c(&i.binding);
        // A reuse exempts the check only when it resolves to a recorded,
        // successful original of the same check (on compatible bytes).
        let resolved = events
            .iter()
            .filter(|ev| ev.name() == "check.reuse" && c(&ev.input.binding))
            .any(|ev| {
                let Some(from) = ev
                    .input
                    .data
                    .get("reused_from_event_id")
                    .and_then(|v| v.as_str())
                else {
                    return false;
                };
                all_events.iter().any(|o| {
                    o.event_id == from
                        && o.name() == "check"
                        && o.input.edge == Edge::End
                        && o.input.outcome == Some(Outcome::Succeeded)
                        && c(&o.input.binding)
                        && (ev.input.binding.asset_sha256.is_none()
                            || o.input.binding.asset_sha256.is_none()
                            || ev.input.binding.asset_sha256 == o.input.binding.asset_sha256)
                })
            });
        if resolved {
            continue;
        }
        need(
            !instant("check.reuse", &c),
            format!("check.reuse {check} (original not recorded)"),
        );
        need(
            instant("check.inputs-ready", &c),
            format!("check.inputs-ready {check}"),
        );
        need(closed("check", &ci), format!("check {check} (passed)"));
        for name in [
            "check.slot-wait",
            "check.ready",
            "check.run",
            "check.cleanup",
            "check.result",
        ] {
            need(
                ivs.iter()
                    .any(|i| i.event == name && i.closed() && i.ok() && ci(i)),
                format!("{name} {check}"),
            );
        }
        // A succeeded envelope never hides a failed or unknown child (e.g.
        // a failed cleanup): raw and wrapper outcomes must agree.
        for envelope in ivs
            .iter()
            .filter(|i| i.event == "check" && i.closed() && i.ok() && ci(i))
        {
            for child in ivs.iter().filter(|i| {
                i.parent.as_deref() == Some(envelope.span_id.as_str())
                    && matches!(
                        i.event.as_str(),
                        "check.ready" | "check.run" | "check.cleanup" | "check.result"
                    )
                    && i.closed()
                    && !i.ok()
            }) {
                need(
                    false,
                    format!(
                        "{} {check} succeeded with a non-successful {}",
                        envelope.event, child.event
                    ),
                );
            }
        }
        need(instant("check.start", &c), format!("check.start {check}"));
        need(
            instant("check.slot-released", &c),
            format!("check.slot-released {check}"),
        );
        if e.check_dependencies.contains_key(check) {
            need(
                ivs.iter()
                    .any(|i| i.event == "check.dependency-wait" && i.closed() && ci(i)),
                format!("check.dependency-wait {check}"),
            );
        }
    }
    // Seal.
    for name in ["seal.policy", "seal.generate", "seal.freeze"] {
        need(closed(name, &anyi) || reuse(name, &any), name.into());
    }
    // Every re-authentication group, not any one of them.
    let reauth = |why: &str| {
        closed("seal.reauthenticate", &|i| {
            i.data.get("reason").and_then(|v| v.as_str()) == Some(why)
        })
    };
    for why in ["sbx-raw-results", "hosted-records", "native-results"] {
        need(
            reauth(why) || reuse("seal.reauthenticate", &any),
            format!("seal.reauthenticate {why}"),
        );
    }
    if closed("seal.generate", &anyi) {
        // A draft is always found or created through the API.
        need(closed("seal.draft-api", &anyi), "seal.draft-api".into());
    }
    if reauth("sbx-raw-results") {
        // Each selected SBX host's live CLI identity is rechecked.
        let natives = e.kits.values().flatten().collect::<Vec<_>>();
        for check in e.checks.iter().filter(|c| !natives.contains(c)) {
            need(
                closed("seal.sbx-identity", &|i| {
                    i.binding.check_id.as_deref() == Some(check.as_str())
                }),
                format!("seal.sbx-identity {check}"),
            );
        }
    }
    for file in &e.sealed_files {
        let f = |i: &Interval| i.binding.asset.as_deref() == Some(file.as_str());
        for name in ["seal.hash", "seal.reconcile-file", "seal.readback"] {
            need(closed(name, &f), format!("{name} {file}"));
        }
        // A file the reconciliation reports as uploaded has its upload timed.
        let uploaded = ivs.iter().any(|i| {
            i.event == "seal.reconcile-file"
                && i.closed()
                && f(i)
                && i.data.get("disposition").and_then(|v| v.as_str()) == Some("uploaded")
        });
        if uploaded {
            need(closed("seal.upload", &f), format!("seal.upload {file}"));
        }
    }
    if publication {
        need(
            closed("confirm.prompt", &anyi) || reuse("confirm.prompt", &any),
            "confirm.prompt".into(),
        );
        for name in ["publish.land", "publish.tag", "publish.promote"] {
            need(closed(name, &anyi) || reuse(name, &any), name.into());
        }
        for file in &e.sealed_files {
            let f = |i: &Interval| i.binding.asset.as_deref() == Some(file.as_str());
            for name in ["verify.public-download", "verify.hash"] {
                need(closed(name, &f), format!("{name} {file}"));
            }
        }
        for asset in &e.assets {
            need(
                closed("verify.attestation", &|i| {
                    i.binding.asset.as_deref() == Some(asset.as_str())
                }),
                format!("verify.attestation {asset}"),
            );
        }
        for name in [
            "verify.checksums",
            "verify.identity",
            "verify.receipt-write",
        ] {
            need(closed(name, &anyi), name.into());
        }
    } else {
        need(
            instant("prepublication.complete", &any),
            "prepublication.complete".into(),
        );
    }
    missing
}

#[cfg(test)]
pub(crate) mod testkit {
    //! A synthetic, fully instrumented verified release trace (synthetic
    //! seconds, MODELLED-free for structure tests; not a measurement).
    use super::*;
    use crate::release::timing::ledger::Ledger;
    use serde_json::json;

    pub const T0: &str = "2026-11-28T10:00:00Z";

    pub fn t(sec: i64) -> DateTime<Utc> {
        T0.parse::<DateTime<Utc>>().unwrap() + awman_time::Duration::seconds(sec)
    }

    pub fn inventory(selection: SbxSelection) -> ExpectedPath {
        let (plan, _) =
            crate::release::plan::Plan::parse(&crate::release::plan::tests::fixture_bytes())
                .unwrap();
        expected_path(&plan, selection)
    }

    /// Builder of schema-2 events for one lineage.
    pub struct Trace {
        pub events: Vec<Event>,
        pub sample: String,
        pub attempt: String,
        pub supersedes: Option<String>,
        pub invocation: String,
        pub seq: BTreeMap<String, u64>,
        pub context: CohortKey,
        /// How `opening` records the Linux export admission.
        pub export: ExportFixture,
        spans: u64,
    }

    /// The Linux export-admission interval a synthetic trace carries.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ExportFixture {
        /// Succeeded, inside the admission interval (the controller shape).
        Bound,
        /// Never emitted.
        Absent,
        /// Ended with a failure.
        Failed,
        /// Succeeded with no admission parent.
        Unbound,
    }

    impl Trace {
        pub fn new(selection: SbxSelection, condition: Condition) -> Trace {
            Trace {
                events: Vec::new(),
                sample: "S1".into(),
                attempt: "A1".into(),
                supersedes: None,
                invocation: "I1".into(),
                seq: BTreeMap::new(),
                context: CohortKey {
                    kind: CohortKind::Production,
                    selection,
                    condition,
                    requirement_set: REQUIREMENT_SET.into(),
                    environment_id: "env-a".into(),
                },
                export: ExportFixture::Bound,
                spans: 0,
            }
        }

        pub fn push(&mut self, at: i64, mut input: EventInput) -> EventId {
            let seq = self.seq.entry(self.invocation.clone()).or_default();
            let id = format!("{}-{:06}", self.invocation, *seq);
            if input.stamp.is_none() {
                input.stamp = Some(Stamp {
                    at: Some(t(at)),
                    monotonic_ns: None,
                    clock_id: format!("controller:{}", self.invocation),
                    source: Source::ControllerMonotonic,
                    measurement: Measurement::Measured,
                    precision_ms: 1,
                    uncertainty_ms: None,
                    source_ref: None,
                });
            }
            let observed = input
                .stamp
                .as_ref()
                .and_then(|s| s.at)
                .unwrap_or(t(at))
                .max(t(at));
            self.events.push(Event {
                schema: EVENT_SCHEMA,
                event_id: id.clone(),
                sequence: *seq,
                sample_id: self.sample.clone(),
                attempt_id: self.attempt.clone(),
                invocation_id: self.invocation.clone(),
                supersedes_attempt_id: self.supersedes.clone(),
                context: self.context.clone(),
                observed_at: observed,
                observed_monotonic_ns: 0,
                input,
            });
            *seq += 1;
            id
        }

        pub fn instant(&mut self, at: i64, phase: &str, event: &str, binding: Binding) -> EventId {
            self.push(at, EventInput::instant(phase, event).with_binding(binding))
        }

        /// A closed interval [a, b] with a terminal outcome.
        #[allow(clippy::too_many_arguments)]
        pub fn span(
            &mut self,
            a: i64,
            b: i64,
            phase: &str,
            event: &str,
            binding: Binding,
            outcome: Outcome,
            data: Data,
        ) -> SpanId {
            self.spans += 1;
            let span = format!("{}-s{}", self.invocation, self.spans);
            let mut begin = EventInput::interval(phase, event, binding.clone()).with_data(data);
            begin.span_id = Some(span.clone());
            self.push(a, begin.clone());
            let mut end = begin;
            end.edge = Edge::End;
            end.outcome = Some(outcome);
            end.data = Data::new();
            self.push(b, end);
            span
        }

        pub fn pass(
            &mut self,
            a: i64,
            b: i64,
            phase: &str,
            event: &str,
            binding: Binding,
        ) -> SpanId {
            self.span(a, b, phase, event, binding, Outcome::Succeeded, Data::new())
        }

        pub fn role(&mut self, a: i64, b: i64, asset: &str, kit: Option<&str>, role: &str) {
            let mut bnd = Binding::asset(asset);
            bnd.kit_id = kit.map(str::to_string);
            let mut d = Data::new();
            d.insert("role".into(), role.into());
            self.span(a, b, "collect", "hosted.step", bnd, Outcome::Succeeded, d);
        }

        pub fn ledger(&self) -> Ledger {
            ledger_of(&self.events)
        }
    }

    /// An in-memory ledger whose final checkpoint is verified.
    pub fn ledger_of(events: &[Event]) -> Ledger {
        let mut l = Ledger {
            complete: true,
            ..Default::default()
        };
        let file = std::path::PathBuf::from("mem/timings.jsonl");
        for (i, e) in events.iter().enumerate() {
            l.origins
                .entry(e.event_id.clone())
                .or_default()
                .push((file.clone(), i as u64 + 1));
            if e.name() == "ledger.checkpoint" {
                l.verified_checkpoints.insert(e.event_id.clone());
            }
            l.events.push(e.clone());
        }
        l.paths.push(file);
        l
    }

    pub fn host(check: &str, inv: &ExpectedPath) -> Binding {
        let mut b = Binding::check(check);
        b.host_id = Some(if inv.check_hosts[check] == "ssh" {
            "kvm".into()
        } else {
            "mac".into()
        });
        b.asset_sha256 = Some(asset_sha(&inv.check_assets[check]));
        b.kit_metadata_sha256 = Some(format!("kit-{check}"));
        b
    }

    /// The synthetic digest of an asset's validated bytes.
    pub fn asset_sha(asset: &str) -> String {
        format!("sha-{asset}")
    }

    /// One executed hosted job with its API queue record (queued at `q`).
    pub fn job(tr: &mut Trace, q: i64, a: i64, b: i64, binding: Binding) {
        tr.instant(q, "collect", "hosted.job.queued", binding.clone());
        tr.pass(q, a, "collect", "hosted.job.queue", binding.clone());
        tr.pass(a, b, "collect", "hosted.job", binding);
    }

    /// A hosted job binding with run, attempt and job identity.
    pub fn job_binding(asset: Option<&str>, role: &str, run: u64, id: u64) -> Binding {
        Binding {
            job_role: Some(role.into()),
            run_id: Some(run),
            run_attempt: Some(1),
            job_id: Some(id),
            ..asset.map(Binding::asset).unwrap_or_default()
        }
    }

    /// Lifecycle up to the start of hosted work: decision at 0, invocation
    /// at 5, admission 10–20, pin/push/dispatch.
    pub fn opening(tr: &mut Trace, inv: &ExpectedPath) {
        tr.push(
            0,
            EventInput::instant("admission", "decision").datum("decision_source", "DECIDED_AT"),
        );
        let mut b = EventInput::interval("invocation", "invocation", Binding::default());
        b.span_id = Some(format!("{}-inv", tr.invocation));
        tr.push(5, b);
        tr.instant(5, "admission", "sample.context", Binding::default());
        tr.instant(9, "admission", "attempt.opened", Binding::default());
        let admission = tr.pass(10, 20, "admission", "admission", Binding::default());
        if inv.selection == SbxSelection::LinuxSelected {
            match tr.export {
                ExportFixture::Bound => {
                    export_admission(tr, Some(&admission), 12, 18, Outcome::Succeeded)
                }
                ExportFixture::Failed => {
                    export_admission(tr, Some(&admission), 12, 18, Outcome::Failed)
                }
                ExportFixture::Unbound => export_admission(tr, None, 12, 18, Outcome::Succeeded),
                ExportFixture::Absent => {}
            }
        }
        tr.push(
            21,
            EventInput::instant("pin", "attempt.pinned").datum("inventory", json!(inv)),
        );
        tr.pass(21, 22, "pin", "phase", Binding::default());
        tr.pass(22, 23, "push", "phase", Binding::default());
    }

    /// The Linux disposable export, timed under `admission` as the
    /// controller emits it (`runtime_smoke::admit`).
    pub fn export_admission(
        tr: &mut Trace,
        admission: Option<&SpanId>,
        a: i64,
        b: i64,
        outcome: Outcome,
    ) {
        use crate::manifest::release_policy::SBX_SMOKE_LINUX;
        tr.spans += 1;
        let span = format!("{}-s{}-export", tr.invocation, tr.spans);
        let mut begin =
            EventInput::interval("admission", "admission.sbx-export", Binding::default())
                .datum("obligation", SBX_SMOKE_LINUX)
                .datum("destination", "build@kvm1");
        begin.span_id = Some(span);
        begin.parent_span_id = admission.cloned();
        tr.push(a, begin.clone());
        let mut end = begin;
        end.edge = Edge::End;
        end.outcome = Some(outcome);
        end.data = Data::new();
        tr.push(b, end);
    }

    pub fn close_invocation(tr: &mut Trace, at: i64, outcome: Outcome) {
        let mut e = EventInput::interval("invocation", "invocation", Binding::default());
        e.edge = Edge::End;
        e.span_id = Some(format!("{}-inv", tr.invocation));
        e.outcome = Some(outcome);
        tr.push(at, e);
    }

    pub fn checkpoint(tr: &mut Trace, at: i64) {
        tr.push(
            at,
            EventInput::instant("measurement", "ledger.checkpoint").datum("loss_count", 0),
        );
    }

    /// A complete synthetic verified release (synthetic seconds).
    /// Hosted: dispatch 23–25, produce 30–600 (macOS slower: 30–900),
    /// validate after produce, inputs released; checks on two hosts;
    /// seal, confirm, land, tag, publish, verify, receipt.
    pub fn verified(selection: SbxSelection) -> Trace {
        verified_with(selection, 0)
    }

    /// Like `verified`, with every Linux-host check started `linux_delay` s later.
    pub fn verified_with(selection: SbxSelection, linux_delay: i64) -> Trace {
        verified_full(selection, linux_delay, ExportFixture::Bound)
    }

    /// Like `verified_with`, with the given Linux export admission.
    pub fn verified_full(
        selection: SbxSelection,
        linux_delay: i64,
        export: ExportFixture,
    ) -> Trace {
        let inv = inventory(selection);
        let mut tr = Trace::new(selection, Condition::Cold);
        tr.export = export;
        opening(&mut tr, &inv);
        tr.pass(23, 30, "dispatch", "phase", Binding::default());
        let ci = Binding {
            job_role: Some("ci".into()),
            ..Default::default()
        };
        tr.pass(23, 24, "dispatch", "hosted.dispatch", ci.clone());
        job(&mut tr, 30, 40, 700, job_binding(None, "ci", 1, 1));
        let mut released = BTreeMap::new();
        let mut cursor = 0; // controller collection is serial
        for (n, asset) in inv.assets.iter().enumerate() {
            let n = n as i64;
            tr.pass(
                24 + n / 2,
                25 + n / 2,
                "dispatch",
                "hosted.dispatch",
                Binding::asset(asset),
            );
            let slow = asset.contains("macos");
            let produce_end = if slow { 800 } else { 500 };
            let run = 100 + n as u64;
            job(
                &mut tr,
                26,
                35,
                produce_end,
                job_binding(Some(asset), "produce", run, run * 10),
            );
            for role in PRODUCE_ROLES {
                tr.role(40, 300, asset, None, role);
            }
            for kit in inv.kits.get(asset).into_iter().flatten() {
                let roles = if inv.primary_kits.get(asset) == Some(kit) {
                    PRIMARY_KIT_ROLES
                } else {
                    ADDITIONAL_KIT_ROLES
                };
                for role in roles {
                    tr.role(300, 400, asset, Some(kit), role);
                }
            }
            let v = job_binding(Some(asset), "validate", run, run * 10 + 1);
            let validate_end = produce_end + 60;
            tr.pass(
                produce_end - 1,
                produce_end,
                "collect",
                "hosted.job.dependency-wait",
                v.clone(),
            );
            job(&mut tr, produce_end, produce_end + 10, validate_end, v);
            for role in VALIDATE_ROLES {
                tr.role(produce_end + 15, validate_end - 5, asset, None, role);
            }
            let start = cursor.max(validate_end + 1);
            for (i, name) in [
                "artifact.download",
                "artifact.hash",
                "artifact.authenticate",
                "artifact.record-verify",
            ]
            .iter()
            .enumerate()
            {
                tr.pass(
                    start + i as i64,
                    start + i as i64 + 1,
                    "collect",
                    name,
                    Binding::asset(asset),
                );
            }
            let mut end = start + 4;
            for kit in inv.kits.get(asset).into_iter().flatten() {
                let mut k = Binding::asset(asset);
                k.kit_id = Some(kit.clone());
                for name in [
                    "artifact.download",
                    "artifact.authenticate",
                    "artifact.unpack",
                ] {
                    tr.pass(end, end + 1, "collect", name, k.clone());
                    end += 1;
                }
            }
            let available = Binding {
                asset_sha256: Some(asset_sha(asset)),
                ..Binding::asset(asset)
            };
            tr.instant(end, "collect", "artifact.available", available);
            tr.instant(
                end,
                "collect",
                "asset.inputs-released",
                Binding::asset(asset),
            );
            released.insert(asset.clone(), end);
            cursor = end + 1;
        }
        // Checks: two slots per host; Linux SBX after Docker.
        let mut schedule: Vec<(String, i64, i64, &str)> = Vec::new();
        for check in &inv.checks {
            let ready = released[&inv.check_assets[check]];
            let (a, b, slot) = match check.as_str() {
                "native.macos-arm64" => (ready, ready + 40, "0"),
                "native.macos-arm64-apple" => (ready, ready + 60, "1"),
                "sbx.macos-arm64" => (ready + 40, ready + 80, "0"),
                "native.linux-x64-docker" => (ready, ready + 60, "0"),
                "native.linux-x64" => (ready, ready + 80, "1"),
                "sbx.linux-x64" => (ready + 60, ready + 90, "0"),
                other => panic!("{other}"),
            };
            let shift = if inv.check_hosts[check] == "ssh" {
                linux_delay
            } else {
                0
            };
            let (a, b) = (a + shift, b + shift);
            schedule.push((check.clone(), a, b, slot));
        }
        let mut barrier = 0;
        for (check, a, b, slot) in &schedule {
            let ready = released[&inv.check_assets[check]];
            let bnd = host(check, &inv);
            tr.instant(ready, "native", "check.inputs-ready", bnd.clone());
            if inv.check_dependencies.contains_key(check) {
                tr.pass(ready, *a, "native", "check.dependency-wait", bnd.clone());
            }
            tr.pass(ready, *a, "native", "check.slot-wait", bnd.clone());
            tr.spans += 1;
            let span = format!("{}-s{}", tr.invocation, tr.spans);
            let mut cb = EventInput::interval("native", "check", bnd.clone()).with_lane(slot);
            cb.span_id = Some(span.clone());
            tr.push(*a, cb.clone());
            cb.edge = Edge::End;
            cb.outcome = Some(Outcome::Succeeded);
            tr.push(*b, cb);
            let pk = |tr: &mut Trace, x: i64, y: i64, name: &str| {
                tr.spans += 1;
                let id = format!("{}-s{}", tr.invocation, tr.spans);
                let mut bi =
                    EventInput::interval("native", name, bnd.clone()).with_parent(Some(&span));
                bi.span_id = Some(id);
                tr.push(x, bi.clone());
                bi.edge = Edge::End;
                bi.outcome = Some(Outcome::Succeeded);
                tr.push(y, bi);
            };
            tr.instant(*a + 1, "native", "check.start", bnd.clone());
            pk(&mut tr, *a + 1, *a + 10, "check.ready");
            pk(&mut tr, *a + 10, *b - 5, "check.run");
            pk(&mut tr, *b - 5, *b - 2, "check.cleanup");
            pk(&mut tr, *b - 2, *b, "check.result");
            tr.instant(*b, "native", "check.slot-released", bnd.clone());
            barrier = barrier.max(*b);
        }
        tr.pass(30, barrier + 1, "collect", "phase", Binding::default());
        tr.pass(
            barrier + 1,
            barrier + 2,
            "native",
            "phase",
            Binding::default(),
        );
        let s0 = barrier + 2;
        tr.pass(s0, s0 + 100, "seal", "phase", Binding::default());
        for name in ["seal.policy", "seal.generate", "seal.draft-api"] {
            tr.pass(s0 + 1, s0 + 2, "seal", name, Binding::default());
        }
        for why in ["sbx-raw-results", "hosted-records", "native-results"] {
            let mut d = Data::new();
            d.insert("reason".into(), why.into());
            tr.span(
                s0 + 1,
                s0 + 2,
                "seal",
                "seal.reauthenticate",
                Binding::default(),
                Outcome::Succeeded,
                d,
            );
        }
        let natives = inv.kits.values().flatten().collect::<Vec<_>>();
        for check in inv.checks.iter().filter(|c| !natives.contains(c)) {
            tr.pass(
                s0 + 1,
                s0 + 2,
                "seal",
                "seal.sbx-identity",
                Binding::check(check),
            );
        }
        for file in &inv.sealed_files {
            for name in ["seal.hash", "seal.reconcile-file", "seal.readback"] {
                tr.pass(s0 + 3, s0 + 4, "seal", name, Binding::asset(file));
            }
        }
        let sealed = Binding {
            seal_sha256: Some("seal-digest".into()),
            ..Default::default()
        };
        tr.pass(s0 + 90, s0 + 99, "seal", "seal.freeze", sealed.clone());
        let c0 = s0 + 100;
        tr.pass(c0, c0 + 30, "confirm", "phase", Binding::default());
        tr.pass(
            c0 + 1,
            c0 + 29,
            "confirm",
            "confirm.prompt",
            Binding::default(),
        );
        tr.pass(c0 + 30, c0 + 31, "land", "phase", Binding::default());
        tr.pass(c0 + 30, c0 + 31, "land", "publish.land", Binding::default());
        tr.pass(c0 + 31, c0 + 32, "tag", "phase", Binding::default());
        tr.pass(c0 + 31, c0 + 32, "tag", "publish.tag", Binding::default());
        tr.pass(c0 + 32, c0 + 33, "publish", "phase", Binding::default());
        tr.pass(
            c0 + 32,
            c0 + 33,
            "publish",
            "publish.promote",
            Binding::default(),
        );
        let v0 = c0 + 33;
        for file in &inv.sealed_files {
            for name in ["verify.public-download", "verify.hash"] {
                tr.pass(v0 + 1, v0 + 2, "verify", name, Binding::asset(file));
            }
        }
        for asset in &inv.assets {
            tr.pass(
                v0 + 2,
                v0 + 3,
                "verify",
                "verify.attestation",
                Binding::asset(asset),
            );
        }
        for name in [
            "verify.checksums",
            "verify.identity",
            "verify.receipt-write",
        ] {
            tr.pass(v0 + 3, v0 + 4, "verify", name, Binding::default());
        }
        tr.instant(
            v0 + 5,
            "verify",
            "receipt.created",
            Binding {
                receipt_sha256: Some("receipt-digest".into()),
                ..sealed
            },
        );
        tr.pass(v0, v0 + 6, "verify", "phase", Binding::default());
        close_invocation(&mut tr, v0 + 7, Outcome::Succeeded);
        checkpoint(&mut tr, v0 + 8);
        tr
    }

    pub fn finish_at(tr: &Trace) -> i64 {
        let at = tr
            .events
            .iter()
            .find(|e| e.name() == "receipt.created")
            .unwrap()
            .at()
            .unwrap();
        (at - t(0)).num_seconds()
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;
    use awman_test_support::TestSandbox;

    fn one(l: &Ledger) -> ValidatedSample {
        let v = validate(l, &ValidationOptions::default());
        assert_eq!(
            v.samples.len(),
            1,
            "{:?}",
            v.samples.iter().map(|s| &s.sample_id).collect::<Vec<_>>()
        );
        v.samples.into_iter().next().unwrap()
    }

    fn codes(s: &ValidatedSample) -> BTreeSet<String> {
        s.reasons.iter().map(|d| d.code.clone()).collect()
    }

    /// Re-number so only the semantic change remains, then validate.
    fn renumbered(mut tr: Trace) -> ValidatedSample {
        for (n, e) in tr.events.iter_mut().enumerate() {
            e.sequence = n as u64;
            e.event_id = format!("I1-{n:06}");
        }
        one(&tr.ledger())
    }

    fn says(s: &ValidatedSample, needle: &str) -> bool {
        s.reasons.iter().any(|d| d.message.contains(needle))
    }

    #[test]
    fn each_conditional_substep_is_required_when_its_path_executed() {
        for (name, needle) in [
            ("seal.draft-api", "seal.draft-api"),
            ("seal.sbx-identity", "seal.sbx-identity sbx.macos-arm64"),
            ("hosted.job.queued", "hosted.job.queued"),
            ("hosted.job.queue", "hosted.job.queue"),
            ("hosted.job.dependency-wait", "hosted.job.dependency-wait"),
        ] {
            let mut tr = verified(SbxSelection::MacOnly);
            tr.events.retain(|e| e.name() != name);
            let s = renumbered(tr);
            assert_eq!(s.breakdown, Verdict::Incomplete, "{name}");
            assert!(says(&s, needle), "{name}: {:#?}", s.reasons);
        }
        // Every re-authentication group, not any one of them.
        let mut tr = verified(SbxSelection::MacOnly);
        let span = tr
            .events
            .iter()
            .find(|e| {
                e.name() == "seal.reauthenticate"
                    && e.input.data.get("reason") == Some(&"hosted-records".into())
            })
            .and_then(|e| e.input.span_id.clone());
        tr.events.retain(|e| e.input.span_id != span);
        let s = renumbered(tr);
        assert!(says(&s, "seal.reauthenticate hosted-records"));
        // A file reported uploaded needs its timed upload.
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "seal.reconcile-file" && e.input.edge == Edge::Begin {
                e.input.data.insert("disposition".into(), "uploaded".into());
            }
        }
        let s = renumbered(tr);
        assert!(says(&s, "seal.upload"), "{:#?}", s.reasons);
    }

    #[test]
    fn missing_identity_is_incomplete_and_contradictory_identity_is_invalid() {
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "hosted.job" {
                e.input.binding.job_id = None;
            }
            if e.name() == "receipt.created" {
                e.input.binding.receipt_sha256 = None;
            }
            if e.name() == "check" {
                e.input.binding.kit_metadata_sha256 = None;
            }
        }
        let s = renumbered(tr);
        assert_eq!(s.breakdown, Verdict::Incomplete);
        for needle in [
            "lacks job_id",
            "lacks receipt_sha256",
            "lacks kit_metadata_sha256",
        ] {
            assert!(says(&s, needle), "{needle}: {:#?}", s.reasons);
        }
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "check"
                && e.input.binding.check_id.as_deref() == Some("native.macos-arm64")
            {
                e.input.binding.asset_sha256 = Some("other-bytes".into());
            }
        }
        let s = renumbered(tr);
        assert_eq!(s.breakdown, Verdict::Invalid, "{:#?}", s.reasons);
        assert!(says(&s, "other than the validated artifact"));
    }

    #[test]
    fn verification_recorded_after_the_receipt_cannot_support_it() {
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "verify.public-download" {
                let at =
                    e.input.stamp.as_ref().unwrap().at.unwrap() + awman_time::Duration::seconds(60);
                e.input.stamp.as_mut().unwrap().at = Some(at);
                e.observed_at = at;
            }
        }
        let s = renumbered(tr);
        assert_eq!(s.breakdown, Verdict::Incomplete);
        assert!(says(&s, "verify.public-download"), "{:#?}", s.reasons);
    }

    #[test]
    fn a_failed_cleanup_under_a_succeeded_check_is_never_complete() {
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "check.cleanup"
                && e.input.edge == Edge::End
                && e.input.binding.check_id.as_deref() == Some("native.macos-arm64")
            {
                e.input.outcome = Some(Outcome::Failed);
            }
        }
        let s = renumbered(tr);
        assert_eq!(s.breakdown, Verdict::Incomplete);
        assert!(says(&s, "succeeded with a non-successful check.cleanup"));
    }

    #[test]
    fn a_check_reuse_exempts_only_when_it_resolves_to_a_successful_original() {
        let target = "sbx.macos-arm64";
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events.retain(|e| {
            !(e.name().starts_with("check") && e.input.binding.check_id.as_deref() == Some(target))
        });
        tr.push(
            2_000,
            EventInput::reuse("native", "check.reuse", Binding::check(target))
                .datum("reused_from_event_id", "DOES-NOT-EXIST"),
        );
        let s = renumbered(tr);
        assert_eq!(s.breakdown, Verdict::Incomplete);
        assert!(says(&s, "original not recorded"));
        assert!(says(&s, &format!("check {target} (passed)")));
    }

    #[test]
    fn same_clock_operation_cost_uses_the_monotonic_delta() {
        let mut tr = verified(SbxSelection::MacOnly);
        let span = tr
            .events
            .iter()
            .find(|e| e.name() == "check.run")
            .and_then(|e| e.input.span_id.clone());
        let run = tr
            .events
            .iter()
            .filter(|e| e.input.span_id == span)
            .filter_map(|e| e.at())
            .collect::<Vec<_>>();
        let wall = (run[1] - run[0]).num_milliseconds() as u64;
        // A 1 s slew: within tolerance, so no discontinuity, but the cost
        // reported is the monotonic one.
        let mono = wall - 1_000;
        for e in tr.events.iter_mut().filter(|e| e.input.span_id == span) {
            let st = e.input.stamp.as_mut().unwrap();
            st.clock_id = "same".into();
            st.monotonic_ns = Some(if e.input.edge == Edge::Begin {
                0
            } else {
                mono * 1_000_000
            });
        }
        let s = one(&tr.ledger());
        assert!(!s.has_reason(reason::CLOCK_DISCONTINUITY));
        let iv = s
            .intervals
            .iter()
            .find(|i| Some(&i.span_id) == span.as_ref())
            .unwrap();
        assert_eq!(iv.duration_ms(), Some(mono));
    }

    #[test]
    fn a_fully_instrumented_verified_release_is_complete_and_eligible() {
        for sel in [SbxSelection::MacOnly, SbxSelection::LinuxSelected] {
            let s = one(&verified(sel).ledger());
            assert_eq!(s.outcome, SampleOutcome::Verified);
            assert_eq!(s.breakdown, Verdict::Complete, "{sel:?} {:#?}", s.reasons);
            assert!(s.endpoint_valid && s.percentile_eligible, "{sel:?}");
            assert_eq!(s.cohort.selection, sel);
        }
    }

    #[test]
    fn a_controller_event_cannot_disguise_its_missing_invocation_as_preparation() {
        let mut tr = verified(SbxSelection::MacOnly);
        tr.invocation = format!("prep-{}", tr.sample);
        tr.push(1, EventInput::instant("admission", "attempt.opened"));
        let s = renumbered(tr);
        assert!(s.reasons.iter().any(
            |r| r.code == reason::REQUIRED_EVENT_MISSING && r.message.contains("has no begin")
        ));
    }

    #[test]
    fn an_explicit_unacquired_attempt_does_not_invent_a_queue_interval() {
        let mut tr = verified(SbxSelection::MacOnly);
        let mut binding = tr
            .events
            .iter()
            .find(|event| event.name() == "hosted.job.queue")
            .unwrap()
            .input
            .binding
            .clone();
        binding.run_attempt = Some(binding.run_attempt.unwrap_or(0) + 1);
        tr.span(
            60,
            61,
            "hosted",
            "hosted.job",
            binding.clone(),
            Outcome::Blocked,
            Data::new(),
        );
        tr.push(
            60,
            EventInput::instant("hosted", "hosted.job.unacquired").with_binding(binding.clone()),
        );
        tr.push(
            59,
            EventInput::instant("hosted", "hosted.job.queued").with_binding(binding.clone()),
        );
        tr.push(
            62,
            EventInput::instant("hosted", "hosted.retry").with_binding(binding),
        );
        let sample = renumbered(tr);
        assert_eq!(sample.outcome, SampleOutcome::Verified);
        assert!(
            sample.breakdown == Verdict::Complete,
            "{:#?}",
            sample.reasons
        );
        assert!(sample.percentile_eligible);
    }

    #[test]
    fn first_invocation_decision_never_yields_decision_to_publication_eligibility() {
        let s = TestSandbox::named("release::timing::first-invocation-decision");
        let mut ledger = verified(SbxSelection::MacOnly).ledger();
        let version = "v1.2.3";
        ledger
            .events
            .iter_mut()
            .find(|e| e.name() == "decision")
            .unwrap()
            .input
            .binding
            .version = Some(version.into());
        let root = s.root();
        let decisions = root.join("decisions");
        std::fs::create_dir_all(&decisions).unwrap();
        let decision = ledger
            .events
            .iter()
            .find(|e| e.name() == "decision")
            .unwrap()
            .at()
            .unwrap();
        std::fs::write(
            decisions.join(format!("production-{version}.json")),
            serde_json::json!({
                "schema": 1,
                "version": version,
                "decided_at_raw": decision.to_rfc3339(),
                "decided_at": decision,
                "recorded_at": decision,
                "source": "first-invocation",
                "sample_id": ledger.events[0].sample_id,
                "head": null,
                "mode": "production"
            })
            .to_string(),
        )
        .unwrap();
        ledger.paths = vec![root.join("attempt/timings.jsonl")];
        let sample = one(&ledger);
        assert_eq!(sample.outcome, SampleOutcome::Verified);
        assert!(!sample.endpoint_valid && !sample.percentile_eligible);
        assert!(sample.decision.is_none());
        assert!(codes(&sample).contains(reason::SOURCE_TIME_MISSING));
    }

    /// A Linux-selected sample is complete only with a successful export
    /// admission bound inside an admission interval. Missing, failed or
    /// unbound export timing makes the breakdown incomplete; it never changes
    /// release validity. A Mac-only sample never needs it.
    #[test]
    fn a_linux_selected_sample_needs_its_bound_export_admission() {
        for export in [
            ExportFixture::Absent,
            ExportFixture::Failed,
            ExportFixture::Unbound,
        ] {
            let s = one(&verified_full(SbxSelection::LinuxSelected, 0, export).ledger());
            assert_eq!(s.outcome, SampleOutcome::Verified, "{export:?}");
            assert!(s.endpoint_valid, "{export:?}");
            assert_ne!(s.breakdown, Verdict::Complete, "{export:?}");
            assert!(!s.percentile_eligible, "{export:?}");
            assert!(
                s.reasons
                    .iter()
                    .any(|r| r.code == reason::REQUIRED_EVENT_MISSING
                        && r.message.contains("admission.sbx-export")),
                "{export:?} {:#?}",
                s.reasons
            );
        }
        let mac = one(&verified_full(SbxSelection::MacOnly, 0, ExportFixture::Absent).ledger());
        assert_eq!(mac.breakdown, Verdict::Complete, "{:#?}", mac.reasons);
    }

    #[test]
    fn mac_only_and_linux_selected_samples_are_never_pooled() {
        let mac = one(&verified(SbxSelection::MacOnly).ledger());
        let linux = one(&verified(SbxSelection::LinuxSelected).ledger());
        assert_ne!(
            mac.cohort, linux.cohort,
            "the selection is in the cohort key"
        );
        // The pinned inventories differ by exactly the Linux SBX obligation
        // and its Docker dependency.
        let m = inventory(SbxSelection::MacOnly);
        let l = inventory(SbxSelection::LinuxSelected);
        assert_eq!((m.checks.len(), l.checks.len()), (5, 6));
        assert!(!m.checks.iter().any(|c| c == "sbx.linux-x64"));
        assert!(
            m.check_dependencies.is_empty(),
            "{:?}",
            m.check_dependencies
        );
        assert_eq!(
            l.check_dependencies.get("sbx.linux-x64"),
            Some(&vec!["native.linux-x64-docker".to_string()])
        );
        assert_eq!(l.check_hosts["sbx.linux-x64"], "ssh");
        assert_eq!(l.check_assets["sbx.linux-x64"], "awman-linux-amd64");
    }

    #[test]
    fn a_historical_requirement_set_is_never_relabelled_as_current() {
        // A ledger pinned under an older requirement set keeps its identity:
        // its inventory is not trusted as current-policy and it never shares a
        // cohort with a current sample of the same selection.
        let current = one(&verified(SbxSelection::LinuxSelected).ledger());
        let mut tr = verified(SbxSelection::LinuxSelected);
        for e in &mut tr.events {
            e.context.requirement_set = "release-current-v1".into();
            if e.name() == "attempt.pinned" {
                let mut inv = inventory(SbxSelection::LinuxSelected);
                inv.requirement_set = "release-current-v1".into();
                e.input
                    .data
                    .insert("inventory".into(), serde_json::to_value(inv).unwrap());
            }
        }
        let legacy = one(&tr.ledger());
        assert_eq!(legacy.cohort.requirement_set, "release-current-v1");
        assert_ne!(legacy.cohort, current.cohort);
        assert_ne!(legacy.breakdown, Verdict::Complete, "{:#?}", legacy.reasons);
        assert!(!legacy.percentile_eligible);
    }

    #[test]
    fn a_missing_required_event_makes_the_breakdown_incomplete_but_keeps_the_endpoint() {
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events.retain(|e| {
            !(e.name() == "check.cleanup"
                && e.input.binding.check_id.as_deref() == Some("sbx.macos-arm64"))
        });
        // Re-number so only the semantic gap remains.
        for (n, e) in tr.events.iter_mut().enumerate() {
            e.sequence = n as u64;
            e.event_id = format!("I1-{n:06}");
        }
        let s = one(&tr.ledger());
        assert_eq!(s.breakdown, Verdict::Incomplete);
        assert!(
            s.reasons
                .iter()
                .any(|d| d.message == "check.cleanup sbx.macos-arm64"),
            "{:#?}",
            s.reasons
        );
        assert!(
            s.endpoint_valid,
            "a verified release keeps truthful endpoints"
        );
        assert!(!s.percentile_eligible);
    }

    #[test]
    fn a_dropped_line_is_a_sequence_gap() {
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events.remove(30);
        let s = one(&tr.ledger());
        assert!(codes(&s).contains(reason::LEDGER_TRUNCATED));
        assert_ne!(s.breakdown, Verdict::Complete);
    }

    #[test]
    fn out_of_order_arrival_is_accepted_but_reversed_or_skewed_time_is_not() {
        // Late-imported API job timestamps in file order are normal.
        let mut tr = verified(SbxSelection::MacOnly);
        let mut ledger = tr.ledger();
        ledger.events.reverse();
        assert_eq!(one(&ledger).breakdown, Verdict::Complete);
        // An end before its begin beyond resolution is invalid.
        let i = tr
            .events
            .iter()
            .position(|e| e.name() == "seal.freeze" && e.input.edge == Edge::End)
            .unwrap();
        tr.events[i].input.stamp.as_mut().unwrap().at = Some(t(10));
        let s = one(&tr.ledger());
        assert_eq!(s.breakdown, Verdict::Invalid);
        assert!(codes(&s).contains(reason::SPAN_CONFLICT));
        // A sub-resolution inversion is normalized with a note.
        let mut tr = verified(SbxSelection::MacOnly);
        let i = tr
            .events
            .iter()
            .position(|e| e.name() == "seal.freeze" && e.input.edge == Edge::End)
            .unwrap();
        let begin = tr.events[i - 1].at().unwrap();
        let st = tr.events[i].input.stamp.as_mut().unwrap();
        st.at = Some(begin - awman_time::Duration::milliseconds(400));
        st.precision_ms = 1_000;
        let s = one(&tr.ledger());
        assert!(codes(&s).contains(reason::NORMALIZED_WITHIN_RESOLUTION));
        assert_eq!(s.breakdown, Verdict::Complete, "{:#?}", s.reasons);
        // A host clock 6 s ahead of the controller is skew.
        let mut tr = verified(SbxSelection::MacOnly);
        let i = tr
            .events
            .iter()
            .position(|e| e.name() == "check.ready")
            .unwrap();
        let ahead = tr.events[i].observed_at + awman_time::Duration::seconds(6);
        let st = tr.events[i].input.stamp.as_mut().unwrap();
        st.at = Some(ahead);
        st.source = Source::HostReported;
        let s = one(&tr.ledger());
        assert!(codes(&s).contains(reason::CLOCK_SKEW));
        assert!(!s.endpoint_valid && s.breakdown == Verdict::Invalid);
    }

    #[test]
    fn same_clock_wall_and_monotonic_disagreement_is_a_discontinuity() {
        let mut tr = verified(SbxSelection::MacOnly);
        let i = tr
            .events
            .iter()
            .position(|e| e.name() == "seal.freeze")
            .unwrap();
        tr.events[i].input.stamp.as_mut().unwrap().monotonic_ns = Some(0);
        // 9 s of wall time but 1 s of monotonic time.
        tr.events[i + 1].input.stamp.as_mut().unwrap().monotonic_ns = Some(1_000_000_000);
        assert!(codes(&one(&tr.ledger())).contains(reason::CLOCK_DISCONTINUITY));
    }

    #[test]
    fn a_failed_attempt_is_never_a_success_and_has_no_finish() {
        let inv = inventory(SbxSelection::MacOnly);
        let mut tr = Trace::new(SbxSelection::MacOnly, Condition::Warm);
        opening(&mut tr, &inv);
        tr.span(
            23,
            40,
            "dispatch",
            "phase",
            Binding::default(),
            Outcome::Failed,
            Data::new(),
        );
        tr.push(
            40,
            EventInput::instant("dispatch", "attempt.stop")
                .with_outcome(Outcome::Failed)
                .with_reason("build-failed"),
        );
        // A spurious finish in a failed lineage does not exist here, and the
        // complete failure trace still is not a complete success sample.
        close_invocation(&mut tr, 41, Outcome::Failed);
        checkpoint(&mut tr, 42);
        let s = one(&tr.ledger());
        assert_eq!(s.outcome, SampleOutcome::Failed);
        assert!(s.finish.is_none() && !s.endpoint_valid && !s.percentile_eligible);
        assert_eq!(s.attempts[0].outcome, Outcome::Failed);
    }

    #[test]
    fn interrupted_then_resumed_lineage_keeps_the_original_clock_and_flags_unknown_stop() {
        let mut tr = verified(SbxSelection::MacOnly);
        // Split: invocation I1 hard-killed after dispatch (no end), I2
        // resumes. Events after 30 s move to I2.
        let cut = tr
            .events
            .iter()
            .position(|e| e.at().unwrap() > t(30) && e.name() != "invocation")
            .unwrap();
        let mut seq2 = 0;
        let mut seq1 = 0;
        let mut out = Vec::new();
        for (i, mut e) in tr.events.drain(..).enumerate() {
            if e.name() == "invocation" && e.input.edge == Edge::End {
                continue;
            }
            if i >= cut {
                e.invocation_id = "I2".into();
                e.sequence = seq2;
                e.event_id = format!("I2-{seq2:06}");
                seq2 += 1;
            } else {
                e.sequence = seq1;
                e.event_id = format!("I1-{seq1:06}");
                seq1 += 1;
            }
            out.push(e);
        }
        tr.events = out;
        tr.invocation = "I2".into();
        tr.seq.insert("I2".into(), seq2);
        let mut b = EventInput::interval("invocation", "invocation", Binding::default());
        b.span_id = Some("I2-inv".into());
        tr.push(31, b);
        tr.instant(31, "preflight", "attempt.resumed", Binding::default());
        close_invocation(&mut tr, 2000, Outcome::Succeeded);
        checkpoint(&mut tr, 2001);
        let s = one(&tr.ledger());
        assert_eq!(s.outcome, SampleOutcome::Verified);
        assert_eq!(s.decision, Some(t(0)), "no clock reset on resume");
        assert_eq!(s.invocations.len(), 2);
        assert!(codes(&s).contains(reason::INTERRUPTED_OPEN_INVOCATION));
        assert!(s.has_reason(reason::SPAN_UNCLOSED));
        assert!(
            s.endpoint_valid && !s.percentile_eligible,
            "strictly excluded, but in the denominator"
        );
        assert_eq!(s.attempts[0].stops.len(), 1);
    }

    #[test]
    fn a_superseded_attempt_never_counts_and_the_lineage_keeps_its_decision() {
        let inv = inventory(SbxSelection::MacOnly);
        let mut old = Trace::new(SbxSelection::MacOnly, Condition::Cold);
        opening(&mut old, &inv);
        // A spurious finish in the old attempt.
        old.instant(25, "verify", "receipt.created", Binding::default());
        old.push(
            26,
            EventInput::instant("preflight", "attempt.superseded")
                .datum("successor_attempt_id", "A2"),
        );
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            e.attempt_id = "A2".into();
            e.supersedes_attempt_id = Some("A1".into());
            e.invocation_id = "I2".into();
            e.event_id = e.event_id.replace("I1-", "I2-");
            if e.name() == "decision" {
                e.input.stamp.as_mut().unwrap().at = Some(t(0));
            }
        }
        let mut all = old.events.clone();
        all.extend(tr.events.clone());
        let s = one(&ledger_of(&all));
        assert_eq!(s.outcome, SampleOutcome::Verified);
        assert_eq!(s.final_attempt.as_deref(), Some("A2"));
        assert_eq!(
            s.attempts.iter().find(|a| a.id == "A1").unwrap().outcome,
            Outcome::Superseded
        );
        assert!(codes(&s).contains(reason::SUPERSEDED_ATTEMPT));
        assert_eq!(s.decision, Some(t(0)));
        // A successor changing the SBX selection makes the lineage mixed.
        for e in &mut all {
            if e.attempt_id == "A2" {
                e.context.selection = SbxSelection::LinuxSelected;
            }
        }
        let s = one(&ledger_of(&all));
        assert_eq!(s.cohort.selection, SbxSelection::Mixed);
        assert!(!s.percentile_eligible);
        // A changed DECIDED_AT is rejected for measurement.
        let i = all
            .iter()
            .position(|e| e.name() == "decision" && e.attempt_id == "A2")
            .unwrap();
        all[i].input.stamp.as_mut().unwrap().at = Some(t(3));
        assert!(codes(&one(&ledger_of(&all))).contains(reason::DECISION_CHANGED));
    }

    #[test]
    fn unattached_refusals_and_provisional_lines_are_attributed_explicitly() {
        let mut tr = Trace::new(SbxSelection::Unknown, Condition::Unknown);
        tr.sample = String::new();
        tr.attempt = String::new();
        let mut b = EventInput::interval("invocation", "invocation", Binding::default());
        b.span_id = Some("I1-inv".into());
        tr.push(0, b);
        close_invocation(&mut tr, 1, Outcome::Blocked);
        let s = one(&tr.ledger());
        assert_eq!(s.sample_id, "unattached:I1");
        assert_eq!(s.outcome, SampleOutcome::Blocked);
        // Attachment later in the same invocation adopts the early lines.
        let mut tr = verified(SbxSelection::MacOnly);
        for e in tr.events.iter_mut().take(2) {
            e.sample_id.clear();
            e.attempt_id.clear();
        }
        let s = one(&tr.ledger());
        assert_eq!(s.sample_id, "S1");
        assert_eq!(s.breakdown, Verdict::Complete, "{:#?}", s.reasons);
    }

    #[test]
    fn a_shorter_pinned_inventory_or_modelled_publication_is_never_trusted() {
        let mut tr = verified(SbxSelection::MacOnly);
        let i = tr
            .events
            .iter()
            .position(|e| e.name() == "attempt.pinned")
            .unwrap();
        let mut inv = inventory(SbxSelection::MacOnly);
        inv.checks.retain(|c| c != "sbx.macos-arm64");
        tr.events[i]
            .input
            .data
            .insert("inventory".into(), serde_json::to_value(&inv).unwrap());
        let s = one(&tr.ledger());
        assert!(s
            .reasons
            .iter()
            .any(|d| d.message.contains("lacks sbx.macos-arm64")));
        assert!(!s.percentile_eligible);
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events[40].input.stamp.as_mut().unwrap().measurement = Measurement::Modelled;
        let s = one(&tr.ledger());
        assert_eq!(s.cohort.kind, CohortKind::FaultWorld);
        assert!(!s.percentile_eligible);
    }

    #[test]
    fn missing_checkpoint_or_lossy_health_prevents_completeness() {
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events.pop();
        assert!(codes(&one(&tr.ledger())).contains(reason::LEDGER_TRUNCATED));
        let tr = verified(SbxSelection::MacOnly);
        let mut l = tr.ledger();
        l.lossy_invocations.insert("I1".into(), 1);
        let s = one(&l);
        assert!(codes(&s).contains(reason::LEDGER_WRITE_FAILED));
        assert_eq!(s.breakdown, Verdict::Incomplete);
    }

    #[test]
    fn legacy_ledgers_are_historical_and_incomplete() {
        let mut l = Ledger::default();
        l.legacy.push(super::super::ledger::LegacyLine {
            path: "v0.14.0/timings.jsonl".into(),
            line: 1,
            value: serde_json::json!({"at":"2026-10-01T10:00:00+00:00","phase":"preflight","event":"start","detail":""}),
        });
        let s = one(&l);
        assert_eq!(s.outcome, SampleOutcome::Historical);
        assert_eq!(s.breakdown, Verdict::Incomplete);
        assert!(s.legacy && !s.percentile_eligible && s.finish.is_none());
        assert!(codes(&s).contains(reason::LEGACY_LEDGER));
    }
}
