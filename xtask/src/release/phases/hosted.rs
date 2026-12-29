//! `push`, `dispatch`, `collect` and `native` (design 3.3, 3.4, 7.6, 7.7).

use super::images;
use crate::release::error::{stop, Step, Stop};
use crate::release::forge::{ArtifactInfo, JobTiming, RefWrite, RunInfo};
use crate::release::journal::{Dispatch, KitRecord};
use crate::release::native::{self, NativeJob};
use crate::release::run::Ctx;
use crate::release::timing::{
    self, Binding, Data, Edge, EventInput, LocalTrace, Measurement, Outcome, Stamp,
};
use crate::release::util::{read_json, sha256, sha256_file};
use crate::release::world::VerifiedCi;
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound for hosted work in one invocation; the state is kept.
const HOSTED_LIMIT_MINUTES: i64 = 150;
/// How long a dispatched run may take to become visible.
pub(super) const VISIBILITY_SECONDS: i64 = 180;

/// The item name of the one run that builds every image. Like `ci` it is
/// not an asset: it never becomes a build record or a `SHA256SUMS` line.
pub(super) const IMAGES: &str = "images";

fn hosted_binding(item: &str) -> Binding {
    if matches!(item, "ci" | IMAGES) {
        Binding {
            job_role: Some(item.into()),
            ..Default::default()
        }
    } else {
        Binding::asset(item.trim_start_matches("build."))
    }
}

/// Timing errors are evidence gaps, never release-control errors.
fn timing_gap(ctx: &Ctx, binding: Binding, reason: &str) {
    ctx.timing_event(
        EventInput::instant("hosted", "recorder.diagnostic")
            .with_binding(binding)
            .with_reason(timing::reason::SOURCE_EVIDENCE_MISSING)
            .datum("reason", reason),
    );
}

pub(super) fn controller_wait(ctx: &Ctx, seconds: u64, why: &str) {
    let span = ctx.timing_begin(
        EventInput::interval("hosted", "controller.wait", Binding::default())
            .datum("reason", why)
            .datum("requested_seconds", seconds),
    );
    ctx.w.clock.sleep(seconds);
    ctx.timing_end(span.as_deref(), Outcome::Succeeded, Data::new());
}

pub(super) fn observe_attempt(ctx: &Ctx, item: &str, run: &RunInfo) {
    if run.attempt <= 1 {
        return;
    }
    if history_events(ctx, "hosted.retry").iter().any(|e| {
        e.input.event == "hosted.retry"
            && e.input.binding.run_id == Some(run.id)
            && e.input.binding.run_attempt == Some(run.attempt)
            && e.input.data.get("stage").and_then(|v| v.as_str()) == Some("attempt-observed")
    }) {
        return;
    }
    ctx.timing_event(
        EventInput::instant("hosted", "hosted.retry")
            .with_binding(Binding {
                run_id: Some(run.id),
                run_attempt: Some(run.attempt),
                ..hosted_binding(item)
            })
            .datum("stage", "attempt-observed")
            .datum("status", run.status.clone())
            .datum("previous_attempt", run.attempt - 1),
    );
}

fn reuse_artifact(ctx: &Ctx, event: &str, binding: Binding) {
    let original = history_events(ctx, event).into_iter().rev().find(|e| {
        e.input.event == event
            && e.input.edge == Edge::End
            && e.input.binding.asset == binding.asset
            && e.input.binding.kit_id == binding.kit_id
            && e.input.binding.artifact_id == binding.artifact_id
    });
    if original.is_none() {
        timing_gap(
            ctx,
            binding.clone(),
            "retained artifact has no original transfer/verification timing",
        );
    }
    ctx.timing_event(
        EventInput::reuse("hosted", event, binding)
            .datum("reused_from_event_id", original.map(|e| e.event_id))
            .datum("disposition", "retained-bytes-matched-recorded-digests"),
    );
}

/// Whether this invocation already recorded `event` for exactly this
/// asset/kit/run identity (per-poll rechecks are timed once per invocation).
fn recorded_this_invocation(ctx: &Ctx, event: &str, binding: &Binding) -> bool {
    let Some(recorder) = ctx.timing_recorder() else {
        return false;
    };
    let invocation = recorder.identity().invocation_id;
    history_events(ctx, event).iter().any(|e| {
        e.input.event == event
            && e.invocation_id == invocation
            && e.input.binding.asset == binding.asset
            && e.input.binding.kit_id == binding.kit_id
            && e.input.binding.job_role == binding.job_role
            && e.input.binding.run_id == binding.run_id
            && e.input.binding.run_attempt == binding.run_attempt
    })
}

/// Compare retained bytes with their recorded digests. The first comparison
/// in an invocation is timed; a mismatch is a failed verification
/// (`retained-bytes-mismatch`), never a succeeded one.
fn retained_hash(ctx: &Ctx, binding: Binding, compare: impl FnOnce() -> bool) -> bool {
    if recorded_this_invocation(ctx, "artifact.hash", &binding) {
        return compare();
    }
    let span = ctx.timing_begin(EventInput::interval("hosted", "artifact.hash", binding));
    let matched = compare();
    let mut data = Data::new();
    data.insert("matched".into(), matched.into());
    ctx.timing_end_with(
        span.as_deref(),
        if matched {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        },
        (!matched).then_some("retained-bytes-mismatch"),
        data,
    );
    matched
}

fn measured<T>(ctx: &Ctx, event: &str, binding: Binding, op: impl FnOnce() -> Step<T>) -> Step<T> {
    let parent = binding
        .check_id
        .as_deref()
        .and_then(|id| check_open(ctx, id, "check"));
    measured_in(ctx, event, binding, parent.as_deref(), op)
}

/// `measured` with extra data on the end edge (e.g. `collection_delay_ms`).
fn measured_with<T>(
    ctx: &Ctx,
    event: &str,
    binding: Binding,
    data: Data,
    op: impl FnOnce() -> Step<T>,
) -> Step<T> {
    let parent = binding
        .check_id
        .as_deref()
        .and_then(|id| check_open(ctx, id, "check"));
    measured_in_with(ctx, event, binding, parent.as_deref(), data, op)
}

fn measured_in<T>(
    ctx: &Ctx,
    event: &str,
    binding: Binding,
    parent: Option<&str>,
    op: impl FnOnce() -> Step<T>,
) -> Step<T> {
    measured_in_with(ctx, event, binding, parent, Data::new(), op)
}

fn measured_in_with<T>(
    ctx: &Ctx,
    event: &str,
    binding: Binding,
    parent: Option<&str>,
    data: Data,
    op: impl FnOnce() -> Step<T>,
) -> Step<T> {
    let span = ctx.timing_begin(
        EventInput::interval(
            if event.starts_with("check.") {
                "native"
            } else {
                "hosted"
            },
            event,
            binding,
        )
        .with_parent(parent),
    );
    let result = op();
    if result
        .as_ref()
        .err()
        .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
    {
        return result;
    }
    let outcome = match &result {
        Ok(_) => Outcome::Succeeded,
        Err(e) => stop_outcome(e),
    };
    ctx.timing_end_with(
        span.as_deref(),
        outcome,
        result.as_ref().err().map(|e| e.code.as_str()),
        data,
    );
    result
}

fn stop_outcome(e: &Stop) -> Outcome {
    match e.kind {
        crate::release::error::Kind::Killed | crate::release::error::Kind::Interrupted => {
            Outcome::Interrupted
        }
        crate::release::error::Kind::Blocked => Outcome::Blocked,
        _ => Outcome::Failed,
    }
}

fn artifact_binding(
    ctx: &Ctx,
    asset: &str,
    run: &RunInfo,
    artifact: &ArtifactInfo,
    kit: Option<&str>,
) -> Binding {
    let checkpoint_role = match kit {
        None => "validate.checkpoint",
        Some(id) if ctx.plan.asset(asset).and_then(|a| a.native.as_deref()) == Some(id) => {
            "kit.primary.checkpoint"
        }
        Some(_) => "kit.additional.checkpoint",
    };
    // Artifact API has no creation-attempt field. Attribute a retained kit
    // to its observed successful checkpoint, never the later validator rerun.
    let attempt = history_events(ctx, "hosted.step")
        .into_iter()
        .filter(|e| {
            e.input.event == "hosted.step"
                && e.input.edge == Edge::End
                && e.input.outcome == Some(Outcome::Succeeded)
                && e.input.binding.run_id == Some(run.id)
                && e.input.binding.asset.as_deref() == Some(asset)
                && e.input.binding.kit_id.as_deref() == kit
                && e.input.data.get("role").and_then(|v| v.as_str()) == Some(checkpoint_role)
        })
        .filter_map(|e| e.input.binding.run_attempt)
        .min();
    Binding {
        run_id: Some(run.id),
        run_attempt: attempt,
        artifact_id: Some(artifact.id),
        kit_id: kit.map(str::to_string),
        ..Binding::asset(asset)
    }
}

fn download(ctx: &Ctx, binding: Binding, artifact: &ArtifactInfo, dir: &std::path::Path) -> Step {
    let span = ctx.timing_begin(
        EventInput::interval("hosted", "artifact.download", binding.clone())
            .datum("bytes", artifact.size)
            .datum("artifact_digest", artifact.digest.clone())
            .datum("method", "actions-artifact-download-and-unzip"),
    );
    let result = ctx
        .w
        .forge
        .download_artifact(binding.run_id.unwrap_or_default(), artifact, dir);
    if result
        .as_ref()
        .err()
        .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
    {
        return result;
    }
    ctx.timing_end_with(
        span.as_deref(),
        result
            .as_ref()
            .map(|_| Outcome::Succeeded)
            .unwrap_or_else(stop_outcome),
        result.as_ref().err().map(|e| e.code.as_str()),
        Data::new(),
    );
    result
}

fn api_outcome(conclusion: Option<&str>) -> Outcome {
    match conclusion {
        Some("success") => Outcome::Succeeded,
        Some("skipped" | "neutral") => Outcome::NotApplicable,
        Some("cancelled") => Outcome::Interrupted,
        Some("failure" | "timed_out" | "action_required" | "startup_failure") => Outcome::Failed,
        _ => Outcome::Unknown,
    }
}

/// Semantic names are pinned workflow names, not heuristic command parsing.
fn step_role(name: &str, kits: &[(String, bool)]) -> (String, Option<String>) {
    let role = match name {
        "Build once (cache-free) and sign once" => "produce.build-sign",
        "Attest the shipping bytes" => "produce.asset-attest",
        "Checkpoint the shipping bytes" => "produce.asset-checkpoint",
        "Exact produced bytes (never rebuilt here)" => "validate.download",
        "Verify provenance before executing anything" => "validate.authenticate",
        "Exact-asset smoke, entrypoints and access-reduction suites" => "validate.exact-asset",
        "Build record (bytes, commit, ABI, version, complete smoke inventory)" => "validate.record",
        "Validated release asset" => "validate.checkpoint",
        "Raw smoke evidence" => "validate.raw-evidence",
        _ => "other",
    };
    for (id, primary) in kits {
        let prefix = if *primary {
            "kit.primary"
        } else {
            "kit.additional"
        };
        let suffix = if *primary {
            match name {
                "Native test kit (selected artifact target only)" => Some("build"),
                "Attest the native kit" => Some("attest"),
                "Checkpoint the native kit" => Some("checkpoint"),
                "Native kit payload fetch" => Some("payload-fetch"),
                "Native kit payload verify" => Some("payload-verify"),
                "Native kit test-runner install" => Some("install-runner"),
                "Native kit pack" => Some("pack"),
                _ => None,
            }
        } else if name == format!("Checkpoint availability for {id}") {
            Some("lookup")
        } else if name == format!("Native test kit {id}") {
            Some("build")
        } else if name == format!("Attest native kit {id}") {
            Some("attest")
        } else if name == format!("Checkpoint native kit {id}") {
            Some("checkpoint")
        } else if name == format!("Test-runner install for {id}") {
            Some("install-runner")
        } else if name == format!("Pack native kit {id}") {
            Some("pack")
        } else {
            None
        };
        if let Some(suffix) = suffix {
            return (format!("{prefix}.{suffix}"), Some(id.clone()));
        }
    }
    (
        if name == "Validation test-runner install" {
            "validate.install-runner"
        } else {
            role
        }
        .into(),
        None,
    )
}

fn api_event(
    event: &str,
    edge: Edge,
    span: Option<&str>,
    binding: Binding,
    at: Option<awman_time::DateTime<awman_time::Utc>>,
    source_ref: &str,
) -> EventInput {
    let mut input = EventInput::instant("hosted", event)
        .with_binding(binding)
        .with_stamp(Stamp::api(at, Some(source_ref.into())));
    input.edge = edge;
    input.span_id = span.map(str::to_string);
    if at.is_none() && edge != Edge::NotApplicable {
        input.reason_code = Some(timing::reason::SOURCE_TIME_MISSING.into());
    }
    input
}

/// Pure API -> core mapping, shared by real and fault-world collectors.
fn jobs_trace(
    binding: Binding,
    jobs: &[JobTiming],
    kits: &[(String, bool)],
    source_ref: &str,
    modelled: bool,
    carried: &BTreeSet<u64>,
) -> LocalTrace {
    let mut events = Vec::new();
    let requested = binding.run_attempt.unwrap_or(1);
    // A job listed under this attempt that belongs to an earlier attempt
    // (its own run_attempt is lower, or an earlier inventory already timed
    // the same job ID) was not re-run: its clock belongs to that attempt.
    let is_carried = |j: &JobTiming| j.run_attempt < requested || carried.contains(&j.id);
    // GitHub reports a skipped job (unselected matrix cell, disabled lint)
    // with an empty step list and no execution; it claims no duration.
    let is_skipped = |j: &JobTiming| j.conclusion.as_deref() == Some("skipped");
    let executed = jobs
        .iter()
        .filter(|j| !is_carried(j) && !is_skipped(j))
        .collect::<Vec<_>>();
    let mut complete = !executed.is_empty();
    let job_start = |j: &JobTiming| format!("job:{}:{}:{}", j.run_id, j.run_attempt, j.id);
    let is_produce =
        |j: &JobTiming| j.name.eq_ignore_ascii_case("produce") || j.name.starts_with("Produce ");
    for job in jobs {
        let role = if binding.job_role.as_deref() == Some("ci") {
            "ci"
        } else if is_produce(job) {
            "produce"
        } else if job.name.eq_ignore_ascii_case("validate") || job.name.starts_with("Validate ") {
            "validate"
        } else {
            "unknown"
        };
        let b = Binding {
            job_id: Some(job.id),
            job_role: Some(role.into()),
            runner_id: job.runner_id,
            ..binding.clone()
        };
        let span = job_start(job);
        let metadata = serde_json::json!({ "source_name": job.name, "status": job.status,
            "conclusion": job.conclusion, "runner_name": job.runner_name,
            "runner_group_name": job.runner_group_name, "runner_labels": job.labels,
            "created_at":job.created_at, "scheduled_at":serde_json::Value::Null,
            "scheduling_source":"not reported by GitHub Jobs API", "api_started_at":job.started_at,
            "acquired_at":job.started_at, "completed_at":job.completed_at,
            "annotations":job.annotations });
        let data = metadata.as_object().unwrap().clone();
        if is_carried(job) || is_skipped(job) {
            // A carried-over marker is stamped with the job's own finish (the
            // moment its earlier-attempt result became reusable).
            let (edge, outcome, at, why) = if is_carried(job) {
                (
                    Edge::Reuse,
                    Outcome::Reused,
                    job.completed_at,
                    "listed under this attempt but not re-run; timed in its own attempt",
                )
            } else {
                (
                    Edge::NotApplicable,
                    Outcome::NotApplicable,
                    None,
                    "API reports skipped job; no execution duration claimed",
                )
            };
            events.push(
                api_event("hosted.job", edge, None, b, at, source_ref)
                    .with_outcome(outcome)
                    .with_data(data)
                    .datum("job_run_attempt", job.run_attempt)
                    .datum("reason", why),
            );
            continue;
        }
        if job.started_at.is_none() && job.runner_id.unwrap_or(0) == 0 && job.completed_at.is_some()
        {
            let annotations = job
                .annotations
                .iter()
                .map(|s| crate::release::preflight::record::safe(s))
                .collect::<Vec<_>>();
            events.push(
                api_event(
                    "hosted.job.unacquired",
                    Edge::Instant,
                    None,
                    b.clone(),
                    job.completed_at,
                    source_ref,
                )
                .with_data(data.clone())
                .datum("created_at", job.created_at.map(|t| t.to_rfc3339()))
                .datum("scheduled_at", serde_json::Value::Null)
                .datum("acquired_at", serde_json::Value::Null)
                .datum("completed_at", job.completed_at.map(|t| t.to_rfc3339()))
                .datum("annotations", annotations.clone())
                .datum(
                    "annotation_sha256",
                    sha256(&serde_json::to_vec(&annotations).unwrap_or_default()),
                ),
            );
            let wait = format!("{span}:acquisition");
            for (edge, at) in [(Edge::Begin, job.created_at), (Edge::End, job.completed_at)] {
                events.push(
                    api_event(
                        "hosted.job.acquisition-wait",
                        edge,
                        Some(&wait),
                        b.clone(),
                        at,
                        source_ref,
                    )
                    .datum("deadline_seconds", 900_u64)
                    .datum("runner_acquired", false),
                );
            }
            continue;
        }
        events.push(
            api_event(
                "hosted.job.queued",
                Edge::Instant,
                None,
                b.clone(),
                job.created_at,
                source_ref,
            )
            .with_data(data.clone())
            .datum("created_at", job.created_at.map(|t| t.to_rfc3339()))
            .datum(
                "queue_basis",
                "API created_at; scheduler enqueue not independently reported",
            ),
        );
        events.push(
            api_event(
                "hosted.job",
                Edge::Begin,
                Some(&span),
                b.clone(),
                job.started_at,
                source_ref,
            )
            .with_data(data.clone()),
        );
        events.push(
            api_event(
                "hosted.job",
                Edge::End,
                Some(&span),
                b.clone(),
                job.completed_at,
                source_ref,
            )
            .with_outcome(api_outcome(job.conclusion.as_deref()))
            .with_data(data),
        );
        complete &= job.started_at.is_some()
            && job.completed_at.is_some()
            && !job.steps.is_empty()
            && role != "unknown";
        // GitHub's created_at may precede needs completion. Queue attribution
        // is explicitly an estimate when only terminal inventory was observed.
        // Only a predecessor executed in this same attempt releases this job;
        // a carried-over produce job finished in an earlier attempt.
        let predecessor = (role == "validate")
            .then(|| executed.iter().copied().find(|j| is_produce(j)))
            .flatten();
        let released = predecessor.and_then(|j| j.completed_at).or(job.created_at);
        if let Some(dependency) = predecessor {
            let dependency_span = format!("{span}:dependency");
            let until = job
                .created_at
                .zip(dependency.completed_at)
                .map(|(created, completed)| created.max(completed));
            for (edge, at) in [(Edge::Begin, job.created_at), (Edge::End, until)] {
                let mut e = api_event(
                    "hosted.job.dependency-wait",
                    edge,
                    Some(&dependency_span),
                    b.clone(),
                    at,
                    source_ref,
                )
                .datum("predecessor_job_id", dependency.id)
                .datum("basis", "created-to-needs-release estimate");
                e.stamp.as_mut().unwrap().measurement = Measurement::Estimated;
                events.push(e);
            }
        }
        let queue = format!("{span}:queue");
        for (edge, at) in [(Edge::Begin, released), (Edge::End, job.started_at)] {
            let mut e = api_event(
                "hosted.job.queue",
                edge,
                Some(&queue),
                b.clone(),
                at,
                source_ref,
            )
            .datum("queue_lower_at", released.map(|t| t.to_rfc3339()))
            .datum("queue_upper_at", job.started_at.map(|t| t.to_rfc3339()))
            .datum("queue_basis", "dependency-release-to-start estimate");
            e.stamp.as_mut().unwrap().measurement = Measurement::Estimated;
            events.push(e.with_outcome(Outcome::Succeeded));
        }
        for step in &job.steps {
            let (role, kit) = step_role(&step.name, kits);
            let b = Binding {
                step_number: Some(step.number),
                kit_id: kit,
                ..b.clone()
            };
            let step_span = format!("{span}:step:{}", step.number);
            let skipped = step.conclusion.as_deref() == Some("skipped");
            if skipped {
                events.push(
                    api_event(
                        "hosted.step",
                        Edge::NotApplicable,
                        None,
                        b,
                        step.started_at,
                        source_ref,
                    )
                    .with_parent(Some(&span))
                    .with_outcome(Outcome::NotApplicable)
                    .datum("role", role)
                    .datum("source_name", step.name.clone())
                    .datum(
                        "reason",
                        "API reports skipped; no execution duration claimed",
                    ),
                );
                continue;
            }
            complete &= step.started_at.is_some() && step.completed_at.is_some();
            for (edge, at) in [
                (Edge::Begin, step.started_at),
                (Edge::End, step.completed_at),
            ] {
                events.push(
                    api_event(
                        "hosted.step",
                        edge,
                        Some(&step_span),
                        b.clone(),
                        at,
                        source_ref,
                    )
                    .with_parent(Some(&span))
                    .with_outcome(api_outcome(step.conclusion.as_deref()))
                    .datum("role", role.clone())
                    .datum("source_name", step.name.clone())
                    .datum("status", step.status.clone())
                    .datum("conclusion", step.conclusion.clone())
                    .datum("granularity", "jobs-api-step")
                    .datum(
                        "aggregate",
                        matches!(role.as_str(), "produce.build-sign" | "validate.exact-asset"),
                    ),
                );
            }
        }
    }
    let finish = executed
        .iter()
        .map(|j| j.completed_at)
        .collect::<Option<Vec<_>>>()
        .and_then(|v| v.into_iter().max());
    let started = executed.iter().filter_map(|j| j.created_at).min();
    let span = format!(
        "run:{}:{}",
        binding.run_id.unwrap_or_default(),
        binding.run_attempt.unwrap_or_default()
    );
    events.push(api_event(
        "hosted.run",
        Edge::Begin,
        Some(&span),
        binding.clone(),
        started,
        source_ref,
    ));
    events.push(
        api_event(
            "hosted.run",
            Edge::End,
            Some(&span),
            binding.clone(),
            finish,
            source_ref,
        )
        .with_outcome(
            if !executed.is_empty()
                && executed
                    .iter()
                    .all(|j| j.conclusion.as_deref() == Some("success"))
            {
                Outcome::Succeeded
            } else {
                Outcome::Failed
            },
        ),
    );
    LocalTrace {
        schema: timing::EVENT_SCHEMA,
        binding,
        clock_id: "github-actions-api".into(),
        measurement: if modelled {
            Measurement::Modelled
        } else {
            Measurement::SourceObserved
        },
        events,
        complete,
        loss_count: 0,
    }
}

/// Bounded re-reads of an unsettled or failed job inventory.
const INVENTORY_TRIES: u32 = 3;
const INVENTORY_RETRY_SECONDS: u64 = 5;

/// Every executed job and step has a terminal clock (skipped ones claim none).
fn settled(jobs: &[JobTiming]) -> bool {
    jobs.iter()
        .filter(|j| j.conclusion.as_deref() != Some("skipped"))
        .all(|j| {
            j.completed_at.is_some()
                && j.steps
                    .iter()
                    .filter(|s| s.conclusion.as_deref() != Some("skipped"))
                    .all(|s| s.completed_at.is_some())
        })
}

/// Job IDs an attempt's trace timed itself (not carried-over or skipped).
fn timed_jobs(trace: &LocalTrace) -> Vec<u64> {
    trace
        .events
        .iter()
        .filter(|e| e.event == "hosted.job" && e.edge == Edge::Begin)
        .filter_map(|e| e.binding.job_id)
        .collect()
}

fn collect_job_timings(ctx: &Ctx, item: &str, run: &RunInfo) {
    let Some(recorder) = ctx.timing_recorder() else {
        return;
    };
    let base = Binding {
        workflow: Some(run.workflow.clone()),
        workflow_sha256: ctx
            .w
            .source
            .file_at(
                &ctx.j.commit,
                &format!(".github/workflows/{}", run.workflow),
            )
            .ok()
            .flatten()
            .map(|bytes| sha256(&bytes)),
        run_id: Some(run.id),
        ..hosted_binding(item)
    };
    // Recover every prior attempt on resume, and collect before rerun so
    // failed jobs cannot disappear into the latest-attempt view.
    let mut carried = BTreeSet::new();
    for attempt in 1..=run.attempt {
        let binding = Binding {
            run_attempt: Some(attempt),
            ..base.clone()
        };
        let result = (|| -> anyhow::Result<()> {
            let dir = ctx.store.path("evidence/hosted");
            crate::release::util::private_dir(&dir)?;
            let trace_path = dir.join(format!("{}-{attempt}-trace.json", run.id));
            if trace_path.exists() {
                carried.extend(timed_jobs(&timing::read_trace(&trace_path)?));
                timing::import_trace(&recorder, ctx.w.clock.now(), &trace_path, &binding, None)?;
                return Ok(());
            }
            // A transient API failure, or an inventory read the instant the
            // run completed (null terminal clocks), is retried a bounded
            // number of times before it becomes a permanent, cached gap.
            let mut tries = 0;
            let (retrieved_at, jobs) = loop {
                tries += 1;
                let retrieved_at = ctx.w.clock.now();
                match ctx.w.forge.job_timings(run.id, attempt) {
                    Ok(jobs) if settled(&jobs) || tries >= INVENTORY_TRIES => {
                        break (retrieved_at, jobs)
                    }
                    Err(e) if tries >= INVENTORY_TRIES => return Err(e),
                    // An interrupt is honoured now, never delayed by a retry.
                    Err(e) if ctx.w.interrupted().is_err() => return Err(e),
                    _ => controller_wait(ctx, INVENTORY_RETRY_SECONDS, "job-inventory-settle"),
                }
            };
            // Jobs carried over from an earlier attempt keep their own
            // run_attempt; a later attempt never appears in this inventory.
            anyhow::ensure!(
                jobs.iter()
                    .all(|j| j.run_id == run.id && (1..=attempt).contains(&j.run_attempt)),
                "job identity mismatch"
            );
            let bytes = serde_json::to_vec(
                &serde_json::json!({"run": run, "requested_attempt": attempt, "jobs": jobs}),
            )?;
            let digest = sha256(&bytes);
            let rel = format!("evidence/hosted/{digest}-jobs.json");
            crate::release::util::write_atomic(&ctx.store.path(&rel), &bytes)?;
            crate::release::util::write_json(
                &dir.join(format!("{}-{attempt}-retrieval.json", run.id)),
                &serde_json::json!({
                    "retrieved_at": retrieved_at, "retrieved_finished_at": ctx.w.clock.now(),
                    "source": if ctx.w.production { "github-api-reported" } else { "modelled" },
                    "endpoint": format!("repos/{}/actions/runs/{}/attempts/{attempt}/jobs?per_page=100", ctx.j.repo, run.id),
                    "raw_path": rel, "raw_sha256": digest,
                }),
            )?;
            let kits = ctx
                .plan
                .native
                .iter()
                .filter(|n| binding.asset.as_deref() == Some(&n.asset))
                .map(|n| {
                    (
                        n.id.clone(),
                        ctx.plan.asset(&n.asset).and_then(|a| a.native.as_ref()) == Some(&n.id),
                    )
                })
                .collect::<Vec<_>>();
            let mut trace = jobs_trace(
                binding.clone(),
                &jobs,
                &kits,
                &rel,
                !ctx.w.production,
                &carried,
            );
            carried.extend(timed_jobs(&trace));
            if attempt == 1 {
                // The run API creation clock is distinct from job creation.
                // Legacy RunInfo cannot represent a null clock: its epoch
                // sentinel must not become a fabricated release timestamp.
                let created = (run.created.timestamp() > 0).then_some(run.created);
                if let Some(e) = trace
                    .events
                    .iter_mut()
                    .find(|e| e.event == "hosted.run" && e.edge == Edge::Begin)
                {
                    e.stamp = Some(Stamp::api(created, Some(rel.clone())));
                    if created.is_none() {
                        e.reason_code = Some(timing::reason::SOURCE_TIME_MISSING.into());
                        trace.complete = false;
                    }
                }
            }
            if attempt > 1 {
                ctx.timing_event(
                    EventInput::instant("hosted", "hosted.retry")
                        .with_binding(binding.clone())
                        .datum("stage", "historical-attempt-collected")
                        .datum("previous_attempt", attempt - 1)
                        .datum("jobs_sha256", digest.clone()),
                );
            }
            timing::write_trace(&trace_path, &trace)?;
            timing::import_trace(&recorder, ctx.w.clock.now(), &trace_path, &binding, None)?;
            Ok(())
        })();
        if result.is_err() {
            timing_gap(
                ctx,
                binding,
                "attempt-specific job timing collection failed; see retained snapshot if present",
            );
        }
    }
}

pub(super) fn branch(ctx: &Ctx) -> String {
    ctx.j.push_ref.trim_start_matches("heads/").to_string()
}

pub fn push(ctx: &mut Ctx) -> Step {
    let r = ctx.j.commit.clone();
    if ctx.w.forge.get_ref(&ctx.j.push_ref)?.as_deref() == Some(r.as_str()) {
        return Ok(());
    }
    match ctx.w.forge.push(&r, &ctx.j.push_ref)? {
        RefWrite::Done(_) => Ok(()),
        RefWrite::Rejected(cur) => Err(Stop::new(
            "state-foreign",
            format!(
                "refs/{} points at {}, not the release commit {}",
                ctx.j.push_ref,
                cur.as_deref().unwrap_or("?"),
                &r[..12]
            ),
        )
        .with_remedy(format!(
            "inspect refs/{}; never force it, then run make release SUPERSEDE=1",
            ctx.j.push_ref
        ))),
    }
}

#[derive(Clone)]
pub(super) enum Slot {
    Ci,
    Build(String),
    /// Builds and pushes (by digest) every default agent image.
    Images,
    /// Dry run of the tagging workflow, before the confirmation.
    ImageTagCheck,
    /// Writes the version tag of every sealed image; only the tag phase
    /// uses it.
    ImageTag,
}

impl Slot {
    fn name(&self) -> &str {
        match self {
            Slot::Ci => "ci",
            Slot::Build(a) => a,
            Slot::Images => IMAGES,
            Slot::ImageTagCheck => "images-tag-check",
            Slot::ImageTag => "images-tag",
        }
    }
}

pub(super) fn slot<'c>(ctx: &'c mut Ctx, s: &Slot) -> &'c mut Dispatch {
    match s {
        Slot::Ci => &mut ctx.j.ci.dispatch,
        Slot::Build(a) => &mut ctx.j.builds.entry(a.clone()).or_default().dispatch,
        Slot::Images => &mut ctx.j.images_run.get_or_insert_default().dispatch,
        Slot::ImageTagCheck => &mut ctx.j.images_tag_check.get_or_insert_default().dispatch,
        Slot::ImageTag => &mut ctx.j.images_tag.get_or_insert_default().dispatch,
    }
}

pub(super) fn workflow(ctx: &Ctx, s: &Slot) -> String {
    match s {
        Slot::Ci => ctx.plan.ci.workflow.clone(),
        Slot::Build(_) => ctx.plan.release_workflow.clone(),
        Slot::Images => images::WORKFLOW.into(),
        Slot::ImageTagCheck | Slot::ImageTag => images::TAG_WORKFLOW.into(),
    }
}

pub(super) fn key(ctx: &Ctx, s: &Slot) -> String {
    match s {
        Slot::Ci => ctx.j.key("ci"),
        Slot::Build(a) => format!("build-{}-{a}", ctx.j.short()),
        Slot::Images => ctx.j.key(IMAGES),
        // Bound to the seal: an abandoned attempt at the same commit has the
        // same operation key but another draft, so another seal.
        Slot::ImageTagCheck => {
            let seal = ctx.j.release.seal_sha256.as_deref().unwrap_or_default();
            ctx.j
                .key(&format!("images-tag-check-{}", &seal[..12.min(seal.len())]))
        }
        Slot::ImageTag => ctx.j.key("images-tag"),
    }
}

pub(super) fn inputs(ctx: &Ctx, s: &Slot) -> BTreeMap<String, String> {
    match s {
        Slot::Ci => {
            let mut i = ctx.plan.ci.inputs.clone();
            i.insert("key".into(), key(ctx, s));
            i
        }
        Slot::Build(a) => BTreeMap::from([
            ("asset".to_string(), a.clone()),
            ("version".to_string(), ctx.j.version.clone()),
            ("commit".to_string(), ctx.j.commit.clone()),
            ("key".to_string(), key(ctx, s)),
        ]),
        Slot::Images | Slot::ImageTagCheck | Slot::ImageTag => {
            let mut i = BTreeMap::from([
                ("version".to_string(), ctx.j.version.clone()),
                ("commit".to_string(), ctx.j.commit.clone()),
                ("key".to_string(), key(ctx, s)),
            ]);
            if matches!(s, Slot::Images) {
                i.insert("mode".into(), images::mode(&ctx.j).into());
            }
            if matches!(s, Slot::ImageTagCheck) {
                // There is no Git tag yet to name the seal, and a rehearsal
                // keeps its claim on a branch of its own.
                let claim = crate::release::forge::CLAIM_PREFIX.trim_start_matches("heads/");
                i.insert("dry_run".into(), "true".into());
                i.insert(
                    "seal_sha256".into(),
                    ctx.j.release.seal_sha256.clone().unwrap_or_default(),
                );
                i.insert("state_branch".into(), format!("{claim}{}", ctx.claim_key()));
            }
            i
        }
    }
}

/// Runs carrying this key in their run-name, oldest first. A run for any
/// other commit never matches.
pub(super) fn matching(ctx: &Ctx, s: &Slot) -> Step<Vec<RunInfo>> {
    let k = key(ctx, s);
    let mut runs: Vec<_> = ctx
        .w
        .forge
        .runs(&workflow(ctx, s), &ctx.j.commit)?
        .into_iter()
        .filter(|r| r.title.split_whitespace().any(|t| t == k))
        .collect();
    runs.sort_by_key(|r| r.id);
    Ok(runs)
}

/// Pin the canonical run (lowest ID); cancel our own duplicates so their
/// artifacts can never mix into the seal.
fn attach(ctx: &mut Ctx, s: &Slot, runs: &[RunInfo]) -> Step {
    let canonical = runs[0].id;
    let dups: Vec<u64> = runs[1..].iter().map(|r| r.id).collect();
    for d in &dups {
        ctx.w.forge.cancel(*d)?;
    }
    let d = slot(ctx, s);
    d.run_id = Some(canonical);
    d.acked = true;
    d.duplicates = dups;
    let name = s.name();
    for run in runs {
        ctx.timing_event(
            EventInput::instant("hosted", "hosted.run.attached")
                .with_binding(Binding {
                    run_id: Some(run.id),
                    run_attempt: Some(run.attempt),
                    workflow: Some(run.workflow.clone()),
                    ..hosted_binding(name)
                })
                .datum("canonical_run_id", canonical)
                .datum("duplicate", run.id != canonical)
                .datum("created_at", run.created.to_rfc3339()),
        );
        if run.completed() && !matches!(s, Slot::Images) {
            collect_job_timings(ctx, name, run);
        }
    }
    ctx.progress(
        name,
        format!(
            "{name}: run {canonical} https://github.com/{}/actions/runs/{canonical} attached",
            ctx.j.repo
        ),
    );
    ctx.save()
}

/// Reuse authenticated passing CI evidence for R (design 3.3, 7.2).
fn reuse_ci(ctx: &mut Ctx) -> Step<bool> {
    let mut runs: Vec<_> = ctx
        .w
        .forge
        .runs(&ctx.plan.ci.workflow, &ctx.j.commit)?
        .into_iter()
        .filter(|r| r.succeeded())
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.id));
    for run in runs.into_iter().take(5) {
        if let Ok(v) = verify_ci(ctx, &run) {
            collect_job_timings(ctx, "ci", &run);
            ctx.timing_event(
                EventInput::reuse(
                    "hosted",
                    "hosted.dispatch",
                    Binding {
                        run_id: Some(run.id),
                        run_attempt: Some(run.attempt),
                        ..hosted_binding("ci")
                    },
                )
                .datum("verified_evidence_sha256", sha256(&v.1)),
            );
            ctx.j.ci.dispatch = Dispatch {
                key: key(ctx, &Slot::Ci),
                acked: true,
                run_id: Some(run.id),
                ..Default::default()
            };
            ctx.j.ci.reused = true;
            record_ci(ctx, &run, &v.1);
            ctx.progress(
                "ci",
                format!(
                    "ci: reused verified run {} https://github.com/{}/actions/runs/{}",
                    run.id, ctx.j.repo, run.id
                ),
            );
            ctx.store.log(
                "dispatch",
                &format!("reused CI run {} for {}", run.id, &ctx.j.commit[..12]),
            );
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn dispatch(ctx: &mut Ctx) -> Step {
    if ctx.j.ci.dispatch.run_id.is_none()
        && ctx.j.ci.dispatch.pending_since.is_none()
        && reuse_ci(ctx)?
    {
        ctx.save()?;
    }
    let mut slots = vec![Slot::Ci];
    slots.extend(ctx.plan.assets.iter().map(|a| Slot::Build(a.asset.clone())));
    if !ctx.plan.images.is_empty() {
        slots.push(Slot::Images);
    }
    let git_ref = branch(ctx);
    // Pass 1: attach visible runs, otherwise persist intent, then send.
    for s in &slots {
        if slot(ctx, s).run_id.is_some() {
            continue;
        }
        let found = matching(ctx, s)?;
        if !found.is_empty() {
            attach(ctx, s, &found)?;
            continue;
        }
        let now = ctx.w.clock.now();
        let k = key(ctx, s);
        let d = slot(ctx, s);
        d.key = k;
        d.pending_since = Some(now);
        d.acked = false;
        let name = s.name();
        ctx.progress(name, format!("{name}: waiting for Actions run to appear"));
        ctx.save()?;
        let wf = workflow(ctx, s);
        // The revision that will run is the file at the pushed release ref.
        if ctx.w.forge.workflow_revision(&wf, &git_ref)?.is_none() {
            stop!("workflow-missing", "{wf} does not exist at {git_ref}");
        }
        let span = ctx.timing_begin(
            EventInput::interval("hosted", "hosted.dispatch", hosted_binding(name))
                .datum("workflow", wf.clone())
                .datum("key", key(ctx, s)),
        );
        let result = ctx.w.forge.dispatch(&wf, &git_ref, &inputs(ctx, s));
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
        {
            return result;
        }
        ctx.timing_end_with(
            span.as_deref(),
            match &result {
                Ok(()) => Outcome::Succeeded,
                Err(e) if e.code == "network" => Outcome::Unknown,
                Err(e) => stop_outcome(e),
            },
            result.as_ref().err().map(|e| e.code.as_str()),
            Data::new(),
        );
        match result {
            Ok(()) => {
                slot(ctx, s).acked = true;
                ctx.save()?;
            }
            // Uncertain delivery: keep the intent; visibility decides.
            Err(e) if e.code == "network" => ctx.store.log(
                "dispatch",
                &format!("uncertain dispatch of {}: {}", key(ctx, s), e.message),
            ),
            Err(e) => return Err(e),
        }
    }
    // Pass 2: bounded wait for every run to become visible.
    let started = ctx.w.clock.now();
    loop {
        let mut missing = Vec::new();
        for s in &slots {
            if slot(ctx, s).run_id.is_some() {
                continue;
            }
            let found = matching(ctx, s)?;
            if found.is_empty() {
                missing.push(key(ctx, s));
            } else {
                attach(ctx, s, &found)?;
            }
        }
        if missing.is_empty() {
            break;
        }
        if (ctx.w.clock.now() - started).num_seconds() > VISIBILITY_SECONDS {
            stop!(
                "dispatch-uncertain",
                "no run became visible for {} within {VISIBILITY_SECONDS} s",
                missing.join(", ")
            );
        }
        ctx.w.interrupted()?;
        controller_wait(ctx, 5, "dispatch-visibility");
    }
    ctx.update_claim(None)
}

fn verify_ci(ctx: &mut Ctx, run: &RunInfo) -> Step<(VerifiedCi, Vec<u8>)> {
    let binding = Binding {
        run_id: Some(run.id),
        run_attempt: Some(run.attempt),
        ..hosted_binding("ci")
    };
    let span = ctx.timing_begin(
        EventInput::interval("hosted", "artifact.authenticate", binding.clone())
            .datum("aggregate", true)
            .datum(
                "operations",
                serde_json::json!(["download", "authenticate", "record-verify"]),
            ),
    );
    let result = verify_ci_inner(ctx, run);
    if !result
        .as_ref()
        .err()
        .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
    {
        ctx.timing_end_with(
            span.as_deref(),
            result
                .as_ref()
                .map(|_| Outcome::Succeeded)
                .unwrap_or_else(stop_outcome),
            result.as_ref().err().map(|e| e.code.as_str()),
            Data::new(),
        );
    }
    if let Ok((_, bytes)) = &result {
        ctx.timing_event(
            EventInput::instant("hosted", "artifact.available")
                .with_binding(binding)
                .datum("verified_evidence_sha256", sha256(bytes)),
        );
    }
    result
}

fn verify_ci_inner(ctx: &mut Ctx, run: &RunInfo) -> Step<(VerifiedCi, Vec<u8>)> {
    ctx.event(&format!("verifying CI evidence for run {}", run.id));
    let src = ctx.source_dir()?;
    let out = ctx
        .store
        .path(&format!("ci/verified-{}-{}.json", run.id, run.attempt));
    let (code, bytes) = ctx
        .w
        .tools
        .verify_ci(&src, &ctx.plan_path(), &ctx.j.repo, run.id, &out)?;
    match code {
        0 => {}
        1 => stop!(
            "ci-evidence-invalid",
            "run {} evidence failed verification: {}",
            run.id,
            String::from_utf8_lossy(&bytes)
                .lines()
                .find(|l| l.contains("reason_code"))
                .unwrap_or("")
                .trim()
        ),
        _ => stop!(
            "ci-unavailable",
            "CI evidence of run {} is unavailable",
            run.id
        ),
    }
    let v: VerifiedCi = serde_json::from_slice(&bytes).map_err(|e| {
        Stop::new(
            "ci-evidence-invalid",
            format!("verified evidence of run {}: {e}", run.id),
        )
    })?;
    let j = &ctx.j;
    let bound = v.schema == 1
        && v.outcome == "passed"
        && v.repository_id == j.repository_id
        && v.run_id == run.id
        && v.run_attempt == run.attempt
        && v.tree == j.tree
        && v.commit == j.commit
        && v.manifest_sha256 == j.manifest_sha256
        && v.plan_sha256 == j.plan_sha256
        && v.policy_sha256 == j.policy_sha256
        && !v.cells.is_empty();
    if !bound {
        stop!(
            "ci-evidence-invalid",
            "run {} evidence is not bound to this release's repository, tree, plan and policy",
            run.id
        );
    }
    Ok((v, bytes))
}

fn report_hosted(ctx: &Ctx) {
    let mut items = vec![(
        "ci".to_string(),
        ctx.j.ci.dispatch.run_id,
        ctx.j.ci.verified_sha256.is_some(),
    )];
    items.extend(ctx.plan.assets.iter().map(|a| {
        (
            a.asset.clone(),
            ctx.j.builds.get(&a.asset).and_then(|b| b.dispatch.run_id),
            ctx.j
                .builds
                .get(&a.asset)
                .is_some_and(|b| b.validated.is_some()),
        )
    }));
    if !ctx.plan.images.is_empty() {
        items.push((
            IMAGES.to_string(),
            ctx.j.images_run.as_ref().and_then(|r| r.dispatch.run_id),
            images::complete(&ctx.plan, &ctx.j),
        ));
    }
    for (item, id, verified) in items {
        let Some(id) = id else {
            ctx.progress(&item, format!("{item}: waiting for run ID"));
            continue;
        };
        let link = format!("https://github.com/{}/actions/runs/{id}", ctx.j.repo);
        if verified {
            ctx.progress(&item, format!("{item}: run {id} {link} evidence verified"));
            continue;
        }
        // Status reporting must never change the evidence or the release outcome.
        let Some((run, jobs)) = ctx.w.forge.progress_snapshot(id) else {
            continue;
        };
        let mut detail = format!("{item}: run {id} {link} {}", run.status);
        if matches!(run.status.as_str(), "queued" | "waiting" | "requested") {
            let waited = (ctx.w.clock.now() - run.created).num_seconds().max(0);
            detail.push_str(&format!(
                "; runner not acquired after {waited} s (acquisition deadline 900 s{})",
                if waited >= 900 {
                    "; capacity warning; waiting for GitHub terminal outcome within hosted deadline"
                } else {
                    ""
                }
            ));
        }
        if let Some(conclusion) = &run.conclusion {
            detail.push_str(&format!("/{conclusion}"));
        }
        for job in jobs {
            if job.started_at.is_none() && job.runner_id.is_none() && job.status != "completed" {
                if let Some(created) = job.created_at {
                    let wait = (ctx.w.clock.now() - created).num_seconds().max(0);
                    if wait >= 900 {
                        detail.push_str(&format!("; {} runner not acquired after {wait} s (900 s acquisition deadline exceeded; GitHub terminal outcome pending)", super::super::progress::service_label(&job.name)));
                    }
                }
            }
            detail.push_str(&format!(
                "; {} {}",
                super::super::progress::service_label(&job.name),
                job.status
            ));
            if let Some(step) = job.active_step {
                detail.push_str(&format!(
                    " [{}]",
                    super::super::progress::service_label(&step)
                ));
            }
        }
        ctx.progress(&item, detail);
    }
}

fn record_ci(ctx: &mut Ctx, run: &RunInfo, bytes: &[u8]) {
    ctx.j.ci.verified_sha256 = Some(sha256(bytes));
    ctx.j.ci.run_attempt = run.attempt;
    ctx.j.ci.completed = Some(run.updated);
}

/// Actions whose steps only move bytes or talk to a GitHub service. Their
/// failure after successful compilation/tests is transport, not product.
const TRANSPORT_ACTIONS: &[&str] = &[
    "actions/checkout",
    "actions/upload-artifact",
    "actions/download-artifact",
    "actions/attest-build-provenance",
    "actions/attest-sbom",
    "actions/cache",
    "dtolnay/rust-toolchain",
];

/// The `run` steps of `images.yml` with a transport role: they set up the
/// builder, log in to the registry, or push finished, already tested images,
/// and do nothing else.
pub(in crate::release) const IMAGE_TRANSPORT_STEPS: &[&str] = &[
    "Pinned builder",
    "Pinned SBOM tool",
    "Registry login with this job's token",
    "Push by digest",
];

/// Display names of the transport steps of `workflow` as defined at R. An
/// unnamed step is shown by Actions as `Run <uses>`.
fn transport_steps(ctx: &Ctx, workflow: &str) -> Vec<String> {
    let file = format!(".github/workflows/{workflow}");
    let Ok(Some(bytes)) = ctx.w.source.file_at(&ctx.j.commit, &file) else {
        return Vec::new();
    };
    let Ok(doc) = serde_yaml::from_slice::<serde_yaml::Value>(&bytes) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let jobs = doc["jobs"].as_mapping().cloned().unwrap_or_default();
    for (_, job) in jobs {
        for step in job["steps"].as_sequence().cloned().unwrap_or_default() {
            if let Some(name) = step["name"]
                .as_str()
                .filter(|n| workflow == images::WORKFLOW && IMAGE_TRANSPORT_STEPS.contains(n))
            {
                names.push(name.into());
                continue;
            }
            let Some(uses) = step["uses"].as_str() else {
                continue;
            };
            let action = uses.split('@').next().unwrap_or_default();
            if TRANSPORT_ACTIONS.contains(&action) {
                names.push(
                    step["name"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Run {uses}")),
                );
            }
        }
    }
    names
}

/// Which jobs of a workflow at R only failed because a job they need did.
/// `images.yml` runs its later jobs even then, to say which images are good,
/// and their own failed steps would hide the cause. Without a readable
/// workflow, or for a job it does not name, nothing is a consequence.
struct JobGraph {
    /// Job ID, the literal start of its display name, and what it needs.
    jobs: Vec<(String, String, Vec<String>)>,
}

impl JobGraph {
    fn at(ctx: &Ctx, workflow: &str) -> JobGraph {
        let file = format!(".github/workflows/{workflow}");
        let bytes = ctx.w.source.file_at(&ctx.j.commit, &file).ok().flatten();
        JobGraph::parse(&bytes.unwrap_or_default())
    }

    fn parse(bytes: &[u8]) -> JobGraph {
        let doc: serde_yaml::Value = serde_yaml::from_slice(bytes).unwrap_or_default();
        let jobs = doc["jobs"].as_mapping().cloned().unwrap_or_default();
        let jobs = jobs.iter().filter_map(|(id, job)| {
            let id = id.as_str()?;
            let name = job["name"].as_str().unwrap_or(id);
            let needs = match &job["needs"] {
                serde_yaml::Value::String(one) => vec![one.clone()],
                many => many
                    .as_sequence()
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect(),
            };
            let literal = name.split("${{").next().unwrap_or_default();
            Some((id.to_string(), literal.to_string(), needs))
        });
        JobGraph {
            jobs: jobs.collect(),
        }
    }

    /// The job ID of a display name: the longest literal start wins.
    fn id(&self, name: &str) -> Option<&str> {
        self.jobs
            .iter()
            .filter(|(_, literal, _)| !literal.is_empty() && name.starts_with(literal))
            .max_by_key(|(_, literal, _)| literal.len())
            .map(|(id, _, _)| id.as_str())
    }

    /// Whether the job called `name` needs, at any distance, a job in `failed`.
    fn follows(&self, name: &str, failed: &BTreeSet<String>) -> bool {
        let mut seen = BTreeSet::new();
        let mut pending: Vec<&str> = self.id(name).into_iter().collect();
        while let Some(id) = pending.pop() {
            let needs = self.jobs.iter().filter(|(j, _, _)| j == id);
            for need in needs.flat_map(|(_, _, needs)| needs) {
                if failed.contains(need) {
                    return true;
                }
                if seen.insert(need.as_str()) {
                    pending.push(need);
                }
            }
        }
        false
    }
}

/// The runner's own setup/teardown steps, and transport steps (also their
/// `Post` halves). A name with an expression matches on its literal prefix.
fn is_transport(step: &str, roles: &[String]) -> bool {
    if matches!(step, "Set up job" | "Complete job") {
        return true;
    }
    let step = step.strip_prefix("Post ").unwrap_or(step);
    roles.iter().any(|role| match role.split_once("${{") {
        Some((prefix, _)) => !prefix.is_empty() && step.starts_with(prefix),
        None => step == role,
    })
}

/// Whether this item already had its one automatic rerun.
fn auto_retried<'c>(ctx: &'c mut Ctx, item: &str) -> &'c mut bool {
    match item {
        "ci" => &mut ctx.j.ci.auto_retried,
        IMAGES => &mut ctx.j.images_run.get_or_insert_default().auto_retried,
        build => {
            let asset = build.trim_start_matches("build.").to_string();
            &mut ctx.j.builds.entry(asset).or_default().auto_retried
        }
    }
}

/// Classify a finished, unsuccessful run (design 7.6). Returns `Ok(())`
/// after the one automatic rerun of an infrastructure failure.
pub(super) fn failed_run(ctx: &mut Ctx, item: &str, run: &RunInfo, product_code: &str) -> Step {
    let conclusion = run.conclusion.clone().unwrap_or_default();
    if conclusion == "startup_failure" {
        stop!(
            "workflow-rejected",
            "{} run {} was rejected before any job started (startup_failure)",
            run.workflow,
            run.id
        );
    }
    let jobs = ctx.w.forge.jobs(run.id)?;
    let failed: Vec<_> = jobs
        .iter()
        .filter(|j| {
            matches!(
                j.conclusion.as_deref(),
                Some("failure" | "cancelled" | "timed_out")
            )
        })
        .collect();
    let failed: Vec<_> = if item == IMAGES {
        let graph = JobGraph::at(ctx, &run.workflow);
        let ids: BTreeSet<String> = failed
            .iter()
            .filter_map(|j| graph.id(&j.name).map(str::to_string))
            .collect();
        failed
            .into_iter()
            .filter(|j| !graph.follows(&j.name, &ids))
            .collect()
    } else {
        failed
    };
    // A failed step counts as infrastructure only when the workflow at R
    // (trusted, pinned source) gives it a transport/service role; any other
    // failed step, or an unknown one, is a product failure (fail closed).
    let roles = transport_steps(ctx, &run.workflow);
    let only_transport = |j: &&crate::release::forge::JobInfo| {
        !j.failed_steps.is_empty() && j.failed_steps.iter().all(|s| is_transport(s, &roles))
    };
    if let Some(job) = failed.iter().find(|j| {
        j.conclusion.as_deref() == Some("failure")
            && !j.failed_steps.is_empty()
            && !only_transport(j)
    }) {
        return Err(Stop::new(
            product_code,
            format!(
                "{item}: job `{}` step `{}` failed in run {} attempt {}",
                job.name, job.failed_steps[0], run.id, run.attempt
            ),
        ));
    }
    let infra = !failed.is_empty()
        && failed.iter().all(|j| {
            only_transport(j)
                || (j.failed_steps.is_empty()
                    && (j.conclusion.as_deref() != Some("timed_out")
                        || (j.started_at.is_none() && j.runner_id.is_none())))
        });
    if !infra {
        stop!(
            "build-infrastructure",
            "{item}: run {} ended `{conclusion}` without a classifiable cause; inspect it before retrying",
            run.id
        );
    }
    let already = *auto_retried(ctx, item);
    if !already && ctx.retried.insert(item.to_string()) {
        *auto_retried(ctx, item) = true;
        ctx.save()?;
        ctx.store.log(
            "collect",
            &format!(
                "{item}: infrastructure failure in run {} attempt {}; rerunning failed jobs once",
                run.id, run.attempt
            ),
        );
        ctx.timing_event(
            EventInput::instant("hosted", "hosted.retry")
                .with_binding(Binding {
                    run_id: Some(run.id),
                    run_attempt: Some(run.attempt),
                    ..hosted_binding(item)
                })
                .datum("stage", "before-rerun")
                .datum("classification", "transport")
                .datum(
                    "failed_job_ids",
                    serde_json::json!(failed.iter().map(|j| j.id).collect::<Vec<_>>()),
                ),
        );
        let result = ctx.w.forge.rerun_failed(run.id);
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
        {
            return result;
        }
        ctx.timing_event(
            EventInput::instant("hosted", "hosted.retry")
                .with_binding(Binding {
                    run_id: Some(run.id),
                    run_attempt: Some(run.attempt),
                    ..hosted_binding(item)
                })
                .with_outcome(if result.is_ok() {
                    Outcome::Succeeded
                } else {
                    Outcome::Unknown
                })
                .datum("stage", "rerun-response")
                .datum(
                    "response_code",
                    result.as_ref().err().map(|e| e.code.clone()),
                ),
        );
        result?;
        return Ok(());
    }
    Err(Stop::new("build-infrastructure", format!("{item}: run {} lost its runner again (attempt {}); automatic retry exhausted for this attempt", run.id, run.attempt))
        .with_remedy(format!("inspect run {} and restore hosted capacity; rerun its failed jobs on GitHub when ready, then run make release", run.id)))
}

fn ci_evidence_path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.store.path(&format!(
        "ci/verified-{}-{}.json",
        ctx.j.ci.dispatch.run_id.unwrap_or(0),
        ctx.j.ci.run_attempt
    ))
}

/// The retained verified-CI file must still exist with its recorded digest.
/// The journal records completion but is never the proof (design 7.4): a
/// missing or altered file is re-verified from the pinned run's service
/// record; nothing is rerun. The original completion time is kept, so
/// re-verification never resets the evidence age.
fn ensure_ci_evidence(ctx: &mut Ctx) -> Step {
    ctx.event("checking retained CI evidence");
    let Some(recorded) = ctx.j.ci.verified_sha256.clone() else {
        stop!("state-corrupt", "CI evidence was never verified");
    };
    let ci_binding = Binding {
        run_id: ctx.j.ci.dispatch.run_id,
        run_attempt: Some(ctx.j.ci.run_attempt),
        ..hosted_binding("ci")
    };
    if retained_hash(ctx, ci_binding, || {
        sha256_file(&ci_evidence_path(ctx)).ok().as_deref() == Some(recorded.as_str())
    }) {
        return Ok(());
    }
    let id = ctx
        .j
        .ci
        .dispatch
        .run_id
        .ok_or_else(|| Stop::new("state-corrupt", "CI run was never pinned"))?;
    ctx.store.log(
        "collect",
        &format!("retained CI evidence of run {id} is missing or altered; re-verifying it"),
    );
    let run = ctx.w.forge.run(id)?;
    collect_job_timings(ctx, "ci", &run);
    if !run.succeeded() || run.attempt != ctx.j.ci.run_attempt {
        stop!(
            "hosted-evidence-missing",
            "retained CI evidence of run {id} attempt {} is gone and the run no longer shows that passing attempt",
            ctx.j.ci.run_attempt
        );
    }
    let (_, bytes) = verify_ci(ctx, &run)?;
    let completed = ctx.j.ci.completed;
    record_ci(ctx, &run, &bytes);
    ctx.j.ci.completed = completed.or(ctx.j.ci.completed);
    ctx.save()
}

/// The retained asset bytes and `build.json` must match their recorded
/// digests; otherwise they are re-downloaded from the pinned artifact ID
/// (never rebuilt) and must reproduce exactly the recorded digests.
fn ensure_build_evidence(ctx: &mut Ctx, asset: &str) -> Step {
    ctx.event(&format!(
        "{asset}: checking retained build bytes and record"
    ));
    let b = ctx.j.builds.get(asset).cloned().unwrap_or_default();
    let (Some(sha), Some(json_sha)) = (b.sha256.clone(), b.build_json_sha256.clone()) else {
        stop!("state-corrupt", "{asset} was never validated");
    };
    let kept = ctx.store.path(&format!("assets/{asset}"));
    let dir = ctx.store.path(&format!("assets/{asset}.d"));
    let build_json = dir.join("build.json");
    let binding = Binding {
        run_id: b.dispatch.run_id,
        run_attempt: Some(b.run_attempt),
        artifact_id: b.artifact_id,
        asset_sha256: Some(sha.clone()),
        ..Binding::asset(asset)
    };
    let intact = |p: &std::path::Path, want: &str| sha256_file(p).ok().as_deref() == Some(want);
    let matches = retained_hash(ctx, binding.clone(), || {
        intact(&kept, &sha) && intact(&dir.join(asset), &sha) && intact(&build_json, &json_sha)
    });
    if matches {
        // Reuse and availability are one fact per invocation, not per poll.
        if !recorded_this_invocation(ctx, "artifact.available", &binding) {
            reuse_artifact(ctx, "artifact.download", binding.clone());
            ctx.timing_event(
                EventInput::instant("hosted", "artifact.available").with_binding(binding),
            );
        }
        return Ok(());
    }
    let (Some(run_id), Some(artifact_id)) = (b.dispatch.run_id, b.artifact_id) else {
        stop!("state-corrupt", "{asset} has no pinned run or artifact");
    };
    ctx.store.log(
        "collect",
        &format!("retained evidence of {asset} is missing or altered; re-downloading artifact {artifact_id}"),
    );
    let Some(a) = ctx
        .w
        .forge
        .artifacts(run_id)?
        .into_iter()
        .find(|a| a.id == artifact_id && !a.expired)
    else {
        stop!(
            "hosted-evidence-missing",
            "{asset}: retained evidence is gone and pinned artifact {artifact_id} of run {run_id} is no longer available"
        );
    };
    let _ = std::fs::remove_dir_all(&dir);
    download(ctx, binding.clone(), &a, &dir)?;
    if !intact(&dir.join(asset), &sha) || !intact(&build_json, &json_sha) {
        stop!(
            "build-evidence-invalid",
            "{asset}: pinned artifact {artifact_id} no longer reproduces the recorded asset and build.json digests"
        );
    }
    let v: serde_json::Value = read_json(&build_json)
        .map_err(|e| Stop::new("build-evidence-invalid", format!("{asset}: {e:#}")))?;
    measured(ctx, "artifact.record-verify", binding.clone(), || {
        check_build_json(ctx, asset, &sha, b.size, &v)
    })?;
    if !intact(&kept, &sha) {
        std::fs::copy(dir.join(asset), &kept).map_err(anyhow::Error::from)?;
    }
    ctx.timing_event(EventInput::instant("hosted", "artifact.available").with_binding(binding));
    Ok(())
}

/// Every retained hosted proof the seal freezes, re-authenticated.
pub(super) fn verify_hosted_records(ctx: &mut Ctx) -> Step {
    ensure_ci_evidence(ctx)?;
    let assets: Vec<String> = ctx.plan.assets.iter().map(|a| a.asset.clone()).collect();
    for a in &assets {
        ensure_build_evidence(ctx, a)?;
    }
    images::ensure_evidence(ctx)
}

fn step_ci(ctx: &mut Ctx) -> Step<bool> {
    if ctx.j.ci.verified_sha256.is_some() {
        ensure_ci_evidence(ctx)?;
        return Ok(true);
    }
    let id = ctx
        .j
        .ci
        .dispatch
        .run_id
        .ok_or_else(|| Stop::new("state-corrupt", "CI run was never pinned"))?;
    let run = ctx.w.forge.run(id)?;
    observe_attempt(ctx, "ci", &run);
    if !run.completed() {
        return Ok(false);
    }
    collect_job_timings(ctx, "ci", &run);
    if !run.succeeded() {
        failed_run(ctx, "ci", &run, "ci-failed")?;
        return Ok(false);
    }
    let (_, bytes) = verify_ci(ctx, &run)?;
    record_ci(ctx, &run, &bytes);
    service_stage(ctx, "ci", &run);
    ctx.save()?;
    Ok(true)
}

/// Preserve the service-observation marker used by older status readers.
/// Source clocks and durations come exclusively from the imported trace.
fn service_stage(ctx: &Ctx, item: &str, run: &RunInfo) {
    collect_job_timings(ctx, item, run);
    ctx.timing_event(
        EventInput::instant("hosted", "recorder.diagnostic")
            .with_binding(Binding {
                run_id: Some(run.id),
                run_attempt: Some(run.attempt),
                ..hosted_binding(item)
            })
            .datum("event", "service")
            .datum("source", "attempt-specific-jobs-api"),
    );
}

/// `build.json` must bind the exact bytes, commit, tree and a complete
/// passing smoke inventory (design 7.2).
fn check_build_json(ctx: &Ctx, asset: &str, sha: &str, size: u64, v: &serde_json::Value) -> Step {
    let invalid = |m: &str| {
        Err(Stop::new(
            "build-evidence-invalid",
            format!("{asset}: build.json {m}"),
        ))
    };
    if v["schema"] != 1
        || v["asset"] != asset
        || v["sha256"] != sha
        || v["size"].as_u64() != Some(size)
    {
        return invalid("does not bind these exact bytes");
    }
    if v["commit"] != ctx.j.commit.as_str() || v["tree"] != ctx.j.tree.as_str() {
        return invalid("names another commit or tree");
    }
    let expected: Vec<&str> = v["smoke"]["expected"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t.as_str()).collect())
        .unwrap_or_default();
    let results = v["smoke"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if expected.is_empty() {
        return invalid("has an empty smoke inventory");
    }
    let mut seen = std::collections::BTreeSet::new();
    for r in &results {
        let t = r["test"].as_str().unwrap_or("");
        if !seen.insert(t) {
            return invalid(&format!("reports {t} twice"));
        }
        if r["outcome"] != "passed" {
            return invalid(&format!("reports {t} as {}", r["outcome"]));
        }
    }
    if seen != expected.iter().copied().collect() || expected.len() != seen.len() {
        return invalid("smoke results differ from the expected inventory");
    }
    if ctx.plan.asset(asset).is_some_and(|a| a.abi.is_some()) && v["abi"]["ok"] != true {
        return invalid("has no passing ABI check");
    }
    Ok(())
}

fn step_build(ctx: &mut Ctx, asset: &str) -> Step<bool> {
    let b = ctx.j.builds.get(asset).cloned().unwrap_or_default();
    if b.validated.is_some() {
        ensure_build_evidence(ctx, asset)?;
        return Ok(true);
    }
    let id = b
        .dispatch
        .run_id
        .ok_or_else(|| Stop::new("state-corrupt", format!("{asset} run was never pinned")))?;
    let run = ctx.w.forge.run(id)?;
    observe_attempt(ctx, asset, &run);
    if !run.completed() {
        return Ok(false);
    }
    collect_job_timings(ctx, asset, &run);
    if !run.succeeded() {
        failed_run(ctx, &format!("build.{asset}"), &run, "build-failed")?;
        return Ok(false);
    }
    let artifacts = ctx.w.forge.artifacts(id)?;
    let find = |name: &str| artifacts.iter().find(|a| a.name == name).cloned();
    let a = find(&format!("release-asset-{asset}")).ok_or_else(|| {
        Stop::new(
            "build-evidence-invalid",
            format!("run {id} has no release-asset-{asset} artifact"),
        )
    })?;
    if b.artifact_id.is_some_and(|pinned| pinned != a.id) {
        stop!(
            "retained-bytes-missing",
            "{asset}: pinned artifact {} is gone from run {id}",
            b.artifact_id.unwrap()
        );
    }
    if a.expired {
        stop!(
            "retained-bytes-missing",
            "{asset}: artifact {} of run {id} expired",
            a.id
        );
    }
    let dir = ctx.store.path(&format!("assets/{asset}.d"));
    ctx.event(&format!(
        "{asset}: downloading and verifying artifact {} from run {id}",
        a.id
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut binding = artifact_binding(ctx, asset, &run, &a, None);
    download(ctx, binding.clone(), &a, &dir)?;
    let file = dir.join(asset);
    if !file.is_file() {
        stop!(
            "build-evidence-invalid",
            "{asset}: artifact {} has no {asset}",
            a.id
        );
    }
    let build_json = dir.join("build.json");
    if !build_json.is_file() {
        stop!(
            "build-evidence-invalid",
            "{asset}: artifact {} has no build.json",
            a.id
        );
    }
    let sha = measured(ctx, "artifact.hash", binding.clone(), || {
        Ok(sha256_file(&file)?)
    })?;
    binding.asset_sha256 = Some(sha.clone());
    let size = std::fs::metadata(&file).map_err(anyhow::Error::from)?.len();
    let v: serde_json::Value = read_json(&build_json)
        .map_err(|e| Stop::new("build-evidence-invalid", format!("{asset}: {e:#}")))?;
    measured(ctx, "artifact.record-verify", binding.clone(), || {
        check_build_json(ctx, asset, &sha, size, &v)
    })?;
    let attestation = measured(ctx, "artifact.authenticate", binding.clone(), || {
        ctx.w
            .forge
            .verify_attestation(&file, &ctx.plan.release_workflow, &ctx.j.commit)
    })?;
    // Hashed once: the timing row and the build record share the digest.
    let build_json_sha256 = sha256_file(&build_json)?;
    let kept = ctx.store.path(&format!("assets/{asset}"));
    std::fs::copy(&file, &kept).map_err(anyhow::Error::from)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o700))
            .map_err(anyhow::Error::from)?;
    }
    ctx.timing_event(
        EventInput::instant("hosted", "artifact.available")
            .with_binding(binding.clone())
            .datum("bytes", size)
            .datum("build_json_sha256", build_json_sha256.clone()),
    );
    let mut kit = None;
    let mut additional_kits = BTreeMap::new();
    let ids: Vec<_> = ctx
        .plan
        .native
        .iter()
        .filter(|n| n.asset == asset)
        .map(|n| n.id.clone())
        .collect();
    for nid in ids {
        ctx.event(&format!("{asset}: verifying native kit {nid}"));
        let n = ctx
            .plan
            .native(&nid)
            .cloned()
            .ok_or_else(|| Stop::new("manifest-stale", format!("unknown native {nid}")))?;
        let ka = find(&n.kit_artifact).ok_or_else(|| {
            Stop::new(
                "build-evidence-invalid",
                format!("run {id} has no {} artifact", n.kit_artifact),
            )
        })?;
        let kdir = ctx.store.path(&format!("kits/{nid}.d"));
        let _ = std::fs::remove_dir_all(&kdir);
        let mut kb = artifact_binding(ctx, asset, &run, &ka, Some(&nid));
        kb.asset_sha256 = Some(sha.clone());
        kb.kit_id = Some(nid.clone());
        download(ctx, kb.clone(), &ka, &kdir)?;
        let tar = kdir.join(format!("{}.tar", n.kit_artifact));
        if !tar.is_file() {
            stop!(
                "kit-invalid",
                "artifact {} has no {}.tar",
                ka.id,
                n.kit_artifact
            );
        }
        // Verify before extracting or executing anything (design 7.3).
        // Authentication includes resolving and validating attested metadata;
        // hash/unpack/record children refine this aggregate envelope.
        let auth_span = ctx.timing_begin(
            EventInput::interval("hosted", "artifact.authenticate", kb.clone())
                .datum("aggregate", true),
        );
        let result = (|| -> Step<KitRecord> {
            let att =
                ctx.w
                    .forge
                    .verify_attestation(&tar, &ctx.plan.release_workflow, &ctx.j.commit)?;
            let ksha = measured_in(
                ctx,
                "artifact.hash",
                kb.clone(),
                auth_span.as_deref(),
                || Ok(sha256_file(&tar)?),
            )?;
            kb.kit_archive_sha256 = Some(ksha.clone());
            measured_in(
                ctx,
                "artifact.unpack",
                kb.clone(),
                auth_span.as_deref(),
                || native::safe_extract(&tar, &ctx.store.path(&format!("kits/{nid}"))),
            )?;
            measured_in(
                ctx,
                "artifact.record-verify",
                kb.clone(),
                auth_span.as_deref(),
                || {
                    let k = native::check_kit(
                        &ctx.store.path(&format!("kits/{nid}")),
                        &n,
                        &ctx.j.commit,
                    )?;
                    if k.tree != ctx.j.tree
                        || k.manifest_sha256 != ctx.j.manifest_sha256
                        || k.plan_sha256 != ctx.j.plan_sha256
                        || k.policy_sha256 != ctx.j.policy_sha256
                    {
                        stop!(
                            "kit-invalid",
                            "{nid}: kit source or policy differs from the pinned release plan"
                        );
                    }
                    if let Some(suffix) = k.socket_suffix_bytes {
                        if n.host == "local"
                            && ctx.w.production
                            && !native::LocalHost::new().socket_budget_ok(suffix)
                        {
                            stop!("mac-host", "the kit needs {suffix} socket path bytes below the private root; the canonical root is too long");
                        }
                    }
                    Ok(())
                },
            )?;
            Ok(KitRecord {
                artifact_id: ka.id,
                sha256: ksha,
                metadata_sha256: sha256_file(&ctx.store.path(&format!("kits/{nid}/kit.json")))?,
                attestation: att,
            })
        })();
        if let Ok(record) = &result {
            kb.kit_metadata_sha256 = Some(record.metadata_sha256.clone());
        }
        if !result
            .as_ref()
            .err()
            .is_some_and(|e| e.kind == crate::release::error::Kind::Killed)
        {
            if let Some(span) = auth_span {
                let mut end = EventInput::interval("hosted", "artifact.authenticate", kb.clone())
                    .with_outcome(
                        result
                            .as_ref()
                            .map(|_| Outcome::Succeeded)
                            .unwrap_or_else(stop_outcome),
                    );
                end.edge = Edge::End;
                end.span_id = Some(span);
                end.reason_code = result.as_ref().err().map(|e| e.code.clone());
                ctx.timing_event(end);
            }
        }
        let record = result?;
        ctx.timing_event(EventInput::instant("hosted", "artifact.available").with_binding(kb));
        if ctx.plan.asset(asset).and_then(|a| a.native.as_ref()) == Some(&nid) {
            kit = Some(record);
        } else {
            additional_kits.insert(nid, record);
        }
    }
    let rec = ctx.j.builds.entry(asset.to_string()).or_default();
    rec.artifact_id = Some(a.id);
    rec.sha256 = Some(sha);
    rec.size = size;
    rec.attestation = Some(attestation);
    rec.build_json_sha256 = Some(build_json_sha256);
    rec.kit = kit;
    rec.additional_kits = additional_kits;
    rec.run_attempt = run.attempt;
    rec.validated = Some(run.updated);
    service_stage(ctx, &format!("build.{asset}"), &run);
    ctx.save()?;
    ctx.timing_event(EventInput::instant("hosted", "asset.inputs-released").with_binding(binding));
    Ok(true)
}

pub(crate) fn job(ctx: &Ctx, id: &str) -> Step<Option<NativeJob>> {
    let Some(n) = ctx.plan.native(id).cloned() else {
        return Ok(None);
    };
    let Some(b) = ctx.j.builds.get(&n.asset).filter(|b| b.validated.is_some()) else {
        return Ok(None);
    };
    let kit = if ctx.plan.asset(&n.asset).and_then(|a| a.native.as_deref()) == Some(id) {
        b.kit.as_ref()
    } else {
        b.additional_kits.get(id)
    };
    let Some(kit) = kit else { return Ok(None) };
    let out_dir = ctx.store.path(&format!("native/{id}"));
    crate::release::util::private_dir(&out_dir)?;
    let downloads = if n.host == "local" {
        let cache = ctx.store.path("fixtures");
        let fetch = || native::fetch_downloads(ctx.w.forge.as_ref(), &cache, &n);
        // Polls and seal-phase rechecks reuse verified fixtures; only an
        // actual fetch (or rehash) is a transfer worth a timing row.
        if native::downloads_cached(&cache, &n) {
            fetch()?
        } else {
            measured(ctx, "check.transfer", Binding::check(id), fetch)?
        }
    } else {
        vec![]
    };
    Ok(Some(NativeJob {
        commit: ctx.j.commit.clone(),
        tree: ctx.j.tree.clone(),
        asset: ctx.store.path(&format!("assets/{}", n.asset)),
        asset_sha256: b.sha256.clone().unwrap_or_default(),
        kit_tar: ctx
            .store
            .path(&format!("kits/{id}.d/{}.tar", n.kit_artifact)),
        kit_tar_sha256: kit.sha256.clone(),
        // The attested outer archive stays in BuildRecord.kit; kit-run binds
        // the extracted metadata, whose digest binds all runtime files.
        kit_sha256: kit.metadata_sha256.clone(),
        manifest_sha256: ctx.j.manifest_sha256.clone(),
        plan_sha256: ctx.j.plan_sha256.clone(),
        policy_sha256: ctx.j.policy_sha256.clone(),
        kit_dir: ctx.store.path(&format!("kits/{id}")),
        downloads,
        out_dir,
        deadline_seconds: n.budget_seconds + 300,
        plan: n,
    }))
}

pub(super) fn history_events(ctx: &Ctx, prefix: &str) -> Vec<timing::Event> {
    let Some(recorder) = ctx.timing_recorder() else {
        return vec![];
    };
    match std::fs::read_to_string(recorder.ledger_path()) {
        Ok(text) => {
            // Recorder JSON is compact. Filter candidate catalogue names before
            // decoding large hosted inventories on every scheduler tick; the
            // parsed core Event remains the authority for all matching below.
            let needle = format!("\"event\":\"{prefix}");
            text.lines()
                .filter(|line| line.contains(&needle))
                .filter_map(|line| serde_json::from_str::<timing::Event>(line).ok())
                .filter(|e| e.input.event.starts_with(prefix))
                .collect()
        }
        Err(_) => {
            recorder.latch_loss("native scheduler timing lookup");
            vec![]
        }
    }
}

fn scheduler_events(ctx: &Ctx) -> Vec<timing::Event> {
    let Some(recorder) = ctx.timing_recorder() else {
        return vec![];
    };
    history_events(ctx, "check")
        .into_iter()
        .filter(|e| e.invocation_id == recorder.identity().invocation_id)
        .collect()
}

fn check_open(ctx: &Ctx, id: &str, event: &str) -> Option<String> {
    let events = scheduler_events(ctx);
    events
        .iter()
        .rev()
        .find(|e| {
            e.input.event == event
                && e.input.edge == Edge::Begin
                && e.input.binding.check_id.as_deref() == Some(id)
                && !events
                    .iter()
                    .any(|end| end.input.edge == Edge::End && end.input.span_id == e.input.span_id)
        })
        .and_then(|e| e.input.span_id.clone())
}

fn check_seen(ctx: &Ctx, id: &str, event: &str) -> bool {
    scheduler_events(ctx)
        .iter()
        .any(|e| e.input.event == event && e.input.binding.check_id.as_deref() == Some(id))
}

fn check_binding(ctx: &Ctx, job: &NativeJob) -> Binding {
    let build = ctx.j.builds.get(&job.plan.asset);
    let kit = build.and_then(|b| {
        if ctx
            .plan
            .asset(&job.plan.asset)
            .and_then(|a| a.native.as_deref())
            == Some(&job.plan.id)
        {
            b.kit.as_ref()
        } else {
            b.additional_kits.get(&job.plan.id)
        }
    });
    let previous = history_events(ctx, "check")
        .into_iter()
        .filter(|e| {
            e.input.event == "check"
                && e.input.edge == Edge::Begin
                && e.input.binding.check_id.as_deref() == Some(&job.plan.id)
        })
        .filter_map(|e| e.input.binding.check_attempt)
        .max()
        .unwrap_or(0);
    // Resuming work an earlier invocation started (its durable result,
    // lease or intent) continues that attempt; only a new launch is a new one.
    let continuing = check_open(ctx, &job.plan.id, "check").is_some()
        || (previous > 0 && native::recorded_work(job));
    Binding {
        check_id: Some(job.plan.id.clone()),
        host_id: Some(job.plan.host.clone()),
        check_attempt: Some(if continuing { previous } else { previous + 1 }),
        asset: Some(job.plan.asset.clone()),
        asset_sha256: Some(job.asset_sha256.clone()),
        kit_id: Some(job.plan.id.clone()),
        kit_archive_sha256: kit.map(|k| k.sha256.clone()),
        kit_metadata_sha256: Some(job.kit_sha256.clone()),
        ..Default::default()
    }
}

/// The envelope an earlier invocation opened for this same check attempt,
/// when this invocation is adopting its recorded work.
fn adopted_envelope(ctx: &Ctx, job: &NativeJob, binding: &Binding) -> Option<String> {
    if ctx.hosts.contains_key(&job.plan.id) || !native::recorded_work(job) {
        return None;
    }
    let invocation = ctx.timing_recorder()?.identity().invocation_id;
    history_events(ctx, "check")
        .into_iter()
        .find(|e| {
            e.input.event == "check"
                && e.input.edge == Edge::Begin
                && e.invocation_id != invocation
                && e.input.binding.check_id == binding.check_id
                && e.input.binding.check_attempt == binding.check_attempt
        })
        .map(|e| e.event_id)
}

fn native_import(ctx: &Ctx, job: &NativeJob) {
    let parent = check_open(ctx, &job.plan.id, "check");
    if !import_native_traces(ctx, job, parent.as_deref(), false) {
        timing_gap(
            ctx,
            Binding::check(&job.plan.id),
            "native runtime timing.json missing",
        );
    }
}

/// Import the check's retained traces under `parent`; `controller_only`
/// imports just the controller's own transport traces. Each trace is imported
/// once (by digest), so traces left by a superseded launch are imported
/// unparented before a new envelope opens and never attach to it. Returns
/// whether the runtime `timing.json` was seen.
fn import_native_traces(
    ctx: &Ctx,
    job: &NativeJob,
    parent: Option<&str>,
    controller_only: bool,
) -> bool {
    let Some(recorder) = ctx.timing_recorder() else {
        return true;
    };
    // Bind to the exact asset and kit bytes, not just the check ID.
    let expected = Binding {
        asset_sha256: Some(job.asset_sha256.clone()),
        kit_metadata_sha256: Some(job.kit_sha256.clone()),
        ..Binding::check(&job.plan.id)
    };
    let mut found = false;
    if let Ok(entries) = std::fs::read_dir(&job.out_dir) {
        for file in entries.flatten() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            if (name == "timing.json" && !controller_only)
                || (name.starts_with("timing-controller-") && name.ends_with(".json"))
            {
                found |= name == "timing.json";
                if timing::import_trace(
                    &recorder,
                    ctx.w.clock.now(),
                    &file.path(),
                    &expected,
                    parent,
                )
                .is_err()
                {
                    recorder.latch_loss("native source timing import");
                }
            }
        }
    }
    found
}

fn native_release(ctx: &Ctx, id: &str, outcome: Outcome) {
    let span = check_open(ctx, id, "check");
    ctx.timing_event(
        EventInput::instant("native", "check.slot-released")
            .with_binding(Binding::check(id))
            .with_parent(span.as_deref())
            .with_outcome(outcome),
    );
    if span.is_some() {
        ctx.timing_end(span.as_deref(), outcome, Data::new());
    }
}

/// Recheck durable operator evidence before freezing it into the release.
/// The journal records completion, but cannot replace raw execution proof.
pub(super) fn verify_native_records(ctx: &Ctx) -> Step {
    for n in &ctx.plan.native {
        ctx.event(&format!("{}: checking retained native result", n.id));
        let job = job(ctx, &n.id)?.ok_or_else(|| {
            Stop::new(
                "native-result-invalid",
                format!("{}: missing verified kit", n.id),
            )
        })?;
        let (path, exit) = native::durable(&job).ok_or_else(|| {
            Stop::new(
                "native-result-invalid",
                format!("{}: missing durable execution", n.id),
            )
        })?;
        let actual = native::verify_result(&job, &path, exit)?;
        if ctx.j.native.get(&n.id) != Some(&actual) {
            stop!(
                "native-result-invalid",
                "{}: durable result differs from its recorded digest",
                n.id
            );
        }
    }
    Ok(())
}

/// Start natives whose verified asset and kit exist; poll the running
/// ones. Errors are deferred so hosted work continues.
fn natives_tick(ctx: &mut Ctx) -> Step {
    let ids: Vec<String> = ctx.plan.native.iter().map(|n| n.id.clone()).collect();
    for id in ids {
        if ctx.j.native.get(&id).is_some_and(|r| r.outcome == "passed")
            || ctx
                .deferred
                .iter()
                .any(|d| d.message.starts_with(&format!("{id}:")))
        {
            continue;
        }
        // A recorded product failure is final for this attempt: rerunning
        // until green is not a recovery (design 7.6).
        if let Some(r) = ctx.j.native.get(&id).filter(|r| r.outcome == "failed") {
            let why = r.reason.clone().unwrap_or_default();
            ctx.deferred
                .push(Stop::new("native-failed", format!("{id}: {why}")));
            continue;
        }
        let Some(job) = job(ctx, &id)? else { continue };
        let binding = check_binding(ctx, &job);
        let adopted = adopted_envelope(ctx, &job, &binding);
        // An adopted attempt's inputs were ready (and its slot granted) in
        // the invocation that launched it; never restamp them at resume.
        if adopted.is_none() && !check_seen(ctx, &id, "check.inputs-ready") {
            ctx.timing_event(
                EventInput::instant("native", "check.inputs-ready").with_binding(binding.clone()),
            );
            ctx.timing_begin(EventInput::interval(
                "native",
                "check.slot-wait",
                binding.clone(),
            ));
        }
        if !ctx.hosts.contains_key(&id) {
            let active = ctx
                .hosts
                .keys()
                .filter(|n| {
                    ctx.plan.native(n).is_some_and(|p| p.host == job.plan.host)
                        && !ctx
                            .j
                            .native
                            .get(*n)
                            .is_some_and(|r| r.outcome == "passed" || r.outcome == "failed")
                        && !ctx
                            .deferred
                            .iter()
                            .any(|d| d.message.starts_with(&format!("{n}:")))
                })
                .count();
            if active >= 2 {
                continue;
            }
            let host = ctx.w.hosts.host(&job.plan, ctx.linux_host.as_deref())?;
            ctx.store
                .log("native", &format!("{id} runs on {}", host.describe()));
            ctx.progress(&id, format!("native {id}: starting"));
            ctx.hosts.insert(id.clone(), host);
            let events = scheduler_events(ctx);
            let occupied: Vec<_> = events
                .iter()
                .filter(|e| {
                    e.input.event == "check"
                        && e.input.edge == Edge::Begin
                        && e.input.binding.host_id.as_deref() == Some(&job.plan.host)
                        && !events.iter().any(|end| {
                            end.input.edge == Edge::End && end.input.span_id == e.input.span_id
                        })
                })
                .filter_map(|e| e.input.lane.as_deref())
                .collect();
            let lane = if occupied.contains(&"0") { "1" } else { "0" };
            if let Some(wait) = check_open(ctx, &id, "check.slot-wait") {
                ctx.timing_end(Some(&wait), Outcome::Succeeded, Data::new());
            }
            let mut envelope = EventInput::interval("native", "check", binding.clone())
                .with_lane(lane)
                .datum("deadline_seconds", job.deadline_seconds);
            if adopted.is_none() {
                // Transport traces of a superseded launch are not this attempt's.
                import_native_traces(ctx, &job, None, true);
            }
            if let Some(original) = adopted {
                envelope = envelope
                    .datum("adopted", true)
                    .datum("reused_from_event_id", original.clone())
                    .with_predecessors(vec![original]);
            }
            ctx.timing_begin(envelope);
        }
        // Never blocks on a transfer: an SSH check's remote work runs in its
        // owned worker, so this tick only reads published state.
        let host = &ctx.hosts[&id];
        let result = match host.start(&job, ctx.w) {
            Ok(native::Launch::Pending(..)) => {
                note_stage(ctx, &id, &job)?;
                continue;
            }
            Ok(native::Launch::Started) => {
                if !check_seen(ctx, &id, "check.start") {
                    ctx.timing_event(
                        EventInput::instant("native", "check.start")
                            .with_binding(binding.clone())
                            .with_parent(check_open(ctx, &id, "check").as_deref())
                            .datum("stage", "start-or-adopt"),
                    );
                }
                host.poll(&job, ctx.w)
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(None) => note_stage(ctx, &id, &job)?,
            Ok(Some((path, exit))) => {
                // A staged or started state is never a result: only the
                // durable result.json, verified here, can pass a check.
                let delay = collection_delay(ctx, &job);
                let result = measured_with(ctx, "check.result", binding, delay, || {
                    native::verify_result(&job, &path, exit)
                });
                finish_stage(ctx, &id, true)?;
                native_import(ctx, &job);
                let outcome = result
                    .as_ref()
                    .map(|_| Outcome::Succeeded)
                    .unwrap_or_else(stop_outcome);
                match result {
                    Ok(rec) => {
                        ctx.progress(&id, format!("native {id}: passed"));
                        ctx.j.native.insert(id.clone(), rec);
                        ctx.save()?;
                        // Succeeded only once the passing record is durable.
                        native_release(ctx, &id, outcome);
                    }
                    Err(stop) => {
                        super::super::preflight::cache::invalidate_runtime(
                            &ctx.store
                                .dir
                                .parent()
                                .expect("state root")
                                .join("readiness-cache.json"),
                            (job.plan.host == "ssh")
                                .then_some(ctx.linux_host.as_deref())
                                .flatten(),
                        );
                        native_release(ctx, &id, outcome);
                        // A failed/invalid result is retained for review but
                        // never counts as passed.
                        let retained = ctx.store.path(&format!(
                            "native/{id}-rejected-{}",
                            crate::release::util::random_id()?
                        ));
                        std::fs::rename(&job.out_dir, &retained).map_err(anyhow::Error::from)?;
                        crate::release::util::private_dir(&job.out_dir)?;
                        let kept = retained.join(path.file_name().ok_or_else(|| {
                            Stop::new("native-result-invalid", "result has no file name")
                        })?);
                        if matches!(
                            stop.kind,
                            crate::release::error::Kind::Failed
                                | crate::release::error::Kind::Blocked
                        ) {
                            ctx.j.native.insert(
                                id.clone(),
                                crate::release::journal::NativeRecord {
                                    outcome: if stop.kind == crate::release::error::Kind::Failed {
                                        "failed"
                                    } else {
                                        "blocked"
                                    }
                                    .into(),
                                    result_sha256: sha256_file(&kept).unwrap_or_default(),
                                    asset_sha256: job.asset_sha256.clone(),
                                    kit_sha256: job.kit_sha256.clone(),
                                    reason: Some(stop.message.clone()),
                                    ..Default::default()
                                },
                            );
                            ctx.save()?;
                        }
                        ctx.deferred.push(Stop {
                            message: format!("{id}: {}", stop.message),
                            ..stop
                        });
                    }
                }
            }
            Err(stop) if stop.kind == crate::release::error::Kind::Killed => return Err(stop),
            Err(stop) => {
                super::super::preflight::cache::invalidate_runtime(
                    &ctx.store
                        .dir
                        .parent()
                        .expect("state root")
                        .join("readiness-cache.json"),
                    (job.plan.host == "ssh")
                        .then_some(ctx.linux_host.as_deref())
                        .flatten(),
                );
                native_import(ctx, &job);
                finish_stage(ctx, &id, false)?;
                native_release(ctx, &id, stop_outcome(&stop));
                if stop.kind == crate::release::error::Kind::Failed {
                    ctx.j.native.insert(
                        id.clone(),
                        crate::release::journal::NativeRecord {
                            outcome: "failed".into(),
                            asset_sha256: job.asset_sha256.clone(),
                            kit_sha256: job.kit_sha256.clone(),
                            reason: Some(stop.message.clone()),
                            ..Default::default()
                        },
                    );
                    ctx.save()?;
                }
                ctx.deferred.push(Stop {
                    message: format!("{id}: {}", stop.message),
                    ..stop
                });
            }
        }
    }
    Ok(())
}

/// Record a native check's stage in the journal on transitions only (WI 0140
/// §2.6); progress detail goes to the terminal. Never evidence.
fn note_stage(ctx: &mut Ctx, id: &str, job: &NativeJob) -> Step {
    let Some(host) = ctx.hosts.get(id) else {
        return Ok(());
    };
    let Some((stage, detail)) = host.stage(job) else {
        return Ok(());
    };
    let blobs: Vec<crate::release::journal::BlobRecord> = host
        .blobs(job)
        .into_iter()
        .map(|b| crate::release::journal::BlobRecord {
            role: b.role,
            sha256: b.sha256,
            bytes: b.bytes,
            reused: b.reused,
        })
        .collect();
    let described = host.describe();
    ctx.progress(id, format!("native {id}: {} ({detail})", stage.as_str()));
    let current = ctx.j.native_stage.get(id);
    if current.is_some_and(|s| s.stage == stage.as_str() && s.blobs == blobs) {
        return Ok(());
    }
    let allocation = ["lease.json", "intent.json"].iter().find_map(|f| {
        crate::release::util::read_json::<serde_json::Value>(&job.out_dir.join(f))
            .ok()
            .and_then(|v| v["allocation"].as_str().map(str::to_string))
    });
    let since = if current.is_some_and(|s| s.stage == stage.as_str()) {
        current.and_then(|s| s.since)
    } else {
        Some(ctx.w.clock.now())
    };
    ctx.j.native_stage.insert(
        id.to_string(),
        crate::release::journal::NativeStage {
            stage: stage.as_str().into(),
            since,
            host: Some(described),
            allocation,
            blobs,
        },
    );
    ctx.save()
}

/// A check's remote work ended: `done` once a result came back, otherwise
/// its stage is dropped (a resume starts it from its intent or lease).
fn finish_stage(ctx: &mut Ctx, id: &str, returned: bool) -> Step {
    let changed = if returned {
        let now = ctx.w.clock.now();
        let entry = ctx.j.native_stage.entry(id.to_string()).or_default();
        let changed = entry.stage != "done";
        if changed {
            entry.stage = "done".into();
            entry.since = Some(now);
        }
        changed
    } else {
        ctx.j.native_stage.remove(id).is_some()
    };
    if changed {
        ctx.save()?;
    }
    Ok(())
}

/// Delayed collection: controller verification start minus the remote
/// finish the supervisor reported (host clock, whole seconds). Absent for
/// local checks and when the host gave no finish time.
fn collection_delay(ctx: &Ctx, job: &NativeJob) -> Data {
    let finished = std::fs::read_to_string(job.out_dir.join("remote-finished-at"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    finished
        .map(|at| collection_delay_data(ctx.w.clock.now().timestamp_millis(), at))
        .unwrap_or_default()
}

fn collection_delay_data(now_ms: i64, remote_seconds: i64) -> Data {
    let mut data = Data::new();
    data.insert(
        "collection_delay_source".into(),
        "remote-exit-mtime-vs-controller-clock".into(),
    );
    match remote_seconds
        .checked_mul(1000)
        .and_then(|at| now_ms.checked_sub(at))
    {
        Some(delay) if delay >= 0 => {
            data.insert("collection_delay_ms".into(), serde_json::json!(delay));
        }
        Some(delay) => {
            data.insert(
                "collection_clock_offset_ms".into(),
                serde_json::json!(delay),
            );
            data.insert(
                "collection_delay_unavailable".into(),
                "remote exit timestamp is ahead of controller clock; skew is not corrected".into(),
            );
        }
        None => {
            data.insert(
                "collection_delay_unavailable".into(),
                "remote exit timestamp is outside the representable clock range".into(),
            );
        }
    }
    data
}

/// Stop every native check worker (interrupt path). Returns the checks whose
/// worker was still draining when `within` ran out. Intents and leases stay
/// on disk, so the next invocation adopts or cleans exactly those
/// allocations.
pub(crate) fn drain_natives(ctx: &mut Ctx, within: std::time::Duration) -> Vec<String> {
    let until = std::time::Instant::now() + within;
    ctx.hosts
        .iter()
        .filter(|(_, host)| {
            let left = until.saturating_duration_since(std::time::Instant::now());
            !host.drain(left)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// The operator interrupted: stop the owned native workers (their uploads
/// and remote commands are killed; intents and leases are kept), bounded by
/// the worker join budget, then stop.
fn interrupted(ctx: &mut Ctx) -> Step {
    if let Err(stop) = ctx.w.interrupted() {
        let within = std::time::Duration::from_secs(native::staging::JOIN_SECONDS);
        let draining = drain_natives(ctx, within);
        if !draining.is_empty() {
            ctx.event(&format!(
                "native workers still stopping after {} s: {}; their allocations are reconciled on resume",
                within.as_secs(),
                draining.join(", ")
            ));
        }
        return Err(stop);
    }
    Ok(())
}

pub fn collect(ctx: &mut Ctx) -> Step {
    let started = ctx.w.clock.now();
    loop {
        interrupted(ctx)?;
        let mut done = step_ci(ctx)?;
        let assets: Vec<String> = ctx.plan.assets.iter().map(|a| a.asset.clone()).collect();
        for a in &assets {
            done &= step_build(ctx, a)?;
        }
        done &= images::step(ctx)?;
        natives_tick(ctx)?;
        report_hosted(ctx);
        if done {
            return Ok(());
        }
        if (ctx.w.clock.now() - started).num_minutes() > HOSTED_LIMIT_MINUTES {
            stop!(
                "timeout",
                "hosted work is still unfinished after {HOSTED_LIMIT_MINUTES} min; runs are kept"
            );
        }
        controller_wait(ctx, ctx.w.poll_seconds, "hosted-poll");
    }
}

pub fn native_phase(ctx: &mut Ctx) -> Step {
    loop {
        interrupted(ctx)?;
        natives_tick(ctx)?;
        // A check with a recorded stage is reported by natives_tick, with its
        // detail (staging, running, …); a stage is never a result.
        for n in &ctx.plan.native {
            if let Some(record) = ctx.j.native.get(&n.id) {
                ctx.progress(&n.id, format!("native {}: {}", n.id, record.outcome));
            } else if !ctx.j.native_stage.contains_key(&n.id) {
                ctx.progress(&n.id, format!("native {}: running", n.id));
            }
        }
        let all = ctx.plan.native.iter().all(|n| {
            ctx.j
                .native
                .get(&n.id)
                .is_some_and(|r| r.outcome == "passed")
        });
        if all {
            return Ok(());
        }
        let open = ctx.plan.native.iter().any(|n| {
            !ctx.j
                .native
                .get(&n.id)
                .is_some_and(|r| r.outcome == "passed" || r.outcome == "failed")
                && !ctx
                    .deferred
                    .iter()
                    .any(|d| d.message.starts_with(&format!("{}:", n.id)))
        });
        if !open {
            // Report the first cause; completed checks stay recorded.
            return Err(ctx.deferred.remove(0));
        }
        controller_wait(ctx, ctx.w.poll_seconds.min(10), "native-poll");
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    #[test]
    fn collection_clock_skew_is_unavailable_instead_of_a_fabricated_zero_delay() {
        let normal = collection_delay_data(2500, 1);
        assert_eq!(normal["collection_delay_ms"], 1500);
        let skewed = collection_delay_data(1000, 2);
        assert!(!skewed.contains_key("collection_delay_ms"));
        assert_eq!(skewed["collection_clock_offset_ms"], -1000);
        assert!(skewed.contains_key("collection_delay_unavailable"));
        let corrupt = collection_delay_data(1000, i64::MAX);
        assert!(!corrupt.contains_key("collection_delay_ms"));
        assert!(corrupt.contains_key("collection_delay_unavailable"));
    }
    use crate::release::forge::StepTiming;
    use crate::release::timing::{Identity, Recorder, RecorderConfig, Source, Verdict};
    use awman_test_support::TestSandbox;

    fn job() -> JobTiming {
        let t = |s| Some(timing::validate::testkit::t(s));
        JobTiming {
            id: 42,
            run_id: 9,
            run_attempt: 2,
            name: "Produce awman-macos-arm64".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            created_at: t(0),
            started_at: t(10),
            completed_at: t(30),
            runner_id: Some(7),
            runner_name: Some("Hosted Agent".into()),
            labels: vec!["macos-15".into()],
            runner_group_name: Some("GitHub Actions".into()),
            annotations: vec![],
            steps: vec![StepTiming {
                number: 3,
                name: "Native test kit native.macos-arm64-apple".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                started_at: t(11),
                completed_at: t(29),
            }],
        }
    }
    fn binding() -> Binding {
        Binding {
            run_id: Some(9),
            run_attempt: Some(2),
            ..Binding::asset("awman-macos-arm64")
        }
    }

    #[test]
    fn unacquired_jobs_retain_source_clocks_and_annotations_without_a_queue() {
        let mut j = job();
        j.started_at = None;
        j.runner_id = None;
        j.steps.clear();
        j.conclusion = Some("failure".into());
        j.annotations = vec!["Hosted runner capacity exhausted".into()];
        let trace = jobs_trace(
            binding(),
            &[j],
            &[],
            "jobs-api-source",
            true,
            &BTreeSet::new(),
        );
        assert!(trace
            .events
            .iter()
            .any(|e| e.event == "hosted.job.unacquired"
                && e.data["annotations"][0] == "Hosted runner capacity exhausted"));
        assert!(trace
            .events
            .iter()
            .any(|e| e.event == "hosted.job.acquisition-wait" && e.edge == Edge::End));
        assert!(!trace
            .events
            .iter()
            .any(|e| e.event == "hosted.job.queue" || e.event == "hosted.job"));
    }

    #[test]
    fn skipped_ci_jobs_claim_no_interval_and_do_not_fail_a_successful_run() {
        // Shape of a real successful CI run: unselected matrix cells are
        // "skipped" with empty steps and clocks that may run backwards.
        let t = |s| Some(timing::validate::testkit::t(s));
        let mut ran = job();
        ran.name = "Test (ubuntu-22.04)".into();
        let mut skipped = job();
        skipped.id = 43;
        skipped.name = "Lint".into();
        skipped.conclusion = Some("skipped".into());
        skipped.started_at = t(20);
        skipped.completed_at = t(19);
        skipped.steps.clear();
        let ci = Binding {
            job_role: Some("ci".into()),
            ..binding()
        };
        let trace = jobs_trace(
            ci,
            &[ran, skipped],
            &[],
            "jobs.json",
            false,
            &BTreeSet::new(),
        );
        assert!(trace.complete);
        let jobs = trace
            .events
            .iter()
            .filter(|e| e.event == "hosted.job" && e.binding.job_id == Some(43))
            .collect::<Vec<_>>();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].edge, Edge::NotApplicable);
        let end = trace
            .events
            .iter()
            .find(|e| e.event == "hosted.run" && e.edge == Edge::End)
            .unwrap();
        assert_eq!(end.outcome, Some(Outcome::Succeeded));
        assert_eq!(end.stamp.as_ref().unwrap().at, t(30));
    }

    #[test]
    fn rerun_inventories_time_only_jobs_executed_in_the_requested_attempt() {
        let t = |s| Some(timing::validate::testkit::t(s));
        let mut produce = job();
        produce.name = "produce".into();
        produce.run_attempt = 1;
        let mut validate = job();
        validate.id = 44;
        validate.name = "validate".into();
        validate.created_at = t(100);
        validate.started_at = t(110);
        validate.completed_at = t(130);
        // Both API shapes: the carried job keeps attempt 1, or is re-listed
        // under attempt 2 with an ID an earlier inventory already timed.
        let relisted = JobTiming {
            run_attempt: 2,
            ..produce.clone()
        };
        for (jobs, carried) in [
            (vec![produce.clone(), validate.clone()], BTreeSet::new()),
            (vec![relisted, validate.clone()], BTreeSet::from([42])),
        ] {
            let trace = jobs_trace(binding(), &jobs, &[], "jobs.json", false, &carried);
            let of = |id: u64| {
                trace
                    .events
                    .iter()
                    .filter(move |e| e.binding.job_id == Some(id))
                    .collect::<Vec<_>>()
            };
            let produce_rows = of(42);
            assert_eq!(produce_rows.len(), 1);
            assert_eq!(produce_rows[0].edge, Edge::Reuse);
            assert!(of(44)
                .iter()
                .all(|e| e.event != "hosted.job.dependency-wait"));
            let queue = of(44)
                .into_iter()
                .find(|e| e.event == "hosted.job.queue" && e.edge == Edge::Begin)
                .unwrap();
            assert_eq!(queue.stamp.as_ref().unwrap().at, t(100));
            let begin = trace
                .events
                .iter()
                .find(|e| e.event == "hosted.run" && e.edge == Edge::Begin)
                .unwrap();
            assert_eq!(begin.stamp.as_ref().unwrap().at, t(100));
        }
    }

    #[test]
    fn hosted_jobs_map_attempts_runners_and_both_kit_identities_without_command_guesses() {
        let kits = vec![
            ("native.macos-arm64".into(), true),
            ("native.macos-arm64-apple".into(), false),
        ];
        let trace = jobs_trace(
            binding(),
            &[job()],
            &kits,
            "evidence/jobs.json",
            false,
            &BTreeSet::new(),
        );
        assert!(trace.complete);
        let step = trace
            .events
            .iter()
            .find(|e| e.event == "hosted.step" && e.edge == Edge::Begin)
            .unwrap();
        assert_eq!(step.data["role"], "kit.additional.build");
        assert_eq!(
            step.binding.kit_id.as_deref(),
            Some("native.macos-arm64-apple")
        );
        assert_eq!(
            (
                step.binding.run_id,
                step.binding.run_attempt,
                step.binding.job_id,
                step.binding.step_number
            ),
            (Some(9), Some(2), Some(42), Some(3))
        );
        assert_eq!(
            step.stamp.as_ref().unwrap().source,
            Source::GithubApiReported
        );
        assert_eq!(
            step.stamp.as_ref().unwrap().source_ref.as_deref(),
            Some("evidence/jobs.json")
        );
        let job_event = trace
            .events
            .iter()
            .find(|e| e.event == "hosted.job")
            .unwrap();
        assert_eq!(
            job_event.data["runner_labels"],
            serde_json::json!(["macos-15"])
        );
        assert_eq!(
            step_role("Native test kit (selected artifact target only)", &kits),
            (
                "kit.primary.build".into(),
                Some("native.macos-arm64".into())
            )
        );
        let linux = vec![
            ("native.linux-x64".into(), true),
            ("native.linux-x64-docker".into(), false),
        ];
        assert_eq!(
            step_role("Attest native kit native.linux-x64-docker", &linux),
            (
                "kit.additional.attest".into(),
                Some("native.linux-x64-docker".into())
            )
        );
        assert_eq!(
            step_role("Native kit payload verify", &linux).0,
            "kit.primary.payload-verify"
        );
        let modelled = jobs_trace(
            binding(),
            &[job()],
            &kits,
            "evidence/jobs.json",
            true,
            &BTreeSet::new(),
        );
        assert_eq!(modelled.measurement, Measurement::Modelled);
    }

    #[test]
    fn missing_hosted_steps_import_as_incomplete_instead_of_zero_time_success() {
        let s = TestSandbox::named("release::hosted::missing-step-timing");
        let mut job = job();
        job.steps.clear();
        let trace = jobs_trace(
            binding(),
            &[job],
            &[],
            "evidence/jobs.json",
            false,
            &BTreeSet::new(),
        );
        assert!(!trace.complete);
        let path = s.root().join("trace.json");
        timing::write_trace(&path, &trace).unwrap();
        let ledger = s.root().join("timings.jsonl");
        let recorder = Recorder::open(RecorderConfig {
            ledger: ledger.clone(),
            identity: Identity {
                sample_id: "sample".into(),
                attempt_id: "attempt".into(),
                invocation_id: "invocation".into(),
                ..Default::default()
            },
            invocation_utc: timing::validate::testkit::t(40),
            invocation_instant: std::time::Instant::now(),
            real_world: true,
        })
        .unwrap();
        timing::import_trace(
            &recorder,
            timing::validate::testkit::t(40),
            &path,
            &binding(),
            None,
        )
        .unwrap();
        let validation = timing::validate(
            &timing::load_ledgers(&[ledger]).unwrap(),
            &Default::default(),
        );
        assert_eq!(validation.samples[0].breakdown, Verdict::Incomplete);
        assert!(validation.samples[0]
            .reasons
            .iter()
            .any(|d| d.code == timing::reason::SOURCE_EVIDENCE_MISSING));
    }

    #[test]
    fn missing_step_finish_stays_null_and_skipped_steps_claim_no_execution() {
        let mut job = job();
        job.steps[0].completed_at = None;
        let trace = jobs_trace(
            binding(),
            &[job.clone()],
            &[],
            "jobs.json",
            false,
            &BTreeSet::new(),
        );
        assert!(!trace.complete);
        let end = trace
            .events
            .iter()
            .find(|e| e.event == "hosted.step" && e.edge == Edge::End)
            .unwrap();
        assert_eq!(end.stamp.as_ref().unwrap().at, None);
        assert_eq!(
            end.reason_code.as_deref(),
            Some(timing::reason::SOURCE_TIME_MISSING)
        );
        job.steps[0].conclusion = Some("skipped".into());
        job.steps[0].started_at = None;
        let trace = jobs_trace(binding(), &[job], &[], "jobs.json", false, &BTreeSet::new());
        assert!(trace
            .events
            .iter()
            .any(|e| e.event == "hosted.step" && e.edge == Edge::NotApplicable));
        assert!(!trace
            .events
            .iter()
            .any(|e| e.event == "hosted.step" && e.edge == Edge::Begin));
    }
}

/// WI 0140 §2.6: a held upload never stalls the collector.
#[cfg(test)]
mod staging_tests {
    use crate::release::forge_dir::{self, upload_release_marker, Dir, NativeScript};
    use crate::release::journal::{StateRoot, Store};
    use crate::release::run;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const PLAN: &str = include_str!("../../../tests/release_contract/fixtures/release-plan.json");
    const VERSION: &str = crate::release::rehearse::VERSION;
    const HELD: &str = "native.linux-x64";

    fn journal(world: &Path) -> Option<crate::release::journal::Journal> {
        let root = StateRoot::new(world.join("state")).ok()?;
        Store::view(&root.version_dir(VERSION))
            .load()
            .ok()
            .flatten()
    }

    fn invoke(
        world: &Path,
        interrupted: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<crate::release::error::Step> {
        let world = world.to_path_buf();
        std::thread::spawn(move || {
            let w = forge_dir::world(&world, interrupted);
            StateRoot::new(world.join("state"))
                .and_then(|root| run::run(&w, &root, &run::Options::default()))
        })
    }

    #[test]
    fn native_worker_errors_invalidate_only_the_affected_hosts_readiness() {
        use crate::release::preflight::cache::{CacheEntry, CacheKey};
        use crate::release::preflight::record::HostRef;
        {
            let op = "native_run:native.linux-x64";
            let s = awman_test_support::TestSandbox::for_test(
                awman_test_support::TestCase::component("release::hosted::readiness_failure"),
            );
            let world = s.root().join("world");
            forge_dir::seed(&world, VERSION, serde_json::from_str(PLAN).unwrap());
            let dir = Dir {
                path: world.clone(),
            };
            let host = crate::release::rehearse::LINUX_HOST;
            dir.with(|w| {
                w.source
                    .config
                    .insert("awman.release.linuxHost".into(), host.into());
                w.faults.push(forge_dir::Fault {
                    op: op.into(),
                    nth: 1,
                    effect: "error".into(),
                });
            });
            let root = StateRoot::new(world.join("state")).unwrap();
            let entry = |destination: &str| {
                let key = CacheKey {
                    check: "linux.kvm.access".into(),
                    host: HostRef {
                        role: "linux".into(),
                        destination: Some(destination.into()),
                        account: Some("build".into()),
                    },
                    endpoint: Some(destination.into()),
                    cli_version: Some("build".into()),
                    cli_sha256: None,
                    driver_fingerprint: None,
                    plan_sha256: "selection".into(),
                    capabilities: vec![HELD.into()],
                    service_identity: Some("boot".into()),
                };
                CacheEntry {
                    key_sha256: key.sha256(),
                    key,
                    observed: awman_time::Utc::now(),
                    ttl_seconds: 3600,
                    record_sha256: "a".repeat(64),
                    does_not_prove: "candidate evidence".into(),
                }
            };
            let cache = root.root.join("readiness-cache.json");
            crate::release::util::write_json(
                &cache,
                &serde_json::json!({"schema":1,"entries":[entry(host),entry("build@other")]}),
            )
            .unwrap();
            let w = forge_dir::world(&world, Default::default());
            let stop = run::run(
                &w,
                &root,
                &run::Options {
                    linux_host: Some(host.into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                matches!(stop.code.as_str(), "linux-host-unreachable" | "network"),
                "{stop}"
            );
            let value: serde_json::Value = crate::release::util::read_json(&cache).unwrap();
            let entries = value["entries"].as_array().unwrap();
            assert!(entries
                .iter()
                .all(|e| e["key"]["host"]["destination"] != host));
            assert!(entries
                .iter()
                .any(|e| e["key"]["host"]["destination"] == "build@other"));
            s.finish();
        }
    }

    #[test]
    fn a_held_upload_does_not_block_collection_or_interruption() {
        let tmp = tempfile::tempdir().unwrap();
        let world = tmp.path().join("world");
        forge_dir::seed(&world, VERSION, serde_json::from_str(PLAN).unwrap());
        let dir = Dir {
            path: world.clone(),
        };
        dir.with(|s| {
            s.source.config.insert(
                "awman.release.linuxHost".into(),
                crate::release::rehearse::LINUX_HOST.into(),
            );
            s.script.native.insert(
                HELD.into(),
                NativeScript {
                    hold_upload: true,
                    ..Default::default()
                },
            );
        });
        let interrupted = Arc::new(AtomicBool::new(false));
        let first = invoke(&world, interrupted.clone());
        // Everything else completes while the KVM upload is held: hosted
        // builds are collected, the same host's Docker check (second slot)
        // and the Mac checks run, and their results are verified.
        let others: Vec<String> = serde_json::from_str::<serde_json::Value>(PLAN).unwrap()
            ["native"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap().to_string())
            .filter(|id| id != HELD)
            .collect();
        let j = awman_test_support::wait::wait_for(
            "every other check to pass while one upload is held",
            Duration::from_secs(120),
            || {
                let j = journal(&world)?;
                let collected =
                    !j.builds.is_empty() && j.builds.values().all(|b| b.validated.is_some());
                let passed = others
                    .iter()
                    .all(|id| j.native.get(id).is_some_and(|r| r.outcome == "passed"));
                (collected && passed).then_some(j)
            },
        );
        assert!(
            !j.native.contains_key(HELD),
            "a held upload is never a result"
        );
        assert_eq!(j.native_stage[HELD].stage, "staging");
        let calls = dir.load().calls;
        assert!(calls
            .iter()
            .any(|c| c == &format!("native-stage {HELD} on build@kvm1")));
        assert!(!calls
            .iter()
            .any(|c| c.starts_with(&format!("native-run {HELD} "))));

        // Interrupt while the upload is outstanding: the controller stops
        // promptly and keeps everything it collected.
        interrupted.store(true, Ordering::SeqCst);
        let began = std::time::Instant::now();
        let stop = first.join().unwrap().unwrap_err();
        assert_eq!(stop.code, "interrupted", "{stop}");
        assert!(began.elapsed() < Duration::from_secs(30));
        let j = journal(&world).unwrap();
        assert!(others.iter().all(|id| j.native[id].outcome == "passed"));

        // Releasing the upload, the next invocation finishes only that check
        // and reuses the verified evidence of the others.
        std::fs::write(world.join(upload_release_marker(HELD)), "").unwrap();
        invoke(&world, Arc::new(AtomicBool::new(false)))
            .join()
            .unwrap()
            .unwrap();
        let j = journal(&world).unwrap();
        assert_eq!(j.native[HELD].outcome, "passed");
        assert_eq!(j.native_stage[HELD].stage, "done");
        let calls = dir.load().calls;
        for id in &others {
            let runs = calls
                .iter()
                .filter(|c| c.starts_with(&format!("native-run {id} ")))
                .count();
            assert_eq!(runs, 1, "{id} ran again");
        }
    }
}
