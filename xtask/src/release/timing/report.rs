//! Read-only operator report for release timing ledgers.

use super::timing::{
    analyze, load_ledgers, Analysis, CohortStats, DurationValue, Kebab, SampleReport,
    ValidationOptions,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub(super) fn run(args: &[String]) -> anyhow::Result<ExitCode> {
    let mut paths = Vec::new();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ledger" => {
                i += 1;
                anyhow::ensure!(i < args.len(), "--ledger needs a path");
                paths.push(PathBuf::from(&args[i]));
            }
            "--json" => json = true,
            arg => anyhow::bail!("unexpected timings argument `{arg}`"),
        }
        i += 1;
    }
    if paths.is_empty() {
        paths.push(super::default_state_root()?);
    }
    let ledger = load_ledgers(&paths)?;
    let mut analysis = analyze(&ledger, &ValidationOptions::default());
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    if json {
        // The JSON is meant to be attached to reports: never publish the
        // operator's absolute host paths (login names, state layout).
        relativize_paths(&mut analysis, &paths);
        let mut value = serde_json::to_value(&analysis)?;
        add_measurement_labels(&mut value);
        serde_json::to_writer_pretty(&mut output, &value)?;
        writeln!(output)?;
    } else {
        output.write_all(render_text(&analysis).as_bytes())?;
    }
    Ok(ExitCode::SUCCESS)
}

fn add_measurement_labels(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            if object.contains_key("ms") {
                let source = object
                    .get("source")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                let label = match source {
                    "measured" => "measured",
                    "source-observed" => "source-observed",
                    "estimated" | "modelled" => "estimated",
                    "legacy" => "unavailable",
                    _ => "unavailable",
                };
                object.insert("label".into(), serde_json::Value::String(label.into()));
            }
            if let Some(measurement) = object
                .get("measurement")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
            {
                let label = match measurement.as_str() {
                    "measured" => "measured",
                    "source-observed" => "source-observed",
                    "estimated" | "modelled" => "estimated",
                    "legacy" => "unavailable",
                    _ => "unavailable",
                };
                // Segments already have a semantic `label` (step/check/wait
                // name). Preserve it alongside the measurement classification.
                object.insert(
                    "measurement_label".into(),
                    serde_json::Value::String(label.into()),
                );
            }
            for child in object.values_mut() {
                add_measurement_labels(child);
            }
        }
        serde_json::Value::Array(values) => values.iter_mut().for_each(add_measurement_labels),
        _ => {}
    }
}

/// Compact whole-lineage status for `release-status`. It intentionally reads
/// the complete state root so a current COMPLETE attempt cannot hide a gap in
/// a superseded attempt or an earlier invocation.
pub fn lineage_summary(root: &Path, sample_id: &str) -> String {
    let ledger = match super::timing::load_ledgers(&[root.to_path_buf()]) {
        Ok(ledger) => ledger,
        Err(error) => return format!("timing unavailable: {error:#}"),
    };
    let analysis = super::timing::analyze(&ledger, &ValidationOptions::default());
    let Some(sample) = analysis
        .samples
        .iter()
        .find(|sample| sample.sample_id == sample_id)
    else {
        return "timing unavailable: decision lineage has no readable ledger evidence".into();
    };
    let version = sample
        .bindings
        .iter()
        .rev()
        .find_map(|b| b.version.as_deref())
        .unwrap_or("unknown");
    let commit = sample
        .bindings
        .iter()
        .rev()
        .find_map(|b| b.commit.as_deref())
        .unwrap_or("unknown");
    let generation = sample
        .bindings
        .iter()
        .rev()
        .find_map(|b| b.generation)
        .map(|g| g.to_string())
        .unwrap_or_else(|| "unknown".into());
    let inventory = if sample.cohort.selection.is_some() {
        format!(
            "historical-selected-SBX={}",
            sample.selected_sbx_hosts.join(",")
        )
    } else {
        "checks=native.macos-arm64,native.macos-arm64-apple,native.linux-x64,native.linux-x64-docker".into()
    };
    let decision = duration(
        sample
            .durations
            .get(super::timing::stats::field::DECISION_TO_VERIFIED),
    );
    let critical = if sample.breakdown == super::timing::Verdict::Complete
        && sample.critical_path.verdict == super::timing::Verdict::Complete
    {
        sample
            .critical_path
            .total
            .ms
            .map(human_ms)
            .unwrap_or_else(|| "unavailable".into())
    } else {
        format!(
            "unavailable ({})",
            sample
                .reasons
                .iter()
                .map(|r| r.code.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    format!(
        "timing: version={version}; source={commit}; generation={generation}; {inventory}; outcome={}; decision-to-verified={decision}; critical-path={critical}; lineage-breakdown={:?}; cohort={}",
        sample.outcome,
        sample.breakdown,
        if sample.percentile_eligible {
            "eligible"
        } else {
            "UNMEASURED"
        },
    )
}

/// Rewrite every input/diagnostic path relative to the supplied `--ledger`
/// root it lies under (a file root keeps its basename); a path under no root
/// keeps only its file name. Messages lose the same absolute prefixes.
fn relativize_paths(a: &mut Analysis, roots: &[PathBuf]) {
    let roots = roots
        .iter()
        .map(|r| {
            let r = r.canonicalize().unwrap_or_else(|_| r.clone());
            match r.parent() {
                Some(parent) if r.is_file() => parent.to_path_buf(),
                _ => r,
            }
        })
        .collect::<Vec<_>>();
    let relative = |p: &Path| -> PathBuf {
        let canonical = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        roots
            .iter()
            .find_map(|r| {
                canonical
                    .strip_prefix(r)
                    .or_else(|_| p.strip_prefix(r))
                    .ok()
                    .map(Path::to_path_buf)
            })
            .or_else(|| p.file_name().map(PathBuf::from))
            .unwrap_or_default()
    };
    let scrub = |message: &mut String| {
        for r in &roots {
            let prefix = format!("{}/", r.display());
            *message = message.replace(&prefix, "");
        }
    };
    for p in &mut a.input_files {
        *p = relative(p);
    }
    let mut diagnostics: Vec<&mut super::timing::Diagnostic> = a.diagnostics.iter_mut().collect();
    for s in &mut a.samples {
        diagnostics.extend(s.reasons.iter_mut());
        for attempt in &mut s.attempts {
            diagnostics.extend(attempt.reasons.iter_mut());
            for i in &mut attempt.invocations {
                diagnostics.extend(i.reasons.iter_mut());
            }
        }
    }
    for c in a
        .cohorts
        .iter_mut()
        .chain(a.rollups.iter_mut())
        .chain(a.historical_selection_rollups.iter_mut())
    {
        diagnostics.extend(c.reasons.iter_mut());
    }
    for d in diagnostics {
        if let Some(p) = &d.path {
            d.path = Some(relative(p));
        }
        scrub(&mut d.message);
    }
}

fn duration(value: Option<&DurationValue>) -> String {
    match value {
        Some(d) => match d.ms {
            Some(ms) => format!("{} ({})", human_ms(ms), measurement_label(d.source)),
            None => match (d.lower_ms, d.upper_ms) {
                (Some(lo), Some(hi)) => format!(
                    "{}..{} (bounded; {})",
                    human_ms(lo),
                    human_ms(hi),
                    measurement_label(d.source)
                ),
                (Some(lo), None) => {
                    format!(
                        ">={} (lower bound; {})",
                        human_ms(lo),
                        measurement_label(d.source)
                    )
                }
                (None, Some(hi)) => {
                    format!(
                        "<={} (upper bound; {})",
                        human_ms(hi),
                        measurement_label(d.source)
                    )
                }
                _ => "unavailable".into(),
            },
        },
        None => "unavailable".into(),
    }
}

fn measurement_label(measurement: super::timing::Measurement) -> &'static str {
    match measurement {
        super::timing::Measurement::Measured => "measured",
        super::timing::Measurement::SourceObserved => "source-observed",
        super::timing::Measurement::Estimated | super::timing::Measurement::Modelled => "estimated",
        super::timing::Measurement::Legacy => "unavailable",
    }
}

/// Rounded to the shown precision (never truncated past a target boundary).
fn human_ms(ms: u64) -> String {
    let tenths = (ms + 50) / 100;
    if ms >= 1_000 && tenths < 600 {
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else if ms >= 1_000 {
        let s = (ms + 500) / 1_000;
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{ms}ms")
    }
}

fn label(s: &SampleReport) -> &'static str {
    if s.percentile_eligible {
        "REAL-MEASURED"
    } else if
    // A fault-world sample ran on the virtual clock even when it stopped
    // before reaching a timed segment.
    s.cohort.kind == super::timing::CohortKind::FaultWorld
        || s.components
            .values()
            .flatten()
            .chain(s.critical_path.segments.iter())
            .any(|seg| seg.measurement == super::timing::Measurement::Modelled)
    {
        "MODELLED"
    } else {
        "SOURCE-OBSERVED"
    }
}

fn acceptance(a: super::timing::Acceptance) -> &'static str {
    match a {
        super::timing::Acceptance::Pass => "PASS",
        super::timing::Acceptance::Miss => "MISS",
        super::timing::Acceptance::Unmeasured => "UNMEASURED",
    }
}

fn cohort_key(c: &super::timing::CohortKey) -> String {
    let historical = c
        .selection
        .map(|selection| format!("historical/{}/", selection.kebab()))
        .unwrap_or_default();
    format!(
        "{}/{}{}/{}; environment={}",
        c.kind.kebab(),
        historical,
        c.condition.kebab(),
        c.requirement_set,
        c.environment_id
    )
}

/// The text report (also checked by the fault-world rehearsal).
pub(super) fn render_text(a: &Analysis) -> String {
    let mut out = String::new();
    use std::fmt::Write as _;
    writeln!(
        out,
        "Release timing report (schema {}; scope: {})",
        a.schema, a.dataset_scope
    )
    .unwrap();
    writeln!(
        out,
        "Dataset: {} readable ledger(s); coverage {}{}",
        a.input_files.len(),
        if a.dataset_complete {
            "complete for supplied paths"
        } else {
            "incomplete"
        },
        if a.input_files.is_empty() {
            String::new()
        } else {
            format!("; digest {}", a.input_digest)
        }
    )
    .unwrap();
    let measured = a.samples.iter().filter(|s| s.percentile_eligible).count();
    let non_measured = a.samples.len().saturating_sub(measured);
    writeln!(
        out,
        "Samples: {}; REAL-MEASURED eligible: {}; not percentile-eligible (SOURCE-OBSERVED or MODELLED): {}",
        a.samples.len(),
        measured,
        non_measured
    )
    .unwrap();
    writeln!(
        out,
        "Evidence ledgers: {}",
        if a.input_files.is_empty() {
            "unavailable".into()
        } else {
            a.input_files
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    )
    .unwrap();

    for s in &a.samples {
        writeln!(out, "\nSample {} [{}]", s.sample_id, label(s)).unwrap();
        if s.historical {
            writeln!(
                out,
                "  historical requirements (excluded from current-contract populations)"
            )
            .unwrap();
        }
        let historical = s
            .cohort
            .selection
            .map(|selection| format!("; historical SBX: {}", selection.kebab()))
            .unwrap_or_default();
        writeln!(
            out,
            "  cohort: {}; condition: {}; requirement: {}{}; outcome: {}",
            s.cohort.kind.kebab(),
            s.cohort.condition.kebab(),
            s.cohort.requirement_set,
            historical,
            s.outcome
        )
        .unwrap();
        writeln!(
            out,
            "  attempts: {} ({})",
            s.attempt_ids.len(),
            s.attempt_ids.join(", ")
        )
        .unwrap();
        let reasons = s
            .reasons
            .iter()
            .map(|r| r.code.as_str())
            .collect::<Vec<_>>();
        writeln!(
            out,
            "  completeness: {}{}",
            format!("{:?}", s.breakdown).to_ascii_uppercase(),
            if reasons.is_empty() {
                String::new()
            } else {
                format!("; reasons: {}", reasons.join(", "))
            }
        )
        .unwrap();
        match s.bindings.iter().rev().find(|b| b.version.is_some()) {
            Some(b) => {
                let generations = s
                    .bindings
                    .iter()
                    .filter_map(|b| b.generation)
                    .collect::<std::collections::BTreeSet<_>>();
                writeln!(
                    out,
                    "  release: {} at {} (generations {})",
                    b.version.as_deref().unwrap_or("?"),
                    b.commit
                        .as_deref()
                        .map(|c| &c[..c.len().min(12)])
                        .unwrap_or("?"),
                    if generations.is_empty() {
                        "?".into()
                    } else {
                        generations
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    }
                )
            }
            None => writeln!(out, "  release: unknown (no pinned attempt binding)"),
        }
        .unwrap();
        if s.cohort.selection.is_some() {
            let sbx: Vec<&str> = s
                .durations
                .keys()
                .filter_map(|k| k.strip_prefix(super::timing::stats::field::CHECK_PREFIX))
                .filter(|c| c.starts_with("sbx."))
                .collect();
            writeln!(
                out,
                "  SBX obligations: {}",
                if sbx.is_empty() {
                    "unknown (no pinned inventory)".to_string()
                } else {
                    sbx.join(", ")
                }
            )
            .unwrap();
            writeln!(
                out,
                "  selected SBX hosts: {}",
                if s.selected_sbx_hosts.is_empty() {
                    "unavailable".to_string()
                } else {
                    s.selected_sbx_hosts.join(", ")
                }
            )
            .unwrap();
        }
        if !s.stops.is_empty() {
            writeln!(out, "  stops (in order): {}", s.stops.join(" -> ")).unwrap();
            for attempt in &s.attempts {
                if attempt.had_failure || attempt.had_block || attempt.had_interruption {
                    writeln!(
                        out,
                        "  elapsed to stop {}: {}",
                        attempt.attempt_id,
                        duration(Some(&attempt.time_to_stop))
                    )
                    .unwrap();
                    if let Some(recovery) = &attempt.recovery_command {
                        writeln!(out, "  recovery command: {recovery}").unwrap();
                    } else {
                        writeln!(out, "  recovery command: unavailable").unwrap();
                    }
                    writeln!(out, "  verified finish: none for this stopped attempt").unwrap();
                }
            }
        }
        writeln!(
            out,
            "  invocations: {}; attempts: {}; retries: {}; recovered: {}",
            s.counts.get("invocations_total").copied().unwrap_or(0),
            s.counts.get("release_attempts_total").copied().unwrap_or(0),
            s.counts.get("retries_total").copied().unwrap_or(0),
            if s.recovery { "yes" } else { "no" }
        )
        .unwrap();
        for job in &s.unacquired_jobs {
            writeln!(out, "  hosted runner not acquired: {job}").unwrap();
        }
        for (title, key) in [
            ("admission", super::timing::stats::field::ADMISSION),
            (
                "  of which Linux SBX export admission",
                super::timing::stats::field::ADMISSION_SBX_EXPORT,
            ),
            (
                "hosted queue/build/download/CI",
                super::timing::stats::field::HOSTED,
            ),
            ("host checks", super::timing::stats::field::HOST_CHECKS),
            ("seal/upload", super::timing::stats::field::SEAL),
            (
                "publish/anonymous verification",
                super::timing::stats::field::PUBLICATION,
            ),
            (
                "pauses between invocations",
                super::timing::stats::field::PAUSE,
            ),
            (
                "recovery (first stop to finish)",
                super::timing::stats::field::RECOVERY,
            ),
            (
                "time to last stop",
                super::timing::stats::field::TIME_TO_STOP,
            ),
        ] {
            if key != super::timing::stats::field::ADMISSION_SBX_EXPORT
                || s.durations.contains_key(key)
            {
                writeln!(out, "  {title}: {}", duration(s.durations.get(key))).unwrap();
            }
        }
        for (key, d) in &s.durations {
            if let Some(check) = key.strip_prefix(super::timing::stats::field::CHECK_PREFIX) {
                writeln!(out, "    check {check}: {}", duration(Some(d))).unwrap();
            }
        }
        // Additive: overlaps the lines above and is never required.
        let images = super::timing::stats::field::IMAGES
            .iter()
            .zip(["build", "tagging dry run", "tag", "anonymous verification"])
            .filter_map(|((_, key), title)| {
                let d = s.durations.get(*key)?;
                Some(format!("{title} {}", duration(Some(d))))
            })
            .collect::<Vec<_>>();
        if !images.is_empty() {
            writeln!(out, "  images: {}", images.join("; ")).unwrap();
        }
        if !s.images_left_out.is_empty() {
            writeln!(
                out,
                "  images left out (WITHOUT_IMAGES): {}",
                s.images_left_out.join(", ")
            )
            .unwrap();
        }
        for (title, key) in [
            (
                "admission-to-finish",
                super::timing::stats::field::ADMISSION_TO_VERIFIED,
            ),
            (
                "active controller time",
                super::timing::stats::field::ACTIVE_CONTROLLER,
            ),
            (
                "preparation (decision to admission)",
                super::timing::stats::field::PREPARATION,
            ),
            (
                "confirmation wait",
                super::timing::stats::field::CONFIRMATION_WAIT,
            ),
            (
                "decision-to-verification",
                super::timing::stats::field::DECISION_TO_VERIFIED,
            ),
        ] {
            if key != super::timing::stats::field::ADMISSION_SBX_EXPORT
                || s.durations.contains_key(key)
            {
                writeln!(out, "  {title}: {}", duration(s.durations.get(key))).unwrap();
            }
        }
        // Per-release targets from decision-to-verification. One sample is a
        // pass or miss for this release only; cohort percentiles are below.
        let total = s
            .durations
            .get(super::timing::stats::field::DECISION_TO_VERIFIED)
            .and_then(|d| d.ms);
        let target = |limit: u64, inclusive: bool| match total {
            Some(ms) if ms < limit || (inclusive && ms == limit) => "PASS",
            Some(_) => "MISS",
            None => "UNMEASURED",
        };
        writeln!(
            out,
            "  targets (this release): under 60 min={}; normal path <=45 min={}",
            target(super::timing::HOUR_MS, false),
            target(super::timing::NORMAL_PATH_TARGET_MS, true)
        )
        .unwrap();
        if total.is_some_and(|ms| ms > super::timing::NORMAL_PATH_TARGET_MS) {
            let largest = s
                .critical_path
                .segments
                .iter()
                .filter_map(|seg| seg.duration.ms.map(|ms| (ms, seg.label.as_str())))
                .max_by_key(|(ms, _)| *ms);
            if let Some((ms, name)) = largest {
                let share = total
                    .map(|t| ms as f64 * 100.0 / t.max(1) as f64)
                    .unwrap_or(0.0);
                writeln!(out, "  next improvement: largest measured critical-path segment is {name} ({}, {:.1}%)", human_ms(ms), share).unwrap();
            }
        }
        writeln!(
            out,
            "  critical path: {} ({})",
            if s.breakdown == super::timing::Verdict::Complete
                && s.critical_path.verdict == super::timing::Verdict::Complete
            {
                duration(Some(&s.critical_path.total))
            } else {
                format!(
                    "unavailable ({})",
                    s.reasons
                        .iter()
                        .map(|r| r.code.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            },
            s.critical_path.verdict.kebab()
        )
        .unwrap();
        if s.critical_path.segments.is_empty() {
            writeln!(out, "    (no traceable segments)").unwrap();
        }
        for seg in &s.critical_path.segments {
            let ids = if seg.event_ids.is_empty() {
                "-".into()
            } else {
                seg.event_ids.join(",")
            };
            let binding = [
                seg.binding.run_id.map(|v| format!("run={v}")),
                seg.binding.run_attempt.map(|v| format!("run_attempt={v}")),
                seg.binding.job_id.map(|v| format!("job={v}")),
                seg.binding.check_id.as_ref().map(|v| format!("check={v}")),
                seg.binding.asset.as_ref().map(|v| format!("asset={v}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
            writeln!(
                out,
                "    {}: {}; source={:?}/{}; {} .. {}; events={}; {}",
                seg.label,
                duration(Some(&seg.duration)),
                seg.source,
                seg.measurement.kebab(),
                seg.start
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "?".into()),
                seg.end
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "?".into()),
                ids,
                binding
            )
            .unwrap();
        }
    }
    writeln!(
        out,
        "\nCohorts (strict keys; cohort kinds are never pooled)"
    )
    .unwrap();
    if a.cohorts.is_empty() {
        writeln!(out, "  (none)").unwrap();
    }
    for c in &a.cohorts {
        render_cohort(&mut out, c);
    }
    if !a.diagnostics.is_empty() {
        writeln!(out, "\nDataset diagnostics:").unwrap();
        for d in &a.diagnostics {
            writeln!(out, "  {}: {}", d.code, d.message).unwrap();
        }
    }
    out
}

fn render_cohort(out: &mut String, c: &CohortStats) {
    use std::fmt::Write as _;
    writeln!(out, "  {}", cohort_key(&c.key)).unwrap();
    writeln!(
        out,
        "    eligible n={}; lineages={}; p50={}; p95={}; max={}; percentile={}",
        c.n,
        c.counts
            .get("decision_lineages_total")
            .copied()
            .unwrap_or(0),
        c.p50_ms.map(human_ms).unwrap_or_else(|| "—".into()),
        c.p95_ms.map(human_ms).unwrap_or_else(|| "—".into()),
        c.max_ms.map(human_ms).unwrap_or_else(|| "—".into()),
        acceptance(c.percentile_status)
    )
    .unwrap();
    let attempts = c.counts.get("release_attempts_total").copied().unwrap_or(0);
    let failed = c
        .counts
        .get("lineages_with_failure_stop")
        .copied()
        .unwrap_or(0);
    let blocked = c
        .counts
        .get("lineages_with_blocked_stop")
        .copied()
        .unwrap_or(0);
    let rec = c.recovery.get("max_ms");
    let within_share = if c.all_lineages_denominator == 0 {
        "UNMEASURED".into()
    } else if c.n < super::timing::MIN_PERCENTILE_SAMPLES {
        // A share of a handful of lineages next to p95=— reads as a result.
        format!(
            "{}/{} (n<{})",
            c.verified_under_hour_numerator,
            c.all_lineages_denominator,
            super::timing::MIN_PERCENTILE_SAMPLES
        )
    } else {
        format!(
            "{:.1}% ({}/{})",
            100.0 * c.verified_under_hour_numerator as f64 / c.all_lineages_denominator as f64,
            c.verified_under_hour_numerator,
            c.all_lineages_denominator
        )
    };
    writeln!(out, "    attempts={attempts}; failed={failed}; blocked={blocked}; recovery(max resolved)={}; within 60 min={within_share}; p95<=50 min={}; max<60 min={}", duration(rec), acceptance(c.p95_target), acceptance(c.under_hour_target)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::timing::validate::testkit::{self, verified_with};
    use crate::release::timing::{Condition, SbxSelection};

    fn analysis(traces: &[testkit::Trace]) -> Analysis {
        let events = traces
            .iter()
            .flat_map(|t| t.events.clone())
            .collect::<Vec<_>>();
        let ledger = testkit::ledger_of(&events);
        analyze(&ledger, &ValidationOptions::default())
    }

    #[test]
    fn complete_fixture_shows_chain_sources_and_explicit_measurement_label() {
        let mut t = verified_with(SbxSelection::MacOnly, 0);
        t.context.condition = Condition::Warm;
        let a = analysis(&[t]);
        let output = render_text(&a);
        assert!(output.contains("SOURCE-OBSERVED"));
        assert!(output.contains("critical path:"));
        assert!(output.contains("events="));
        assert!(output.contains("source="));
        assert!(output.contains("p95<=50 min=UNMEASURED"));
        assert_eq!(a.cohorts.len(), 1);
    }

    #[test]
    fn incomplete_fixture_lists_reasons_and_small_n_never_publishes_percentiles() {
        let mut t = verified_with(SbxSelection::MacOnly, 0);
        t.events
            .retain(|e| e.name() != "receipt.created" && e.name() != "check");
        let a = analysis(&[t]);
        let output = render_text(&a);
        assert!(output.contains("INCOMPLETE") || output.contains("INVALID"));
        assert!(output.contains("receipt-missing"));
        assert_eq!(
            a.cohorts[0].percentile_status,
            super::super::timing::Acceptance::Unmeasured
        );
        assert_eq!(a.cohorts[0].p50_ms, None);
        assert_eq!(a.cohorts[0].p95_ms, None);
    }

    #[test]
    fn mixed_cohort_fixture_keeps_cohort_kinds_separate() {
        let production = verified_with(SbxSelection::MacOnly, 0);
        let mut fault = verified_with(SbxSelection::MacOnly, 0);
        fault.sample = "S2".into();
        fault.attempt = "A2".into();
        fault.invocation = "I2".into();
        fault.context.kind = super::super::timing::CohortKind::FaultWorld;
        for e in &mut fault.events {
            e.sample_id = "S2".into();
            e.attempt_id = "A2".into();
            e.invocation_id = "I2".into();
            e.context.kind = super::super::timing::CohortKind::FaultWorld;
        }
        let a = analysis(&[production, fault]);
        assert_eq!(a.cohorts.len(), 2);
        assert_ne!(a.cohorts[0].key.kind, a.cohorts[1].key.kind);
    }

    #[test]
    fn the_report_carries_every_field_of_the_release_timing_report() {
        // A Linux-selected verified release: release identity, selected SBX
        // obligations, admission apart from decision-to-verification, each
        // phase group as a union, Linux SBX as its own host check, pauses,
        // recovery, per-release targets and an UNMEASURED cohort.
        let a = analysis(&[verified_with(SbxSelection::LinuxSelected, 300)]);
        let output = render_text(&a);
        for needle in [
            "  release: ",
            "SBX obligations: sbx.linux-x64, sbx.macos-arm64",
            "  admission: ",
            "  hosted queue/build/download/CI: ",
            "  host checks: ",
            "    check sbx.linux-x64: ",
            "    check native.linux-x64-docker: ",
            "  seal/upload: ",
            "  publish/anonymous verification: ",
            "  confirmation wait: ",
            "  pauses between invocations: ",
            "  decision-to-verification: ",
            "  targets (this release): under 60 min=",
            "  critical path: ",
            "percentile=UNMEASURED",
        ] {
            assert!(output.contains(needle), "missing {needle:?} in:\n{output}");
        }
        let s = &a.samples[0];
        for key in [
            super::super::timing::stats::field::HOSTED,
            super::super::timing::stats::field::HOST_CHECKS,
            super::super::timing::stats::field::SEAL,
            super::super::timing::stats::field::PUBLICATION,
            "check:sbx.linux-x64",
        ] {
            assert!(s.durations[key].ms.is_some(), "{key} unavailable");
        }
        // Phase groups overlap and are never summed into the total.
        let total = s.durations["decision_to_verified_ms"].ms.unwrap();
        assert!(s.durations["host_checks_ms"].ms.unwrap() <= total);
        // The recorded export exercise is reported inside admission.
        assert!(output.contains("of which Linux SBX export admission: "));
        assert!(!output.contains("of which Linux SBX export admission: unknown"));
        // No export exercise recorded: unavailable, not zero.
        let absent = testkit::verified_full(
            SbxSelection::LinuxSelected,
            300,
            testkit::ExportFixture::Absent,
        );
        let absent = render_text(&analysis(&[absent]));
        assert!(absent.contains("of which Linux SBX export admission: unavailable"));

        // A failed release reports its stop and time to stop, no finish.
        let mut t = verified_with(SbxSelection::LinuxSelected, 300);
        t.events.retain(|e| e.name() != "receipt.created");
        let a = analysis(&[t]);
        let output = render_text(&a);
        assert!(output.contains("targets (this release): under 60 min=UNMEASURED"));
    }

    #[test]
    fn durations_round_instead_of_truncating_across_a_boundary() {
        assert_eq!(human_ms(59_990), "1m 0s");
        assert_eq!(human_ms(59_940), "59.9s");
        assert_eq!(human_ms(3_000_900), "50m 1s");
        assert_eq!(human_ms(1_049), "1.0s");
        assert_eq!(human_ms(999), "999ms");
    }

    #[test]
    fn ten_complete_fixture_samples_are_required_before_percentiles_publish() {
        let traces = (0..10)
            .map(|i| {
                let mut t = verified_with(SbxSelection::MacOnly, 0);
                t.sample = format!("S{i}");
                t.attempt = format!("A{i}");
                t.invocation = format!("I{i}");
                for e in &mut t.events {
                    e.sample_id = t.sample.clone();
                    e.attempt_id = t.attempt.clone();
                    e.invocation_id = t.invocation.clone();
                }
                t
            })
            .collect::<Vec<_>>();
        let a = analysis(&traces[..9]);
        assert_eq!(a.cohorts[0].n, 9);
        assert_eq!(a.cohorts[0].p50_ms, None);
        assert_eq!(a.cohorts[0].p95_ms, None);
        assert_eq!(
            a.cohorts[0].percentile_status,
            super::super::timing::Acceptance::Unmeasured
        );
        // The tenth eligible sample publishes both percentiles.
        let a = analysis(&traces);
        assert_eq!(a.cohorts[0].n, 10);
        assert!(a.cohorts[0].p50_ms.is_some() && a.cohorts[0].p95_ms.is_some());
        assert_eq!(
            a.cohorts[0].percentile_status,
            super::super::timing::Acceptance::Pass
        );
    }
}

#[cfg(test)]
mod json_labels_tests {
    use super::*;
    use crate::release::timing::validate::testkit;

    #[test]
    fn measurement_labels_preserve_critical_path_and_component_names() {
        let analysis = analyze(
            &testkit::current_verified().ledger(),
            &ValidationOptions::default(),
        );
        let original = serde_json::to_value(analysis).unwrap();
        let mut labelled = original.clone();
        add_measurement_labels(&mut labelled);
        let before = &original["samples"][0];
        let after = &labelled["samples"][0];
        for (a, b) in before["critical_path"]["segments"]
            .as_array()
            .unwrap()
            .iter()
            .zip(after["critical_path"]["segments"].as_array().unwrap())
        {
            assert_eq!(a["label"], b["label"]);
            assert!(b["measurement_label"].is_string());
        }
        for (key, group) in before["components"].as_object().unwrap() {
            for (a, b) in group
                .as_array()
                .unwrap()
                .iter()
                .zip(after["components"][key].as_array().unwrap())
            {
                assert_eq!(a["label"], b["label"]);
                assert!(b["measurement_label"].is_string());
                assert!(b["duration"]["label"].is_string());
            }
        }
        assert!(after["durations"]["decision_to_verified_ms"]["label"].is_string());
    }
}
