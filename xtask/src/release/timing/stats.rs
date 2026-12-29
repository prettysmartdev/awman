//! Per-sample reports, cohort statistics and acceptance (design 3.3, 5).
//!
//! Current cohorts are kind × condition × requirement set × environment.
//! Schema-2 cohorts retain their additional historical selection axis.
//! Aggregate rollups combine only cold and warm samples of the same population;
//! percentiles require N >= 10, and rollups also require >= 3 cold samples.

use super::critical_path::{
    critical_path, ms_between, CriticalPath, CriticalSegment, DurationValue,
};
use super::ledger::Ledger;
use super::schema::*;
use super::validate::{validate, Interval, SampleOutcome, ValidatedSample, ValidationOptions};
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvocationReport {
    pub invocation_id: String,
    pub started: Option<DateTime<Utc>>,
    pub stopped: Option<DateTime<Utc>>,
    pub outcome: Outcome,
    pub active: DurationValue,
    pub time_to_stop: DurationValue,
    pub reasons: Vec<Diagnostic>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptReport {
    pub cohort: CohortKey,
    pub attempt_id: String,
    pub supersedes_attempt_id: Option<String>,
    pub superseded_by_attempt_id: Option<String>,
    pub outcome: Outcome,
    pub binding: Binding,
    pub invocations: Vec<InvocationReport>,
    pub had_failure: bool,
    pub had_block: bool,
    pub had_interruption: bool,
    pub time_to_stop: DurationValue,
    pub recovery: DurationValue,
    #[serde(default)]
    pub recovery_command: Option<String>,
    pub reasons: Vec<Diagnostic>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleReport {
    pub historical: bool,
    pub sample_id: String,
    pub attempt_ids: Vec<String>,
    pub cohort: CohortKey,
    pub attempts: Vec<AttemptReport>,
    pub outcome: String,
    pub breakdown: Verdict,
    pub endpoint_valid: bool,
    pub percentile_eligible: bool,
    pub reasons: Vec<Diagnostic>,
    pub durations: BTreeMap<String, DurationValue>,
    pub counts: BTreeMap<String, u64>,
    pub critical_path: CriticalPath,
    pub components: BTreeMap<String, Vec<CriticalSegment>>,
    pub bindings: Vec<Binding>,
    /// Selected SBX hosts and their raw configured destinations, when the
    /// invocation recorded them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_sbx_hosts: Vec<String>,
    #[serde(default)]
    pub unacquired_jobs: Vec<String>,
    /// Images the final attempt went on without (`WITHOUT_IMAGES`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images_left_out: Vec<String>,
    pub recovery: bool,
    pub unresolved_failure: bool,
    /// Stop codes of the lineage in time order (`code@outcome`), so a
    /// failed, blocked or interrupted release names its blocker.
    #[serde(default)]
    pub stops: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CohortStats {
    pub key: CohortKey,
    pub contributing_cohorts: Vec<CohortKey>,
    pub n: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub max_ms: Option<u64>,
    /// `Pass` = percentiles published (N >= 10); otherwise `Unmeasured`.
    pub percentile_status: Acceptance,
    pub p95_target: Acceptance,
    pub under_hour_target: Acceptance,
    pub failure_target: Acceptance,
    pub overall: Acceptance,
    pub counts: BTreeMap<String, u64>,
    pub verified_under_hour_numerator: u64,
    pub all_lineages_denominator: u64,
    pub recovery: BTreeMap<String, DurationValue>,
    pub reasons: Vec<Diagnostic>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub schema: u32,
    pub input_files: Vec<PathBuf>,
    pub input_digest: String,
    pub dataset_scope: String,
    pub dataset_complete: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub samples: Vec<SampleReport>,
    pub cohorts: Vec<CohortStats>,
    /// Current contract rollups across cold and warm conditions.
    pub rollups: Vec<CohortStats>,
    /// Schema-2 selection populations are historical and never pooled above.
    pub historical_selection_rollups: Vec<CohortStats>,
}

/// Exact field names of the section 3 durations.
pub mod field {
    pub const DECISION_TO_VERIFIED: &str = "decision_to_verified_ms";
    pub const ADMISSION_TO_VERIFIED: &str = "admission_to_verified_ms";
    pub const PREPARATION: &str = "preparation_ms";
    pub const DECISION_TO_FIRST_INVOCATION: &str = "decision_to_first_invocation_ms";
    pub const CONTROLLER_BOOTSTRAP: &str = "controller_bootstrap_ms";
    pub const ADMISSION: &str = "admission_ms";
    pub const ACTIVE_CONTROLLER: &str = "active_controller_ms";
    pub const FULL_INVOCATIONS: &str = "full_invocations_ms";
    pub const CONFIRMATION_WAIT: &str = "confirmation_wait_ms";
    pub const PAUSE: &str = "pause_ms";
    pub const RECOVERY: &str = "recovery_ms";
    pub const TIME_TO_STOP: &str = "time_to_stop_ms";
    pub const LONGEST_HOSTED_CHAIN: &str = "longest_hosted_chain_ms";
    pub const NATIVE_TAIL: &str = "native_tail_ms";
    /// Wall time (union, never a sum) of each release phase group; groups
    /// overlap one another, so they are never added together.
    pub const HOSTED: &str = "hosted_ms";
    pub const HOST_CHECKS: &str = "host_checks_ms";
    pub const SEAL: &str = "seal_ms";
    pub const PUBLICATION: &str = "publication_ms";
    /// The disposable Linux SBX export exercise inside admission (v3).
    pub const ADMISSION_SBX_EXPORT: &str = "admission_sbx_export_ms";
    /// Default agent images: `images_run_ms`, `images_tag_check_ms`,
    /// `images_tag_ms` and `images_verify_ms`. Additive; absent when a release had no images.
    pub const IMAGES: [(&str, &str); 4] = [
        ("images.run", "images_run_ms"),
        ("images.tag-check", "images_tag_check_ms"),
        ("images.tag", "images_tag_ms"),
        ("images.verify", "images_verify_ms"),
    ];
    /// Prefix of one real-host check's wall time (`check:<id>`).
    pub const CHECK_PREFIX: &str = "check:";
}

/// Nearest rank `x[ceil(p*N/100)-1]` of a sorted copy; `None` for empty
/// input or a percentile outside 1..=100. Never panics.
pub fn nearest_rank(values: &[u64], percentile: u8) -> Option<u64> {
    if values.is_empty() || !(1..=100).contains(&percentile) {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_unstable();
    let n = v.len() as u128;
    let rank = (u128::from(percentile).checked_mul(n)?.checked_add(99)?) / 100;
    let index = usize::try_from(rank.checked_sub(1)?).ok()?;
    v.get(index).copied()
}

/// Union length of intervals, clipped to `until`.
fn union_ms(mut spans: Vec<(DateTime<Utc>, DateTime<Utc>)>, until: Option<DateTime<Utc>>) -> u64 {
    if let Some(u) = until {
        spans = spans
            .into_iter()
            .filter(|(a, _)| *a < u)
            .map(|(a, b)| (a, b.min(u)))
            .collect();
    }
    spans.sort();
    let mut total = 0;
    let mut cur: Option<(DateTime<Utc>, DateTime<Utc>)> = None;
    for (a, b) in spans {
        match cur {
            Some((ca, cb)) if a <= cb => cur = Some((ca, cb.max(b))),
            Some((ca, cb)) => {
                total += ms_between(ca, cb);
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    if let Some((a, b)) = cur {
        total += ms_between(a, b);
    }
    total
}

fn sample_measurement(s: &ValidatedSample) -> Measurement {
    if s.legacy {
        return Measurement::Legacy;
    }
    if s.events.iter().any(|e| {
        e.input
            .stamp
            .as_ref()
            .is_some_and(|st| st.measurement == Measurement::Modelled)
    }) {
        Measurement::Modelled
    } else {
        Measurement::Measured
    }
}

fn seg_of(iv: &Interval, label: String) -> CriticalSegment {
    CriticalSegment {
        label,
        start: iv.start,
        end: iv.finish,
        duration: iv
            .duration_ms()
            .map(|ms| DurationValue::exact(ms, iv.measurement))
            .unwrap_or_else(DurationValue::unknown),
        event_ids: iv.event_ids(),
        binding: iv.binding.clone(),
        source: iv.source,
        measurement: iv.measurement,
        reason: iv.outcome.map(|o| o.kebab()),
    }
}

/// Monotonic duration of one invocation, clipped at `until`.
fn invocation_active(
    s: &ValidatedSample,
    inv: &super::validate::InvocationInfo,
    until: Option<DateTime<Utc>>,
    m: Measurement,
) -> DurationValue {
    let Some(begin) = inv.begin else {
        return DurationValue::unknown();
    };
    if until.is_some_and(|u| u < begin) {
        return DurationValue::exact(0, m);
    }
    let clip_inside = until.is_some_and(|u| inv.end.is_none_or(|e| u < e));
    let finish_mono = until.and_then(|_| {
        let (_, id) = s.finish.as_ref()?;
        let e = s.events.iter().find(|e| &e.event_id == id)?;
        let st = e.input.stamp.as_ref()?;
        (Some(&st.clock_id) == inv.clock_id.as_ref())
            .then_some(st.monotonic_ns)
            .flatten()
    });
    let mono = |end: Option<u64>| match (inv.begin_monotonic_ns, end) {
        (Some(a), Some(b)) if b >= a => Some((b - a) / 1_000_000),
        _ => None,
    };
    if clip_inside {
        let u = until.unwrap_or(begin);
        let ms = mono(finish_mono).unwrap_or_else(|| ms_between(begin, u));
        return DurationValue::exact(ms, m);
    }
    match inv.end {
        Some(end) => DurationValue::exact(
            mono(inv.end_monotonic_ns).unwrap_or_else(|| ms_between(begin, end)),
            m,
        ),
        None => {
            // Unknown stop: a known lower bound only.
            let lower = ms_between(begin, inv.last_observed);
            DurationValue::bounded(Some(lower), None, m)
        }
    }
}

fn add(a: &DurationValue, b: &DurationValue) -> DurationValue {
    let sum = |x: Option<u64>, y: Option<u64>| Some(x?.saturating_add(y?));
    DurationValue {
        ms: sum(a.ms, b.ms),
        lower_ms: sum(a.lower_ms, b.lower_ms),
        upper_ms: sum(a.upper_ms, b.upper_ms),
        source: a.source.max(b.source),
    }
}

pub fn sample_report(sample: &ValidatedSample) -> SampleReport {
    let s = sample;
    let m = sample_measurement(s);
    let mut durations = BTreeMap::new();
    let unknown = DurationValue::unknown;
    let finish = s.finish.as_ref().map(|(at, _)| *at);
    let verified = s.outcome == SampleOutcome::Verified;
    let between = |a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>| match (a, b) {
        (Some(a), Some(b)) if b >= a => DurationValue::between(a, b, m),
        _ => unknown(),
    };
    durations.insert(
        field::DECISION_TO_VERIFIED.into(),
        if verified && s.endpoint_valid {
            between(s.decision, finish)
        } else {
            unknown()
        },
    );
    durations.insert(
        field::ADMISSION_TO_VERIFIED.into(),
        if verified {
            between(s.first_admission, finish)
        } else {
            unknown()
        },
    );
    durations.insert(
        field::PREPARATION.into(),
        between(s.decision, s.first_admission),
    );
    let first_inv = s.invocations.iter().filter_map(|i| i.begin).min();
    durations.insert(
        field::DECISION_TO_FIRST_INVOCATION.into(),
        between(s.decision, first_inv),
    );
    durations.insert(
        field::CONTROLLER_BOOTSTRAP.into(),
        between(first_inv, s.first_admission),
    );
    let adm = s
        .intervals
        .iter()
        .filter(|i| i.event == "admission")
        .min_by_key(|i| i.start);
    durations.insert(
        field::ADMISSION.into(),
        adm.and_then(|i| i.duration_ms())
            .map(|ms| DurationValue::exact(ms, m))
            .unwrap_or_else(unknown),
    );
    let mut active = DurationValue::exact(0, m);
    let mut full = DurationValue::exact(0, m);
    for inv in &s.invocations {
        active = add(&active, &invocation_active(s, inv, finish, m));
        full = add(&full, &invocation_active(s, inv, None, m));
    }
    durations.insert(field::ACTIVE_CONTROLLER.into(), active);
    durations.insert(field::FULL_INVOCATIONS.into(), full);
    let prompts: Vec<_> = s
        .intervals
        .iter()
        .filter(|i| i.event == "confirm.prompt" && i.closed())
        .map(|i| (i.start.unwrap_or_default(), i.finish.unwrap_or_default()))
        .collect();
    durations.insert(
        field::CONFIRMATION_WAIT.into(),
        DurationValue::exact(union_ms(prompts, finish), m),
    );
    // Pauses between invocations; an unknown stop only bounds the gap.
    let mut known = Vec::new();
    let mut slack = 0u64;
    let mut exact = true;
    for w in s.invocations.windows(2) {
        let Some(next) = w[1].begin else {
            exact = false;
            continue;
        };
        match w[0].end {
            Some(end) if next > end => known.push((end, next)),
            Some(_) => {}
            None => {
                exact = false;
                let until = finish.map_or(next, |f| next.min(f));
                slack += ms_between(w[0].last_observed, until);
            }
        }
    }
    let known_ms = union_ms(known, finish);
    durations.insert(
        field::PAUSE.into(),
        if exact {
            DurationValue::exact(known_ms, m)
        } else {
            DurationValue::bounded(Some(known_ms), Some(known_ms + slack), m)
        },
    );
    // Recovery: first unsuccessful stop to verified completion.
    let mut stops: Vec<&super::validate::Stop> =
        s.attempts.iter().flat_map(|a| a.stops.iter()).collect();
    stops.sort_by_key(|x| x.at);
    // Recovery is a stop that the verified finish later resolved; a stop
    // after the finish (e.g. a failed re-verification) is not recovered by it.
    let resolved_by_finish = |x: &super::validate::Stop| finish.is_some_and(|f| x.at <= f);
    let first_stop = stops.iter().find(|x| resolved_by_finish(x)).map(|x| x.at);
    let recovery = verified && first_stop.is_some();
    // A failure or block after the finish stays unresolved until a later
    // invocation succeeds after it.
    let failed_after_finish = verified
        && stops.iter().any(|x| {
            !resolved_by_finish(x)
                && matches!(x.outcome, Outcome::Failed | Outcome::Blocked)
                && !s
                    .invocations
                    .iter()
                    .any(|i| i.outcome == Outcome::Succeeded && i.end.is_some_and(|e| e > x.at))
        });
    durations.insert(
        field::RECOVERY.into(),
        if recovery {
            between(first_stop, finish)
        } else {
            unknown()
        },
    );
    let last_stop = stops.last().map(|x| x.at);
    durations.insert(
        field::TIME_TO_STOP.into(),
        if verified {
            unknown()
        } else {
            between(s.decision, last_stop)
        },
    );
    let fin_ivs: Vec<&Interval> = s.final_intervals().collect();
    let released = |asset: &str| {
        s.final_events()
            .filter(|e| {
                e.name() == "asset.inputs-released"
                    && e.input.binding.asset.as_deref() == Some(asset)
            })
            .filter_map(|e| e.at())
            .min()
    };
    let mut chain = None;
    let mut last_release = None;
    for asset in s.expected.iter().flat_map(|e| e.assets.iter()) {
        let dispatch = fin_ivs
            .iter()
            .filter(|i| {
                i.event == "hosted.dispatch" && i.binding.asset.as_deref() == Some(asset.as_str())
            })
            .filter_map(|i| i.start)
            .min();
        let r = released(asset);
        last_release = last_release.max(r);
        if let (Some(a), Some(b)) = (dispatch, r) {
            chain = chain.max(Some(ms_between(a, b)));
        }
    }
    durations.insert(
        field::LONGEST_HOSTED_CHAIN.into(),
        chain
            .map(|ms| DurationValue::exact(ms, m))
            .unwrap_or_else(unknown),
    );
    let last_check = fin_ivs
        .iter()
        .filter(|i| i.event == "check")
        .filter_map(|i| i.finish)
        .max();
    durations.insert(field::NATIVE_TAIL.into(), between(last_release, last_check));
    // Phase groups for the operator's release report: the wall-clock union
    // of each group's closed intervals in the lineage, clipped at the
    // finish. A group with no closed interval is unavailable, never zero.
    let group = |keep: &dyn Fn(&Interval) -> bool| {
        let spans: Vec<_> = s
            .intervals
            .iter()
            .filter(|i| i.closed() && keep(i))
            .filter_map(|i| Some((i.start?, i.finish?)))
            .collect();
        if spans.is_empty() {
            unknown()
        } else {
            DurationValue::exact(union_ms(spans, finish), m)
        }
    };
    durations.insert(
        field::HOSTED.into(),
        group(&|i| i.event.starts_with("hosted.") || i.event.starts_with("artifact.")),
    );
    durations.insert(field::HOST_CHECKS.into(), group(&|i| i.event == "check"));
    durations.insert(
        field::SEAL.into(),
        group(&|i| i.event == "phase" && i.phase == "seal"),
    );
    durations.insert(
        field::PUBLICATION.into(),
        group(&|i| {
            i.event == "phase" && matches!(i.phase.as_str(), "land" | "tag" | "publish" | "verify")
        }),
    );
    for (event, key) in field::IMAGES {
        if s.intervals.iter().any(|i| i.event == event) {
            durations.insert(key.into(), group(&|i| i.event == event));
        }
    }
    if s.cohort.requirement_set != REQUIREMENT_SET {
        durations.insert(
            field::ADMISSION_SBX_EXPORT.into(),
            group(&|i| i.event == "admission.sbx-export"),
        );
    }
    for check in s.expected.iter().flat_map(|e| e.checks.iter()) {
        durations.insert(
            format!("{}{check}", field::CHECK_PREFIX),
            group(&|i| i.event == "check" && i.binding.check_id.as_deref() == Some(check)),
        );
    }

    // Components (off-path work is shown, labelled; never summed into wall time).
    let mut components: BTreeMap<String, Vec<CriticalSegment>> = BTreeMap::new();
    for iv in &fin_ivs {
        let key = match iv.event.as_str() {
            "hosted.job" | "hosted.dispatch" | "hosted.run" => Some("hosted"),
            "hosted.step" | "hosted.operation" => Some(if iv.binding.kit_id.is_some() {
                "kits"
            } else {
                "hosted_steps"
            }),
            e if e.starts_with("artifact.") => Some(if iv.binding.kit_id.is_some() {
                "kits"
            } else {
                "artifacts"
            }),
            e if e.starts_with("check") => Some("checks"),
            e if e.starts_with("seal.") => Some("seal"),
            e if e.starts_with("images.") => Some("images"),
            "confirm.prompt" => Some("confirmation"),
            "preparation" => Some("preparation"),
            "preflight.check" | "preflight.repair" | "admission.sbx-export" => Some("admission"),
            "hosted.job.acquisition-wait" => Some("runner_acquisition"),
            e if e.starts_with("verify.") || e.starts_with("publish.") => Some("publication"),
            "retry.wait" | "controller.wait" => Some("waits"),
            _ => None,
        };
        if let Some(k) = key {
            let mut label = iv.event.clone();
            for part in [
                &iv.binding.job_role,
                &iv.binding.asset,
                &iv.binding.kit_id,
                &iv.binding.check_id,
            ]
            .into_iter()
            .flatten()
            {
                label.push(' ');
                label.push_str(part);
            }
            if iv.event == "check.transfer" {
                if let Some(bytes) = iv.data.get("bytes") {
                    label.push_str(&format!(
                        " bytes={bytes} sent_bytes={} reused={}",
                        iv.data
                            .get("sent_bytes")
                            .unwrap_or(&serde_json::Value::Null),
                        iv.data.get("reused").unwrap_or(&serde_json::Value::Null)
                    ));
                }
            }
            if let Some(delay) = iv.data.get("collection_delay_ms") {
                label.push_str(&format!(" collection delay {delay} ms (source-observed)"));
            }
            if let Some(reason) = iv.data.get("collection_delay_unavailable") {
                label.push_str(&format!(" collection delay unavailable: {reason}"));
            }
            if let Some(role) = iv.role() {
                label.push_str(&format!(" [{role}]"));
            }
            components
                .entry(k.into())
                .or_default()
                .push(seg_of(iv, label));
        }
    }
    // Queue and dependency-wait estimates exactly as recorded per hosted
    // job and run attempt (CI and reruns included), with their source
    // events, identity and the API clock's resolution as uncertainty.
    for iv in fin_ivs.iter().filter(|i| {
        matches!(
            i.event.as_str(),
            "hosted.job.queue" | "hosted.job.dependency-wait"
        )
    }) {
        let b = &iv.binding;
        let mut label = iv.event.clone();
        for part in [
            b.job_role.clone(),
            b.asset.clone(),
            b.run_attempt.map(|a| format!("attempt {a}")),
            b.job_id.map(|j| format!("job {j}")),
        ]
        .into_iter()
        .flatten()
        {
            label.push(' ');
            label.push_str(&part);
        }
        let mut seg = seg_of(iv, label);
        if let Some(ms) = seg.duration.ms {
            // Both edges are API stamps: each may be off by its resolution.
            let slack = 2 * iv.uncertainty_ms.max(API_RESOLUTION_MS);
            seg.duration = DurationValue {
                ms: Some(ms),
                lower_ms: Some(ms.saturating_sub(slack)),
                upper_ms: Some(ms + slack),
                source: iv.measurement.max(Measurement::Estimated),
            };
        }
        // An estimate at best; a modelled (fault-world) queue stays modelled.
        seg.measurement = iv.measurement.max(Measurement::Estimated);
        seg.reason = iv
            .data
            .get("queue_basis")
            .or_else(|| iv.data.get("basis"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        components.entry("queues".into()).or_default().push(seg);
    }
    if recovery {
        for st in stops.iter().filter(|x| resolved_by_finish(x)) {
            if let Some(f) = finish {
                components
                    .entry("recovery".into())
                    .or_default()
                    .push(CriticalSegment {
                        label: format!("recovery after {}", st.code.as_deref().unwrap_or("stop")),
                        start: Some(st.at),
                        end: Some(f),
                        duration: DurationValue::between(st.at, f, m),
                        event_ids: vec![st.event_id.clone()]
                            .into_iter()
                            .filter(|x| !x.is_empty())
                            .collect(),
                        binding: Binding::default(),
                        source: Source::ControllerUtc,
                        measurement: m,
                        reason: None,
                    });
            }
        }
    }

    // Attempts and invocations.
    let attempts: Vec<AttemptReport> = s
        .attempts
        .iter()
        .map(|a| {
            let invocations = s
                .invocations
                .iter()
                .filter(|i| i.attempt_ids.contains(&a.id))
                .map(|i| InvocationReport {
                    invocation_id: i.id.clone(),
                    started: i.begin,
                    stopped: i.end,
                    outcome: i.outcome,
                    active: invocation_active(s, i, None, m),
                    time_to_stop: between(s.decision, i.end),
                    reasons: Vec::new(),
                })
                .collect();
            let last = a.stops.iter().map(|x| x.at).max();
            AttemptReport {
                cohort: a.context.clone(),
                attempt_id: a.id.clone(),
                supersedes_attempt_id: a.supersedes.clone(),
                superseded_by_attempt_id: a.superseded_by.clone(),
                outcome: a.outcome,
                binding: a.binding.clone(),
                invocations,
                had_failure: a.stops.iter().any(|x| x.outcome == Outcome::Failed),
                had_block: a.stops.iter().any(|x| x.outcome == Outcome::Blocked),
                had_interruption: a.stops.iter().any(|x| x.outcome == Outcome::Interrupted),
                time_to_stop: between(s.decision, last),
                recovery: if a.outcome == Outcome::Succeeded && !a.stops.is_empty() {
                    between(a.stops.iter().map(|x| x.at).min(), finish)
                } else {
                    unknown()
                },
                recovery_command: a.stops.iter().rev().find_map(|stop| stop.recovery.clone()),
                reasons: Vec::new(),
            }
        })
        .collect();
    let mut counts = BTreeMap::new();
    counts.insert("release_attempts_total".into(), s.attempts.len() as u64);
    counts.insert("invocations_total".into(), s.invocations.len() as u64);
    let mut runs: Vec<(u64, u32)> = s
        .intervals
        .iter()
        .filter(|i| i.event == "hosted.job")
        .filter_map(|i| Some((i.binding.run_id?, i.binding.run_attempt.unwrap_or(1))))
        .collect();
    runs.sort_unstable();
    runs.dedup();
    counts.insert("hosted_run_attempts_total".into(), runs.len() as u64);
    // An adopted check (resume of the same execution) keeps its attempt
    // number and is one attempt, not two.
    let mut checks = s
        .intervals
        .iter()
        .filter(|i| i.event == "check")
        .map(|i| (i.binding.check_id.clone(), i.binding.check_attempt))
        .collect::<Vec<_>>();
    checks.sort_unstable();
    checks.dedup();
    counts.insert("check_attempts_total".into(), checks.len() as u64);
    counts.insert(
        "retries_total".into(),
        // One rerun is one retry: the other hosted.retry stages
        // (response, observation, history collection) are bookkeeping.
        s.events
            .iter()
            .filter(|e| {
                e.name() == "hosted.retry"
                    && e.input.data.get("stage").and_then(|v| v.as_str()) == Some("before-rerun")
            })
            .count() as u64
            + s.intervals
                .iter()
                .filter(|i| i.event == "retry.wait")
                .count() as u64,
    );
    let unresolved_failure = matches!(s.outcome, SampleOutcome::Failed | SampleOutcome::Blocked)
        || failed_after_finish
        || attempts
            .iter()
            .any(|a| a.outcome == Outcome::Superseded && (a.had_failure || a.had_block));
    let bindings = s
        .attempts
        .iter()
        .map(|a| a.binding.clone())
        .filter(|b| b != &Binding::default())
        .collect();
    let selected_sbx_hosts = super::legacy::selected_hosts(&s.events);
    let mut unacquired_jobs: Vec<String> = s
        .events
        .iter()
        .filter(|event| event.name() == "hosted.job.unacquired")
        .map(|event| {
            let role = event.input.binding.job_role.as_deref().unwrap_or("job");
            let job = event
                .input
                .binding
                .job_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unknown-id".into());
            let endpoint = event
                .input
                .stamp
                .as_ref()
                .and_then(|stamp| stamp.source_ref.as_deref())
                .unwrap_or("raw endpoint unavailable");
            format!("{role} job {job} unacquired ({endpoint})")
        })
        .collect();
    unacquired_jobs.sort();
    unacquired_jobs.dedup();
    let images_left_out: std::collections::BTreeSet<String> = s
        .final_events()
        .filter(|e| e.name() == "images.left-out")
        .filter_map(|e| Some(e.input.data.get("image")?.as_str()?.to_string()))
        .collect();
    SampleReport {
        historical: s.cohort.requirement_set != REQUIREMENT_SET,
        sample_id: s.sample_id.clone(),
        attempt_ids: s.attempts.iter().map(|a| a.id.clone()).collect(),
        cohort: s.cohort.clone(),
        attempts,
        outcome: s.outcome.as_str().into(),
        breakdown: s.breakdown,
        endpoint_valid: s.endpoint_valid,
        percentile_eligible: s.percentile_eligible,
        reasons: s.reasons.clone(),
        durations,
        counts,
        critical_path: critical_path(s),
        components,
        bindings,
        selected_sbx_hosts,
        unacquired_jobs,
        images_left_out: images_left_out.into_iter().collect(),
        recovery,
        unresolved_failure,
        stops: stops
            .iter()
            .map(|x| {
                format!(
                    "{}@{}{}",
                    x.code.as_deref().unwrap_or("stop"),
                    x.outcome.kebab(),
                    x.recovery
                        .as_deref()
                        .map(|r| format!("; recovery={r}"))
                        .unwrap_or_default()
                )
            })
            .collect(),
    }
}

fn d2v(s: &SampleReport) -> Option<&DurationValue> {
    s.durations.get(field::DECISION_TO_VERIFIED)
}

/// Statistics over one fixed set of samples under `key`.
fn stats(
    key: CohortKey,
    contributing: Vec<CohortKey>,
    samples: &[&SampleReport],
    rollup: bool,
) -> CohortStats {
    let mut reasons = Vec::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut c = |k: &str, v: u64| *counts.entry(k.to_string()).or_default() += v;
    c("decision_lineages_total", 0);
    let mut eligible: Vec<&SampleReport> = Vec::new();
    let mut unresolved = 0u64;
    let mut under_hour = 0u64;
    let mut unknown_duration = 0u64;
    let mut over_hour = Vec::new();
    let mut recovery: Vec<u64> = Vec::new();
    let mut recovery_unresolved = 0u64;
    let mut recovery_source = Measurement::Measured;
    for s in samples {
        c("decision_lineages_total", 1);
        for k in [
            "release_attempts_total",
            "invocations_total",
            "hosted_run_attempts_total",
            "check_attempts_total",
        ] {
            c(k, s.counts.get(k).copied().unwrap_or(0));
        }
        c(&format!("outcome_{}", s.outcome), 1);
        c(
            "superseded_attempts",
            s.attempts
                .iter()
                .filter(|a| a.outcome == Outcome::Superseded)
                .count() as u64,
        );
        if s.sample_id.starts_with("unattached:") {
            c("admission_refusals", 1);
        }
        if s.attempts.iter().any(|a| a.had_failure) {
            c("lineages_with_failure_stop", 1);
        }
        if s.attempts.iter().any(|a| a.had_block) {
            c("lineages_with_blocked_stop", 1);
        }
        if s.unresolved_failure {
            unresolved += 1;
        }
        if s.outcome == "verified" {
            c("verified_lineages", 1);
            match d2v(s).and_then(|d| d.ms) {
                Some(ms) => {
                    c("verified_with_valid_endpoints", 1);
                    if ms < HOUR_MS {
                        under_hour += 1;
                    } else {
                        over_hour.push(s.sample_id.clone());
                    }
                }
                None => unknown_duration += 1,
            }
            if s.percentile_eligible {
                eligible.push(s);
            } else {
                c("verified_incomplete_or_invalid", 1);
            }
            if s.unresolved_failure {
                recovery_unresolved += 1;
            }
            if s.recovery {
                c("recovery_resolved", 1);
                if let Some(d) = s.durations.get(field::RECOVERY) {
                    if let Some(ms) = d.ms {
                        recovery.push(ms);
                        // The aggregate is only as good as its worst input.
                        recovery_source = recovery_source.max(d.source);
                    }
                }
            }
        } else if s.recovery
            || s.attempts
                .iter()
                .any(|a| a.had_failure || a.had_block || a.had_interruption)
        {
            recovery_unresolved += 1;
        }
        if s.outcome != "verified" {
            if let Some(ms) = s.durations.get(field::TIME_TO_STOP).and_then(|d| d.ms) {
                if ms >= HOUR_MS {
                    over_hour.push(format!("{} (stopped)", s.sample_id));
                }
            }
        }
    }
    c("recovery_unresolved", recovery_unresolved);
    c("unknown_duration_verified", unknown_duration);
    c("unresolved_failures", unresolved);
    let cold = eligible
        .iter()
        .filter(|s| s.cohort.condition == Condition::Cold)
        .count();
    c("eligible_cold", cold as u64);
    c(
        "eligible_warm",
        eligible
            .iter()
            .filter(|s| s.cohort.condition == Condition::Warm)
            .count() as u64,
    );
    let values: Vec<u64> = eligible
        .iter()
        .filter_map(|s| d2v(s).and_then(|d| d.ms))
        .collect();
    let uppers: Vec<u64> = eligible
        .iter()
        .filter_map(|s| d2v(s).and_then(|d| d.upper_ms.or(d.ms)))
        .collect();
    let n = values.len();
    let publication = key.kind.publication();
    if !publication {
        reasons.push(Diagnostic::new(
            reason::NOT_PUBLICATION_COHORT,
            format!(
                "{} samples never enter a publication distribution",
                key.kind.kebab()
            ),
        ));
    }
    let measured = n >= MIN_PERCENTILE_SAMPLES && (!rollup || cold >= MIN_COLD_SAMPLES);
    if n < MIN_PERCENTILE_SAMPLES {
        reasons.push(Diagnostic::new(
            reason::INSUFFICIENT_SAMPLES,
            format!("{n} qualified sample(s); percentiles need {MIN_PERCENTILE_SAMPLES}"),
        ));
    }
    let (p50, p95) = if measured {
        (nearest_rank(&values, 50), nearest_rank(&values, 95))
    } else {
        (None, None)
    };
    let p95_upper = if measured {
        nearest_rank(&uppers, 95)
    } else {
        None
    };
    let p95_target = match (p95, p95_upper) {
        (Some(p), Some(u)) if p <= P95_TARGET_MS && u <= P95_TARGET_MS => Acceptance::Pass,
        (Some(p), _) if p > P95_TARGET_MS => Acceptance::Miss,
        (Some(_), _) => {
            reasons.push(Diagnostic::new(
                "indeterminate",
                "p95 uncertainty crosses the 50-minute target",
            ));
            Acceptance::Unmeasured
        }
        _ => Acceptance::Unmeasured,
    };
    for id in &over_hour {
        reasons.push(Diagnostic::new(
            "over-hour",
            format!("{id} took 60 minutes or more"),
        ));
    }
    let any_over = samples.iter().any(|s| {
        s.outcome == "verified" && d2v(s).and_then(|d| d.ms).is_some_and(|ms| ms >= HOUR_MS)
    });
    let under_hour_target = if any_over {
        Acceptance::Miss
    } else if measured
        && unknown_duration == 0
        && samples
            .iter()
            .all(|s| s.outcome != "verified" || s.percentile_eligible)
    {
        Acceptance::Pass
    } else {
        Acceptance::Unmeasured
    };
    // An open (running/indeterminate) lineage may still end in failure:
    // it never supports a no-unresolved-failure PASS.
    let open = samples
        .iter()
        .filter(|s| matches!(s.outcome.as_str(), "running" | "interrupted" | "unknown"))
        .count();
    let failure_target = if samples.is_empty() {
        Acceptance::Unmeasured
    } else if unresolved > 0 {
        Acceptance::Miss
    } else if open > 0 {
        reasons.push(Diagnostic::new(
            "indeterminate",
            format!("{open} lineage(s) still open; failure target undetermined"),
        ));
        Acceptance::Unmeasured
    } else {
        Acceptance::Pass
    };
    if rollup && cold < MIN_COLD_SAMPLES {
        reasons.push(Diagnostic::new(
            reason::INSUFFICIENT_COLD_SAMPLES,
            format!("{cold} qualified cold sample(s); acceptance needs {MIN_COLD_SAMPLES}"),
        ));
    }
    let targets = [p95_target, under_hour_target, failure_target];
    let overall = if targets.contains(&Acceptance::Miss) {
        Acceptance::Miss
    } else if publication
        && measured
        && targets.iter().all(|t| *t == Acceptance::Pass)
        && (!rollup || cold >= MIN_COLD_SAMPLES)
    {
        Acceptance::Pass
    } else {
        Acceptance::Unmeasured
    };
    let mut rec = BTreeMap::new();
    rec.insert(
        "max_ms".to_string(),
        recovery
            .iter()
            .max()
            .map(|v| DurationValue::exact(*v, recovery_source))
            .unwrap_or_else(DurationValue::unknown),
    );
    rec.insert(
        "sum_of_lineage_recovery_ms".to_string(),
        DurationValue::exact(recovery.iter().sum(), recovery_source),
    );
    CohortStats {
        key,
        contributing_cohorts: contributing,
        n,
        p50_ms: p50,
        p95_ms: p95,
        max_ms: values.iter().max().copied(),
        percentile_status: if measured {
            Acceptance::Pass
        } else {
            Acceptance::Unmeasured
        },
        p95_target,
        under_hour_target,
        failure_target,
        overall,
        verified_under_hour_numerator: under_hour,
        all_lineages_denominator: samples.len() as u64,
        counts,
        recovery: rec,
        reasons,
    }
}

/// One statistics row per exact cohort key (never pooled).
pub fn cohort_stats(samples: &[SampleReport]) -> Vec<CohortStats> {
    let mut groups: BTreeMap<CohortKey, Vec<&SampleReport>> = BTreeMap::new();
    for s in samples {
        groups.entry(s.cohort.clone()).or_default().push(s);
    }
    groups
        .into_iter()
        .map(|(k, v)| stats(k.clone(), vec![k], &v, false))
        .collect()
}

/// The named cold+warm selection rollup per (kind, selection, requirement
/// set, environment): N counts only strict cold and warm qualified samples;
/// mixed/unknown-condition lineages stay in its denominators and misses.
/// Its key carries `condition: mixed`; `contributing_cohorts` lists the
/// strict cohorts it combines.
fn grouped_rollups(samples: &[SampleReport], historical: bool) -> Vec<CohortStats> {
    let mut groups: BTreeMap<
        (CohortKind, Option<SbxSelection>, String, String),
        Vec<&SampleReport>,
    > = BTreeMap::new();
    for s in samples {
        if if historical {
            s.cohort.requirement_set != REQUIREMENT_SET
                && matches!(
                    s.cohort.selection,
                    Some(SbxSelection::MacOnly | SbxSelection::LinuxSelected)
                )
        } else {
            s.cohort.requirement_set == REQUIREMENT_SET && s.cohort.selection.is_none()
        } {
            groups
                .entry((
                    s.cohort.kind,
                    s.cohort.selection,
                    s.cohort.requirement_set.clone(),
                    s.cohort.environment_id.clone(),
                ))
                .or_default()
                .push(s);
        }
    }
    groups
        .into_iter()
        .map(|((kind, selection, requirement_set, environment_id), v)| {
            let key = CohortKey {
                kind,
                selection,
                condition: Condition::Mixed,
                requirement_set,
                environment_id,
            };
            let mut contributing: Vec<CohortKey> = v.iter().map(|s| s.cohort.clone()).collect();
            contributing.sort();
            contributing.dedup();
            stats(key, contributing, &v, true)
        })
        .collect()
}

/// Aggregate current conditions without a selection axis.
pub fn rollups(samples: &[SampleReport]) -> Vec<CohortStats> {
    grouped_rollups(samples, false)
}

/// Read-only historical selection rollups.
pub fn selection_rollups(samples: &[SampleReport]) -> Vec<CohortStats> {
    grouped_rollups(samples, true)
}

pub fn analyze(ledger: &Ledger, options: &ValidationOptions) -> Analysis {
    let validation = validate(ledger, options);
    let samples: Vec<SampleReport> = validation.samples.iter().map(sample_report).collect();
    let mut cohorts = cohort_stats(&samples);
    let mut rollups = rollups(&samples);
    let mut historical_rollups = selection_rollups(&samples);
    if !ledger.complete {
        // Unreadable inputs or an unclassifiable damaged ledger may hold
        // lineages (failures included) of any cohort: statistics of the
        // readable samples stand, but no acceptance target can PASS.
        for c in cohorts
            .iter_mut()
            .chain(rollups.iter_mut())
            .chain(historical_rollups.iter_mut())
        {
            for target in [
                &mut c.p95_target,
                &mut c.failure_target,
                &mut c.under_hour_target,
                &mut c.overall,
            ] {
                if *target == Acceptance::Pass {
                    *target = Acceptance::Unmeasured;
                }
            }
            c.reasons.push(Diagnostic::new(
                reason::LEDGER_HISTORY_LOST,
                "input dataset is incomplete; acceptance is indeterminate",
            ));
        }
    }
    Analysis {
        schema: REPORT_SCHEMA,
        input_files: ledger.paths.clone(),
        input_digest: ledger.input_digest.clone(),
        dataset_scope: "input-ledger-set".into(),
        dataset_complete: ledger.complete,
        diagnostics: validation.diagnostics,
        cohorts,
        rollups,
        historical_selection_rollups: historical_rollups,
        samples,
    }
}

/// A one-line status summary of the latest sample (core status uses this).
pub fn summary(analysis: &Analysis) -> String {
    let latest = analysis
        .samples
        .iter()
        .filter(|s| !s.sample_id.starts_with("legacy:") && !s.sample_id.starts_with("unattached:"))
        .max_by_key(|s| {
            s.attempts
                .iter()
                .flat_map(|a| a.invocations.iter().filter_map(|i| i.started))
                .max()
        });
    let Some(s) = latest else {
        return if analysis
            .samples
            .iter()
            .any(|s| s.sample_id.starts_with("legacy:"))
        {
            format!(
                "timing: INCOMPLETE ({}; historical only)",
                reason::LEGACY_LEDGER
            )
        } else {
            "timing: UNMEASURED (no timing ledger recorded)".into()
        };
    };
    let mut codes: Vec<&str> = s
        .reasons
        .iter()
        .map(|d| d.code.as_str())
        .filter(|c| *c != reason::NORMALIZED_WITHIN_RESOLUTION)
        .collect();
    codes.sort_unstable();
    codes.dedup();
    let shown = if codes.len() > 3 {
        format!("{}, +{} more", codes[..3].join(", "), codes.len() - 3)
    } else {
        codes.join(", ")
    };
    let verdict = match s.breakdown {
        Verdict::Complete if s.outcome == "verified" => "COMPLETE".to_string(),
        Verdict::Complete => format!(
            "{}; not a complete success sample",
            s.outcome.to_uppercase()
        ),
        Verdict::Incomplete => format!("INCOMPLETE ({shown})"),
        Verdict::Invalid => format!("INVALID ({shown})"),
    };
    let elapsed = match d2v(s).and_then(|d| d.ms) {
        Some(ms) => format!("; decision to verified {} min", ms / 60_000),
        None => String::new(),
    };
    format!("timing: {verdict}; outcome {}{elapsed}", s.outcome)
}

#[cfg(test)]
mod tests {
    use super::super::validate::testkit::*;
    use super::*;

    fn invocation(tr: &mut Trace, id: &str, at: i64) {
        tr.invocation = id.into();
        let mut b = EventInput::interval("invocation", "invocation", Binding::default());
        b.span_id = Some(format!("{id}-inv"));
        tr.push(at, b);
    }

    #[test]
    fn a_failure_after_the_finish_is_unresolved_until_a_later_success() {
        let mut tr = verified(SbxSelection::MacOnly);
        let f = finish_at(&tr);
        invocation(&mut tr, "I2", f + 100);
        tr.push(
            f + 110,
            EventInput::instant("verify", "attempt.stop")
                .with_outcome(Outcome::Failed)
                .with_reason("seal-mismatch"),
        );
        close_invocation(&mut tr, f + 120, Outcome::Failed);
        let a = analyze(&tr.ledger(), &ValidationOptions::default());
        let s = &a.samples[0];
        assert_eq!(s.outcome, "verified");
        assert!(
            !s.recovery,
            "a stop after the finish is not recovered by it"
        );
        assert!(s.unresolved_failure);
        assert_eq!(s.durations[field::RECOVERY].ms, None);
        assert_eq!(a.cohorts[0].failure_target, Acceptance::Miss);
        assert_eq!(a.cohorts[0].counts["recovery_unresolved"], 1);
        invocation(&mut tr, "I3", f + 200);
        close_invocation(&mut tr, f + 210, Outcome::Succeeded);
        let a = analyze(&tr.ledger(), &ValidationOptions::default());
        assert!(!a.samples[0].unresolved_failure);
        assert_ne!(a.cohorts[0].failure_target, Acceptance::Miss);
    }

    #[test]
    fn an_open_lineage_or_an_incomplete_dataset_never_passes_acceptance() {
        let done = verified(SbxSelection::MacOnly);
        let inv = inventory(SbxSelection::MacOnly);
        let mut open = Trace::new(SbxSelection::MacOnly, Condition::Cold);
        open.sample = "S2".into();
        open.attempt = "A2".into();
        open.invocation = "I2".into();
        opening(&mut open, &inv); // never ends
        let events = done
            .events
            .iter()
            .chain(open.events.iter())
            .cloned()
            .collect::<Vec<_>>();
        let a = analyze(&ledger_of(&events), &ValidationOptions::default());
        let c = a
            .cohorts
            .iter()
            .find(|c| c.counts.get("outcome_running") == Some(&1));
        assert_eq!(c.unwrap().failure_target, Acceptance::Unmeasured);
        let mut l = done.ledger();
        assert_eq!(
            analyze(&l, &ValidationOptions::default()).cohorts[0].failure_target,
            Acceptance::Pass
        );
        l.complete = false;
        let a = analyze(&l, &ValidationOptions::default());
        assert_eq!(a.cohorts[0].failure_target, Acceptance::Unmeasured);
        assert_ne!(a.cohorts[0].overall, Acceptance::Pass);
    }

    #[test]
    fn one_rerun_is_one_retry_and_an_adopted_check_is_one_attempt() {
        let mut tr = verified(SbxSelection::MacOnly);
        for stage in [
            "before-rerun",
            "rerun-response",
            "attempt-observed",
            "historical-attempt-collected",
        ] {
            tr.push(
                600,
                EventInput::instant("hosted", "hosted.retry").datum("stage", stage),
            );
        }
        let before = analyze(&tr.ledger(), &ValidationOptions::default()).samples[0].counts
            ["check_attempts_total"];
        // The same check attempt resumed (adopted) in a second envelope.
        let envelope = tr
            .events
            .iter()
            .find(|e| e.name() == "check")
            .unwrap()
            .input
            .binding
            .clone();
        tr.pass(1_500, 1_501, "native", "check", envelope);
        let s = &analyze(&tr.ledger(), &ValidationOptions::default()).samples[0];
        assert_eq!(s.counts["retries_total"], 1);
        assert_eq!(s.counts["check_attempts_total"], before);
    }

    #[test]
    fn nearest_rank_uses_integer_ranks_and_never_interpolates() {
        assert_eq!(nearest_rank(&[], 50), None);
        assert_eq!(nearest_rank(&[5], 0), None);
        assert_eq!(nearest_rank(&[5], 101), None);
        assert_eq!(nearest_rank(&[5], 95), Some(5));
        assert_eq!(nearest_rank(&[3, 1, 2, 4], 50), Some(2));
        let ten: Vec<u64> = (1..=10).collect();
        assert_eq!(
            nearest_rank(&ten, 95),
            Some(10),
            "N=10 makes p95 the maximum"
        );
        assert_eq!(nearest_rank(&ten, 50), Some(5));
        let twenty: Vec<u64> = (1..=20).rev().collect();
        assert_eq!(nearest_rank(&twenty, 95), Some(19));
        assert_eq!(nearest_rank(&[u64::MAX, 0], 100), Some(u64::MAX));
    }

    fn report(
        kind: CohortKind,
        sel: SbxSelection,
        cond: Condition,
        id: &str,
        minutes: i64,
        ok: bool,
    ) -> SampleReport {
        let mut d = BTreeMap::new();
        d.insert(
            field::DECISION_TO_VERIFIED.to_string(),
            if ok {
                DurationValue::exact(minutes as u64 * 60_000, Measurement::Measured)
            } else {
                DurationValue::unknown()
            },
        );
        SampleReport {
            historical: true,
            sample_id: id.into(),
            attempt_ids: vec![],
            cohort: CohortKey {
                kind,
                selection: Some(sel),
                condition: cond,
                requirement_set: "release-current-v3".into(),
                environment_id: "e".into(),
            },
            attempts: vec![],
            outcome: if ok { "verified" } else { "failed" }.into(),
            breakdown: Verdict::Complete,
            endpoint_valid: ok,
            percentile_eligible: ok
                && kind.publication()
                && matches!(cond, Condition::Cold | Condition::Warm),
            reasons: vec![],
            durations: d,
            counts: BTreeMap::new(),
            critical_path: CriticalPath {
                verdict: Verdict::Complete,
                total: DurationValue::unknown(),
                segments: vec![],
                diagnostics: vec![],
                unattributed_ms: 0,
            },
            components: BTreeMap::new(),
            bindings: vec![],
            selected_sbx_hosts: vec![],
            unacquired_jobs: vec![],
            images_left_out: vec![],
            recovery: false,
            unresolved_failure: !ok,
            stops: Vec::new(),
        }
    }

    #[test]
    fn fewer_than_ten_samples_publish_no_percentile_but_a_known_miss_is_a_miss() {
        let mut v: Vec<_> = (0..9)
            .map(|i| {
                report(
                    CohortKind::Production,
                    SbxSelection::MacOnly,
                    Condition::Warm,
                    &format!("s{i}"),
                    30,
                    true,
                )
            })
            .collect();
        let c = &cohort_stats(&v)[0];
        assert_eq!((c.n, c.p50_ms, c.p95_ms), (9, None, None));
        assert_eq!(c.percentile_status, Acceptance::Unmeasured);
        assert_eq!(c.overall, Acceptance::Unmeasured);
        assert_eq!(c.max_ms, Some(30 * 60_000));
        // Exactly 60 minutes is not under an hour.
        v.push(report(
            CohortKind::Production,
            SbxSelection::MacOnly,
            Condition::Warm,
            "slow",
            60,
            true,
        ));
        let c = &cohort_stats(&v)[0];
        assert_eq!(c.under_hour_target, Acceptance::Miss);
        assert_eq!(c.overall, Acceptance::Miss);
        assert_eq!(c.verified_under_hour_numerator, 9);
        assert_eq!(c.all_lineages_denominator, 10);
    }

    #[test]
    fn the_50_and_60_minute_boundaries_and_failures_decide_acceptance() {
        let mut v: Vec<_> = (0..10)
            .map(|i| {
                report(
                    CohortKind::Production,
                    SbxSelection::LinuxSelected,
                    if i < 3 {
                        Condition::Cold
                    } else {
                        Condition::Warm
                    },
                    &format!("s{i}"),
                    50,
                    true,
                )
            })
            .collect();
        let r = &selection_rollups(&v)[0];
        assert_eq!(r.n, 10);
        assert_eq!(r.p95_ms, Some(3_000_000));
        assert_eq!(
            r.p95_target,
            Acceptance::Pass,
            "exactly 50 minutes meets the p95 target"
        );
        assert_eq!(r.overall, Acceptance::Pass, "{:#?}", r.reasons);
        assert_eq!(r.contributing_cohorts.len(), 2);
        v.push(report(
            CohortKind::Production,
            SbxSelection::LinuxSelected,
            Condition::Warm,
            "fail",
            0,
            false,
        ));
        let r = &selection_rollups(&v)[0];
        assert_eq!(r.failure_target, Acceptance::Miss);
        assert_eq!(r.counts["unresolved_failures"], 1);
        assert_eq!(r.overall, Acceptance::Miss);
    }

    #[test]
    fn cohorts_are_never_pooled_and_rollups_need_three_cold_samples() {
        let mut v = Vec::new();
        for (i, kind) in [
            CohortKind::Production,
            CohortKind::RehearsalRepo,
            CohortKind::Prepublication,
            CohortKind::FaultWorld,
            CohortKind::HistoricalPreGate,
        ]
        .iter()
        .enumerate()
        {
            for sel in [SbxSelection::MacOnly, SbxSelection::LinuxSelected] {
                v.push(report(
                    *kind,
                    sel,
                    Condition::Warm,
                    &format!("{i}{sel:?}"),
                    20,
                    true,
                ));
            }
        }
        let c = cohort_stats(&v);
        assert_eq!(c.len(), 10);
        assert!(c.iter().all(|c| c.all_lineages_denominator == 1));
        assert!(c
            .iter()
            .filter(|c| !c.key.kind.publication())
            .all(|c| c.overall == Acceptance::Unmeasured && c.n == 0));
        let warm: Vec<_> = (0..12)
            .map(|i| {
                report(
                    CohortKind::Production,
                    SbxSelection::MacOnly,
                    Condition::Warm,
                    &format!("w{i}"),
                    20,
                    true,
                )
            })
            .collect();
        let r = &selection_rollups(&warm)[0];
        assert_eq!(r.n, 12);
        assert_eq!(r.p95_target, Acceptance::Unmeasured);
        assert_eq!(r.p50_ms, None);
        assert_eq!(r.p95_ms, None);
        assert_eq!(r.overall, Acceptance::Unmeasured);
        assert!(r
            .reasons
            .iter()
            .any(|d| d.code == reason::INSUFFICIENT_COLD_SAMPLES));
        // An unknown-duration success prevents a PASS (it is not excluded).
        let mut mixed = warm.clone();
        let mut odd = report(
            CohortKind::Production,
            SbxSelection::MacOnly,
            Condition::Unknown,
            "u",
            0,
            true,
        );
        odd.durations
            .insert(field::DECISION_TO_VERIFIED.into(), DurationValue::unknown());
        mixed.push(odd);
        let r = &selection_rollups(&mixed)[0];
        assert_eq!(r.under_hour_target, Acceptance::Unmeasured);
        assert_eq!(r.all_lineages_denominator, 13);
    }

    #[test]
    fn a_complete_synthetic_trace_reports_section3_fields_and_a_failed_one_none() {
        let tr = verified(SbxSelection::MacOnly);
        let a = analyze(&tr.ledger(), &ValidationOptions::default());
        let s = &a.samples[0];
        let f = finish_at(&tr) as u64 * 1000;
        assert_eq!(s.durations[field::DECISION_TO_VERIFIED].ms, Some(f));
        assert_eq!(
            s.durations[field::ADMISSION_TO_VERIFIED].ms,
            Some(f - 10_000)
        );
        assert_eq!(s.durations[field::PREPARATION].ms, Some(10_000));
        assert_eq!(s.durations[field::CONTROLLER_BOOTSTRAP].ms, Some(5_000));
        assert_eq!(s.durations[field::CONFIRMATION_WAIT].ms, Some(28_000));
        assert_eq!(s.durations[field::PAUSE].ms, Some(0));
        assert_eq!(s.durations[field::ACTIVE_CONTROLLER].ms, Some(f - 5_000));
        assert!(s.components["kits"].len() >= 4);
        assert!(s.components["queues"]
            .iter()
            .all(|q| q.measurement == Measurement::Estimated));
        assert!(
            summary(&a).starts_with("timing: COMPLETE"),
            "{}",
            summary(&a)
        );
        assert_eq!(a.cohorts[0].n, 1);
        assert_eq!(a.cohorts[0].p95_ms, None);

        let inv = inventory(SbxSelection::MacOnly);
        let mut tr = Trace::new(SbxSelection::MacOnly, Condition::Cold);
        opening(&mut tr, &inv);
        tr.push(
            30,
            EventInput::instant("dispatch", "attempt.stop")
                .with_outcome(Outcome::Blocked)
                .with_reason("network"),
        );
        close_invocation(&mut tr, 31, Outcome::Blocked);
        let a = analyze(&tr.ledger(), &ValidationOptions::default());
        let s = &a.samples[0];
        assert_eq!(s.outcome, "blocked");
        assert_eq!(s.durations[field::DECISION_TO_VERIFIED].ms, None);
        assert_eq!(s.durations[field::TIME_TO_STOP].ms, Some(30_000));
        assert!(s.unresolved_failure);
        assert!(summary(&a).contains("outcome blocked"));
        assert_eq!(a.cohorts[0].failure_target, Acceptance::Miss);
    }

    #[test]
    fn an_unknown_stop_bounds_pause_and_active_time_instead_of_inventing_them() {
        let inv = inventory(SbxSelection::MacOnly);
        let mut tr = Trace::new(SbxSelection::MacOnly, Condition::Cold);
        opening(&mut tr, &inv); // I1 never ends (hard kill after 23 s)
        tr.invocation = "I2".into();
        let mut b = EventInput::interval("invocation", "invocation", Binding::default());
        b.span_id = Some("I2-inv".into());
        tr.push(100, b);
        tr.push(
            110,
            EventInput::instant("dispatch", "attempt.stop")
                .with_outcome(Outcome::Blocked)
                .with_reason("network"),
        );
        close_invocation(&mut tr, 120, Outcome::Blocked);
        let a = analyze(&tr.ledger(), &ValidationOptions::default());
        let s = &a.samples[0];
        let pause = &s.durations[field::PAUSE];
        assert_eq!(pause.ms, None);
        assert_eq!((pause.lower_ms, pause.upper_ms), (Some(0), Some(77_000)));
        let active = &s.durations[field::ACTIVE_CONTROLLER];
        assert_eq!(active.ms, None, "an unknown end has no exact total");
        assert_eq!(active.lower_ms, Some(18_000 + 20_000));
        assert!(s.attempts[0].had_interruption && s.attempts[0].had_block);
    }
}
