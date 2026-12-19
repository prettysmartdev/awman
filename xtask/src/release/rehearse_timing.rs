//! Timing outcomes of a fault-world rehearsal (WI 0097). After every
//! scenario run the rehearsal loads every ledger under the world's state
//! root exactly as `release timings` does and reduces the analysis to the
//! facts the scenario assertions need. Every value here comes from the
//! virtual clock: the cohort is `fault-world`, all stamps are modelled and
//! no sample may ever become a production or rehearsal-repo percentile.

use crate::release::timing::{
    cohort_stats, load_ledgers, sample_report, selection_rollups, validate, Analysis, Kebab,
    Ledger, SampleReport, ValidatedSample, ValidationOptions,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Summary {
    /// `load_ledgers` failed (no readable ledger at all).
    pub error: Option<String>,
    pub samples: Vec<Sample>,
    pub cohorts: Vec<Cohort>,
    /// The `release timings` text report over the same ledgers.
    pub report: String,
}

#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub sample_id: String,
    pub version: String,
    pub source_commit: String,
    pub generations: Vec<u32>,
    pub selected_sbx_hosts: Vec<String>,
    pub kind: String,
    pub selection: String,
    pub outcome: String,
    pub breakdown: String,
    pub endpoint_valid: bool,
    pub percentile_eligible: bool,
    pub reasons: Vec<String>,
    pub attempt_outcomes: Vec<String>,
    /// Every invocation of every attempt, in order.
    pub invocation_outcomes: Vec<String>,
    pub superseded_attempts: usize,
    pub invocations: usize,
    pub decision_to_verified_ms: Option<u64>,
    /// `recovery_ms` with its bounds: `(ms, lower, upper)`.
    pub recovery_ms: (Option<u64>, Option<u64>, Option<u64>),
    pub recovery: bool,
    pub critical_verdict: String,
    pub critical_labels: Vec<String>,
    /// Component name → segment labels.
    pub components: BTreeMap<String, Vec<String>>,
    /// Required check IDs from the pinned inventory.
    pub checks: Vec<String>,
    pub sealed_files: Vec<String>,
    pub kit_ids: Vec<String>,
    pub assets: Vec<String>,
    /// Every distinct measurement class in the sample's events.
    pub measurements: Vec<String>,
    /// Earliest `decision` stamp across all attempts (resume keeps it).
    pub decisions: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Cohort {
    pub id: String,
    pub kind: String,
    pub n: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub percentile_status: String,
}

impl Summary {
    /// The lineage the scenario's release belongs to (the one with an
    /// attempt binding; admission refusals before state are `unattached:`).
    pub fn release(&self) -> Option<&Sample> {
        self.samples
            .iter()
            .filter(|s| {
                !s.sample_id.starts_with("unattached:") && !s.sample_id.starts_with("legacy:")
            })
            // The longest lineage; among equals, the one that pinned an
            // attempt (a refused admission pins nothing and is its own
            // blocked lineage), then the verified one. Never sample order.
            .max_by_key(|s| (s.invocations, !s.checks.is_empty(), s.outcome == "verified"))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "error": self.error,
            "samples": self.samples.iter().map(|s| json!({
                "sample_id": s.sample_id,
                "version": s.version,
                "source_commit": s.source_commit,
                "generations": s.generations,
                "selected_sbx_hosts": s.selected_sbx_hosts,
                "cohort_kind": s.kind,
                "selection": s.selection,
                "outcome": s.outcome,
                "breakdown": s.breakdown,
                "endpoint_valid": s.endpoint_valid,
                "percentile_eligible": s.percentile_eligible,
                "reasons": s.reasons,
                "attempt_outcomes": s.attempt_outcomes,
                "invocation_outcomes": s.invocation_outcomes,
                "superseded_attempts": s.superseded_attempts,
                "invocations": s.invocations,
                "decision_to_verified_ms": s.decision_to_verified_ms,
                "recovery": s.recovery,
                "recovery_ms": {"ms": s.recovery_ms.0, "lower_ms": s.recovery_ms.1, "upper_ms": s.recovery_ms.2},
                "critical_path": {"verdict": s.critical_verdict, "segments": s.critical_labels.len()},
                "checks": s.checks,
                "measurements": s.measurements,
            })).collect::<Vec<_>>(),
            "cohorts": self.cohorts.iter().map(|c| json!({
                "id": c.id, "kind": c.kind, "n": c.n, "p50_ms": c.p50_ms, "p95_ms": c.p95_ms,
                "percentile_status": c.percentile_status,
            })).collect::<Vec<_>>(),
        })
    }
}

pub fn summarize(state: &Path) -> Summary {
    let ledger = match load_ledgers(&[state.to_path_buf()]) {
        Ok(l) => l,
        Err(e) => {
            return Summary {
                error: Some(format!("{e:#}")),
                ..Default::default()
            };
        }
    };
    summarize_ledger(&ledger)
}

/// [`summarize`] over an already loaded ledger set.
pub fn summarize_ledger(ledger: &Ledger) -> Summary {
    let validation = validate(ledger, &ValidationOptions::default());
    let reports: Vec<SampleReport> = validation.samples.iter().map(sample_report).collect();
    let samples = validation
        .samples
        .iter()
        .zip(&reports)
        .map(|(v, s)| sample(v, s))
        .collect();
    let stats = cohort_stats(&reports);
    // The same analysis `release timings` renders (stats::analyze, without
    // validating twice).
    let analysis = Analysis {
        schema: 1,
        input_files: ledger.paths.clone(),
        input_digest: ledger.input_digest.clone(),
        dataset_scope: "input-ledger-set".into(),
        dataset_complete: ledger.complete,
        diagnostics: validation.diagnostics.clone(),
        cohorts: stats.clone(),
        selection_rollups: selection_rollups(&reports),
        samples: reports.clone(),
    };
    let report = crate::release::timing_report::render_text(&analysis);
    let cohorts = stats
        .iter()
        .map(|c| Cohort {
            id: c.key.id(),
            kind: c.key.kind.kebab(),
            n: c.n,
            p50_ms: c.p50_ms,
            p95_ms: c.p95_ms,
            percentile_status: c.percentile_status.kebab(),
        })
        .collect();
    Summary {
        error: None,
        samples,
        cohorts,
        report,
    }
}

fn sample(v: &ValidatedSample, s: &SampleReport) -> Sample {
    // Distinct invocations in order; the one that supersedes an attempt
    // appears in both attempts and its successor outcome wins.
    let mut invocations: Vec<(String, String)> = Vec::new();
    for i in s.attempts.iter().flat_map(|a| a.invocations.iter()) {
        match invocations
            .iter_mut()
            .find(|(id, _)| id == &i.invocation_id)
        {
            Some(slot) => slot.1 = i.outcome.kebab(),
            None => invocations.push((i.invocation_id.clone(), i.outcome.kebab())),
        }
    }
    let d = |k: &str| s.durations.get(k).cloned();
    let expected = v.expected.as_ref();
    let mut measurements: Vec<String> = v
        .events
        .iter()
        .filter_map(|e| e.input.stamp.as_ref().map(|st| st.measurement.kebab()))
        .collect();
    measurements.sort();
    measurements.dedup();
    let mut decisions: Vec<String> = v
        .events
        .iter()
        .filter(|e| e.input.event == "decision")
        .filter_map(|e| e.at().map(|t| t.to_rfc3339()))
        .collect();
    decisions.sort();
    decisions.dedup();
    let mut generations: Vec<u32> = s.bindings.iter().filter_map(|b| b.generation).collect();
    generations.sort_unstable();
    generations.dedup();
    Sample {
        sample_id: s.sample_id.clone(),
        version: s
            .bindings
            .iter()
            .rev()
            .find_map(|b| b.version.clone())
            .unwrap_or_else(|| "unavailable".into()),
        source_commit: s
            .bindings
            .iter()
            .rev()
            .find_map(|b| b.commit.clone())
            .unwrap_or_else(|| "unavailable".into()),
        generations,
        selected_sbx_hosts: s.selected_sbx_hosts.clone(),
        kind: s.cohort.kind.kebab(),
        selection: s.cohort.selection.kebab(),
        outcome: s.outcome.clone(),
        breakdown: s.breakdown.kebab(),
        endpoint_valid: s.endpoint_valid,
        percentile_eligible: s.percentile_eligible,
        reasons: s.reasons.iter().map(|r| r.code.clone()).collect(),
        attempt_outcomes: s.attempts.iter().map(|a| a.outcome.kebab()).collect(),
        invocation_outcomes: invocations.iter().map(|(_, o)| o.clone()).collect(),
        superseded_attempts: s
            .attempts
            .iter()
            .filter(|a| a.superseded_by_attempt_id.is_some())
            .count(),
        invocations: invocations.len(),
        decision_to_verified_ms: d("decision_to_verified_ms").and_then(|v| v.ms),
        recovery_ms: d("recovery_ms")
            .map(|r| (r.ms, r.lower_ms, r.upper_ms))
            .unwrap_or_default(),
        recovery: s.recovery,
        critical_verdict: s.critical_path.verdict.kebab(),
        critical_labels: s
            .critical_path
            .segments
            .iter()
            .map(|g| g.label.clone())
            .collect(),
        components: s
            .components
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(|g| g.label.clone()).collect()))
            .collect(),
        checks: expected.map(|e| e.checks.clone()).unwrap_or_default(),
        sealed_files: expected.map(|e| e.sealed_files.clone()).unwrap_or_default(),
        kit_ids: expected
            .map(|e| e.kits.values().flatten().cloned().collect())
            .unwrap_or_default(),
        assets: expected.map(|e| e.assets.clone()).unwrap_or_default(),
        measurements,
        decisions,
    }
}

// ── expectations ─────────────────────────────────────────────────────────────

/// The timing outcome a scenario must produce for its release lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    /// `SampleReport.outcome` (verified, failed, blocked, interrupted, …).
    pub outcome: &'static str,
    /// `complete` or `incomplete` (fault-world runs must never be `invalid`).
    pub breakdown: &'static str,
    pub resume: Resume,
    /// Clean path: assert the full inventory with this many required checks
    /// (5 Mac-only, 6 with Linux SBX).
    pub full_path: Option<usize>,
    /// The seal created the draft and uploaded every file in this lineage.
    pub fresh_seal: bool,
}

/// How the lineage reached its last invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    /// One invocation; any recovery happened in process (lost response,
    /// automatic retry) and no stop interrupted the clock.
    None,
    /// An earlier invocation ended with a stop code and the operator
    /// resumed: the stopped invocation is classified failed/blocked and,
    /// when the release finally verifies, recovery time covers the pause.
    Stopped,
    /// An earlier invocation was killed: it never ended normally, so the
    /// breakdown cannot be COMPLETE, yet the original decision is kept.
    Killed,
    /// Killed, then the operator superseded the attempt: the successor
    /// attempt continues the same lineage (one superseded attempt) and the
    /// original decision still starts the clock.
    Superseded,
    /// Every earlier invocation succeeded (e.g. a lost receipt is written
    /// again): re-verification is timed but never moves the first finish.
    Reverified,
    /// The attempt state (and its ledger) was deleted between invocations:
    /// the resumed lineage records the lost history.
    HistoryLost,
}

impl Want {
    pub const fn new(outcome: &'static str, breakdown: &'static str, resume: Resume) -> Want {
        Want {
            outcome,
            breakdown,
            resume,
            full_path: None,
            fresh_seal: false,
        }
    }
    pub const fn complete(checks: usize) -> Want {
        Want {
            outcome: "verified",
            breakdown: "complete",
            resume: Resume::None,
            full_path: Some(checks),
            fresh_seal: true,
        }
    }
}

const NORMAL_STOP: &[&str] = &["failed", "blocked"];
/// [`Want::outcome`] for an admission refused before any state was held.
pub const REFUSED: &str = "refused";

/// Modelled facts about the scenario run the expectation is checked against.
#[derive(Debug, Clone, Copy, Default)]
pub struct Run {
    /// Calls after the first; each followed `delay_ms` of operator time.
    pub resumes: usize,
    /// DECIDED_AT precedes the first invocation by this much.
    pub lead_ms: u64,
    pub delay_ms: u64,
    /// From the decision to the end of the last call (virtual clock).
    pub elapsed_ms: u64,
    /// From the decision to the end of the first call (virtual clock).
    pub first_call_ms: u64,
}

/// Assert `want` against the release lineage of `t`.
pub fn check(t: &Summary, want: &Want, run: &Run) -> Vec<String> {
    if want.outcome == REFUSED {
        // Admission refused before this controller held state: only its
        // provisional (unattached) invocation exists, counted as a refusal.
        let mut e = Vec::new();
        if let Some(s) = t.release() {
            e.push(format!(
                "timing {}: a refused admission attached a lineage",
                s.sample_id
            ));
        }
        if !t
            .samples
            .iter()
            .any(|s| s.sample_id.starts_with("unattached:"))
        {
            e.push("timing: the refused invocation left no provisional sample".into());
        }
        return e;
    }
    let &Run {
        resumes,
        lead_ms,
        delay_ms,
        elapsed_ms,
        first_call_ms,
    } = run;
    let mut e = Vec::new();
    let Some(s) = t.release() else {
        e.push("timing: no release lineage in the ledgers".into());
        return e;
    };
    let id = &s.sample_id;
    let mut need = |ok: bool, what: String| {
        if !ok {
            e.push(format!("timing {id}: {what}"));
        }
    };
    need(
        s.outcome == want.outcome,
        format!("outcome {} (want {})", s.outcome, want.outcome),
    );
    need(
        s.breakdown == want.breakdown,
        format!(
            "breakdown {} (want {}): {:?}",
            s.breakdown, want.breakdown, s.reasons
        ),
    );
    let earlier = &s.invocation_outcomes[..s.invocation_outcomes.len().saturating_sub(1)];
    match want.resume {
        Resume::None => {
            need(
                s.invocations == 1 && !s.recovery,
                format!(
                    "expected one uninterrupted invocation, saw {:?} (recovery {})",
                    s.invocation_outcomes, s.recovery
                ),
            );
        }
        Resume::Stopped => {
            need(
                s.invocations == resumes + 1,
                format!("{} invocations for {} calls", s.invocations, resumes + 1),
            );
            need(
                !earlier.is_empty() && earlier.iter().all(|o| NORMAL_STOP.contains(&o.as_str())),
                format!(
                    "earlier invocations not classified failed/blocked: {:?}",
                    s.invocation_outcomes
                ),
            );
            if s.outcome == "verified" {
                let (ms, lower, _) = s.recovery_ms;
                need(
                    s.recovery && ms.or(lower).is_some_and(|v| v >= delay_ms),
                    format!(
                        "recovery {} {:?} misses the {delay_ms} ms pause",
                        s.recovery, s.recovery_ms
                    ),
                );
            }
        }
        Resume::Killed | Resume::Superseded => {
            if want.resume == Resume::Superseded {
                need(
                    s.superseded_attempts == 1 && s.attempt_outcomes.len() == 2,
                    format!(
                        "expected one superseded attempt and its successor: {:?}",
                        s.attempt_outcomes
                    ),
                );
            }
            need(
                s.invocations == resumes + 1,
                format!("{} invocations for {} calls", s.invocations, resumes + 1),
            );
            need(
                earlier
                    .iter()
                    .any(|o| !NORMAL_STOP.contains(&o.as_str()) && o != "succeeded"),
                format!("no killed (open) invocation: {:?}", s.invocation_outcomes),
            );
            need(
                s.reasons
                    .iter()
                    .any(|r| r == "span-unclosed" || r == "interrupted-open-invocation"),
                format!(
                    "a killed invocation left no open-span reason: {:?}",
                    s.reasons
                ),
            );
        }
        Resume::Reverified => {
            need(
                s.invocations == resumes + 1 && earlier.iter().all(|o| o == "succeeded"),
                format!(
                    "expected repeated successful invocations: {:?}",
                    s.invocation_outcomes
                ),
            );
            // The finish is the first call's receipt: re-verification after
            // the pause never moves it.
            need(
                s.decision_to_verified_ms
                    .is_some_and(|ms| ms <= first_call_ms),
                format!(
                    "re-verification moved the finish: {:?} ms > first call {first_call_ms} ms",
                    s.decision_to_verified_ms
                ),
            );
        }
        Resume::HistoryLost => {
            need(
                s.reasons.iter().any(|r| r == "ledger-history-lost"),
                format!("lost attempt history not recorded: {:?}", s.reasons),
            );
        }
    }
    if s.outcome == "verified" {
        // Resume never resets the clock: the original decision is the start,
        // so every modelled pause before the finish is inside
        // decision-to-verified, and nothing extends past the last call.
        // A finish reached by a resumed call lies after the first call and
        // the operator pause: measured from the original decision, never
        // from the resumed invocation.
        let resumed = resumes > 0 && want.resume != Resume::Reverified;
        let floor = if resumed {
            first_call_ms + delay_ms
        } else {
            lead_ms
        };
        need(
            s.decision_to_verified_ms.is_some_and(|ms| ms <= elapsed_ms),
            format!(
                "decision-to-verified {:?} exceeds the modelled run ({elapsed_ms} ms)",
                s.decision_to_verified_ms
            ),
        );
        need(
            s.decision_to_verified_ms.is_some_and(|ms| ms >= floor),
            format!(
                "decision-to-verified {:?} < {floor} ms (lead {lead_ms}, first call {first_call_ms}, pause {delay_ms})",
                s.decision_to_verified_ms
            ),
        );
    } else {
        need(
            s.decision_to_verified_ms.is_none() && s.critical_verdict != "complete",
            format!("a {} lineage has a complete timed path", s.outcome),
        );
    }
    if let Some(checks) = want.full_path {
        e.extend(complete(s, checks, want.fresh_seal));
    }
    e
}

/// Facts every fault-world run must satisfy, whatever its scenario.
pub fn universal(t: &Summary) -> Vec<String> {
    let mut e = Vec::new();
    if let Some(err) = &t.error {
        e.push(format!("timing: no readable ledger: {err}"));
        return e;
    }
    for s in &t.samples {
        let id = &s.sample_id;
        if s.kind != "fault-world" {
            e.push(format!("timing {id}: cohort {} is not fault-world", s.kind));
        }
        if s.percentile_eligible {
            e.push(format!(
                "timing {id}: a fault-world sample is percentile eligible"
            ));
        }
        if !s.reasons.iter().any(|r| r == "not-publication-cohort") {
            e.push(format!("timing {id}: not marked not-publication-cohort"));
        }
        if s.measurements.iter().any(|m| m != "modelled") {
            e.push(format!(
                "timing {id}: virtual-clock stamps not all modelled: {:?}",
                s.measurements
            ));
        }
        if s.outcome != "verified" && s.decision_to_verified_ms.is_some() {
            e.push(format!(
                "timing {id}: {} sample reports a decision-to-verified duration",
                s.outcome
            ));
        }
        if s.decisions.len() > 1 {
            e.push(format!(
                "timing {id}: resume reset the decision clock: {:?}",
                s.decisions
            ));
        }
        if s.outcome == "verified" && (s.decisions.len() != 1 || !s.endpoint_valid) {
            e.push(format!(
                "timing {id}: verified without one valid decision endpoint ({:?})",
                s.decisions
            ));
        }
        if s.breakdown == "invalid" {
            e.push(format!("timing {id}: INVALID breakdown: {:?}", s.reasons));
        }
    }
    // What an operator sees from `release timings` over rehearsal ledgers.
    for line in t.report.lines() {
        let l = line.trim_start();
        if l.starts_with("Sample ") && !l.ends_with("[MODELLED]") {
            e.push(format!("timing report: sample not labelled MODELLED: {l}"));
        }
        if l.starts_with("cohort: ") && !l.starts_with("cohort: fault-world;") {
            e.push(format!("timing report: non-fault-world sample: {l}"));
        }
        if l.starts_with("production/")
            || l.starts_with("rehearsal-repo/")
            || l.starts_with("prepublication/")
        {
            e.push(format!(
                "timing report: rehearsal ledgers produced cohort {l}"
            ));
        }
        if l.contains("(measured)") || l.contains("(source-observed)") {
            e.push(format!(
                "timing report: a fault-world value is not labelled modelled: {l}"
            ));
        }
        if l.contains("percentile=") && !l.contains("percentile=UNMEASURED") {
            e.push(format!("timing report: a percentile was published: {l}"));
        }
    }
    if !t.report.contains("REAL-MEASURED eligible: 0;") {
        e.push("timing report: rehearsal ledgers counted as REAL-MEASURED".into());
    }
    for c in &t.cohorts {
        if c.kind != "fault-world" {
            e.push(format!(
                "timing: a {} cohort was derived from a rehearsal",
                c.kind
            ));
        }
        if c.n != 0
            || c.p50_ms.is_some()
            || c.p95_ms.is_some()
            || c.percentile_status != "unmeasured"
        {
            e.push(format!(
                "timing: cohort {} reports a percentile (n={}, p50={:?}, p95={:?}, {})",
                c.id, c.n, c.p50_ms, c.p95_ms, c.percentile_status
            ));
        }
    }
    e
}

fn has(labels: Option<&Vec<String>>, pred: impl Fn(&str) -> bool) -> bool {
    labels.is_some_and(|l| l.iter().any(|x| pred(x)))
}

/// A clean verified run: the sample and its critical path are COMPLETE and
/// the breakdown accounts for every pinned obligation.
pub fn complete(s: &Sample, checks: usize, fresh_seal: bool) -> Vec<String> {
    let mut e = Vec::new();
    let id = &s.sample_id;
    let mut need = |ok: bool, what: String| {
        if !ok {
            e.push(format!("timing {id}: {what}"));
        }
    };
    need(
        s.outcome == "verified",
        format!("outcome {} is not verified", s.outcome),
    );
    need(
        s.breakdown == "complete",
        format!(
            "breakdown {} ({:?}) is not complete",
            s.breakdown, s.reasons
        ),
    );
    need(
        s.critical_verdict == "complete",
        format!("critical path {} is not complete", s.critical_verdict),
    );
    need(s.endpoint_valid, "endpoint is not valid".into());
    need(
        s.critical_labels.first().map(String::as_str) == Some("decision")
            && s.critical_labels
                .last()
                .is_some_and(|l| l.starts_with("receipt.created")),
        format!(
            "critical path does not run from decision to receipt.created ({:?} .. {:?})",
            s.critical_labels.first(),
            s.critical_labels.last()
        ),
    );
    need(
        s.checks.len() == checks,
        format!(
            "pinned {} checks, expected {checks}: {:?}",
            s.checks.len(),
            s.checks
        ),
    );
    need(s.assets.len() == 4, format!("pinned assets {:?}", s.assets));
    need(s.kit_ids.len() == 4, format!("pinned kits {:?}", s.kit_ids));
    need(
        s.sealed_files.len() == 6,
        format!("sealed files {:?}", s.sealed_files),
    );
    let c = |k: &str| s.components.get(k);
    need(
        has(c("hosted"), |l| l.starts_with("hosted.job ci")),
        "no hosted CI job".into(),
    );
    for a in &s.assets {
        for role in ["produce", "validate"] {
            need(
                has(c("hosted"), |l| l == format!("hosted.job {role} {a}")),
                format!("no hosted {role} job for {a}"),
            );
        }
    }
    for k in &s.kit_ids {
        need(
            has(c("kits"), |l| {
                l.starts_with("artifact.authenticate") && l.ends_with(&format!(" {k}"))
            }),
            format!("kit {k} was not authenticated in the breakdown"),
        );
    }
    // Each kit is built, attested and checkpointed in its produce job under
    // its own role set (primary kit vs Apple/Docker additional kits).
    for k in &s.kit_ids {
        let built = |role: &str| {
            has(c("kits"), |l| {
                l.starts_with("hosted.step") && l.contains(&format!(" {k} [{role}"))
            })
        };
        need(
            built("kit.primary.build") || built("kit.additional.build"),
            format!("kit {k}: no hosted build step"),
        );
        for step in ["attest", "checkpoint"] {
            need(
                built(&format!("kit.primary.{step}")) || built(&format!("kit.additional.{step}")),
                format!("kit {k}: no hosted {step} step"),
            );
        }
    }
    for role in ["kit.primary.", "kit.additional."] {
        need(
            has(c("kits"), |l| l.contains(&format!("[{role}"))),
            format!("no {role}* kit step"),
        );
    }
    for k in &s.checks {
        for sub in [
            "check ",
            "check.ready ",
            "check.run ",
            "check.cleanup ",
            "check.result ",
        ] {
            need(
                has(c("checks"), |l| {
                    l.starts_with(sub) && l.ends_with(k.as_str())
                }),
                format!("check {k}: no {} interval", sub.trim()),
            );
        }
    }
    if s.checks.iter().any(|k| k == "sbx.linux-x64") {
        need(
            has(c("checks"), |l| {
                l.starts_with("check.dependency-wait") && l.ends_with("sbx.linux-x64")
            }),
            "Linux SBX has no Docker dependency wait".into(),
        );
    }
    let fresh: &[&str] = if fresh_seal {
        &["seal.draft-api", "seal.upload"]
    } else {
        &[]
    };
    for sub in [
        "seal.policy",
        "seal.reauthenticate",
        "seal.generate",
        "seal.hash",
        "seal.reconcile-file",
        "seal.readback",
        "seal.freeze",
    ]
    .iter()
    .chain(fresh)
    {
        need(
            has(c("seal"), |l| l.starts_with(sub)),
            format!("no {sub} in the seal breakdown"),
        );
    }
    need(
        has(c("confirmation"), |l| l.starts_with("confirm.prompt")),
        "no confirmation wait".into(),
    );
    for sub in [
        "publish.land",
        "publish.tag",
        "publish.promote",
        "verify.identity",
        "verify.public-download",
        "verify.hash",
        "verify.checksums",
        "verify.attestation",
        "verify.receipt-write",
    ] {
        need(
            has(c("publication"), |l| l.starts_with(sub)),
            format!("no {sub} in the publication breakdown"),
        );
    }
    e
}

#[cfg(test)]
mod tests {
    //! The rehearsal's timing assertions must be able to fail: a synthetic
    //! real-cohort trace trips the fault-world guard, and the same trace
    //! relabelled as a fault world passes it and the full-path check.
    use super::*;
    use crate::release::timing::validate::testkit;
    use crate::release::timing::{CohortKind, Condition, Measurement, SbxSelection};

    fn as_fault_world(mut tr: testkit::Trace) -> testkit::Trace {
        for e in &mut tr.events {
            e.context.kind = CohortKind::FaultWorld;
            if let Some(s) = e.input.stamp.as_mut() {
                s.measurement = Measurement::Modelled;
                s.monotonic_ns = None;
            }
        }
        tr
    }

    fn cold(selection: SbxSelection) -> testkit::Trace {
        let mut tr = testkit::verified(selection);
        for e in &mut tr.events {
            e.context.condition = Condition::Cold;
        }
        tr
    }

    #[test]
    fn a_real_cohort_sample_fails_the_fault_world_guard() {
        let t = summarize_ledger(&cold(SbxSelection::MacOnly).ledger());
        let errors = universal(&t).join("\n");
        for needle in [
            "cohort production is not fault-world",
            "percentile eligible",
            "not marked not-publication-cohort",
            "not all modelled",
            "not labelled MODELLED",
            "counted as REAL-MEASURED",
            "a production cohort was derived",
            "is not labelled modelled",
        ] {
            assert!(errors.contains(needle), "missing {needle:?} in:\n{errors}");
        }
    }

    #[test]
    fn a_complete_fault_world_trace_passes_for_both_selections() {
        for (selection, checks) in [(SbxSelection::MacOnly, 5), (SbxSelection::LinuxSelected, 6)] {
            let t = summarize_ledger(&as_fault_world(cold(selection)).ledger());
            assert_eq!(universal(&t), Vec::<String>::new(), "{selection:?}");
            let s = t.release().expect("one lineage");
            assert_eq!(s.kind, "fault-world");
            assert!(!s.percentile_eligible);
            assert!(t.cohorts.iter().all(|c| c.n == 0 && c.p95_ms.is_none()));
            // The synthetic trace freezes a retained draft (no create/upload).
            let want = Want {
                fresh_seal: false,
                ..Want::complete(checks)
            };
            let errors = check(
                &t,
                &want,
                &Run {
                    elapsed_ms: u64::MAX,
                    ..Run::default()
                },
            );
            assert_eq!(errors, Vec::<String>::new(), "{selection:?}");
            // The wrong selection's obligation count is caught.
            let other = if checks == 6 { 5 } else { 6 };
            let wrong = Want {
                full_path: Some(other),
                ..want
            };
            assert!(!check(
                &t,
                &wrong,
                &Run {
                    elapsed_ms: u64::MAX,
                    ..Run::default()
                }
            )
            .is_empty());
            // A fresh-upload expectation is not met by a retained seal.
            assert!(!check(
                &t,
                &Want::complete(checks),
                &Run {
                    elapsed_ms: u64::MAX,
                    ..Run::default()
                }
            )
            .is_empty());
        }
    }

    #[test]
    fn a_stopped_lineage_with_a_duration_or_a_second_decision_is_rejected() {
        let tr = as_fault_world(cold(SbxSelection::LinuxSelected));
        let t = summarize_ledger(&tr.ledger());
        // The same verified ledger cannot satisfy a stopped expectation.
        let want = Want::new("failed", "incomplete", Resume::Stopped);
        let errors = check(
            &t,
            &want,
            &Run {
                resumes: 1,
                elapsed_ms: u64::MAX,
                ..Run::default()
            },
        )
        .join("\n");
        assert!(
            errors.contains("outcome verified (want failed)"),
            "{errors}"
        );
        assert!(errors.contains("1 invocations for 2 calls"), "{errors}");
        // A pause longer than the modelled duration cannot be inside it.
        let errors = check(
            &t,
            &Want::complete(6),
            &Run {
                resumes: 1,
                delay_ms: 10 * 3_600_000,
                elapsed_ms: u64::MAX,
                ..Run::default()
            },
        )
        .join("\n");
        assert!(errors.contains("pause 36000000)"), "{errors}");
        // A later, different decision is a reset clock and never COMPLETE.
        let mut reset = tr;
        let mut d = reset
            .events
            .iter()
            .find(|e| e.input.event == "decision")
            .unwrap()
            .clone();
        d.event_id = format!("{}-reset", d.event_id);
        d.sequence += 10_000;
        if let Some(s) = d.input.stamp.as_mut() {
            s.at = s.at.map(|a| a + awman_time::Duration::minutes(5));
        }
        reset.events.push(d);
        let t = summarize_ledger(&reset.ledger());
        let errors = universal(&t).join("\n");
        assert!(
            errors.contains("resume reset the decision clock"),
            "{errors}"
        );
    }
}
