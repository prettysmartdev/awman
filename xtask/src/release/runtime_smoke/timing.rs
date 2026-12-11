//! Best-effort source-local telemetry. Recording never replaces runtime results or cleanup.
use crate::release::{native::NativeJob, timing::*, util::random_id};
use awman_time::{DateTime, Utc};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};

#[derive(Clone)]
pub(crate) struct Trace(Rc<RefCell<State>>);
struct State {
    path: PathBuf,
    trace: LocalTrace,
    start: Instant,
    source: Source,
}
pub(crate) struct Span {
    trace: Trace,
    input: EventInput,
    done: bool,
}
impl Trace {
    pub(crate) fn new(path: PathBuf, binding: Binding, source: Source) -> Self {
        let clock_id = format!(
            "runtime:{}",
            random_id().unwrap_or_else(|_| format!(
                "{}-{}",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ))
        );
        let t = Self(Rc::new(RefCell::new(State {
            path,
            start: Instant::now(),
            source,
            trace: LocalTrace {
                schema: EVENT_SCHEMA,
                binding,
                clock_id,
                measurement: Measurement::Measured,
                events: vec![],
                complete: false,
                loss_count: 0,
            },
        })));
        t.persist();
        t
    }
    fn persist(&self) {
        let mut s = self.0.borrow_mut();
        if write_trace(&s.path, &s.trace).is_err() {
            if s.trace.loss_count == 0 {
                eprintln!("release: runtime timing INCOMPLETE");
            }
            s.trace.loss_count += 1;
        }
    }
    pub(crate) fn binding(&self, binding: Binding) {
        self.0.borrow_mut().trace.binding = binding;
        self.persist();
    }
    pub(crate) fn push(&self, mut e: EventInput) {
        let mut s = self.0.borrow_mut();
        e.stamp = Some(Stamp {
            at: Some(Utc::now()),
            monotonic_ns: Some(s.start.elapsed().as_nanos().min(u64::MAX as u128) as u64),
            clock_id: s.trace.clock_id.clone(),
            source: s.source,
            measurement: Measurement::Measured,
            precision_ms: 1,
            uncertainty_ms: None,
            source_ref: None,
        });
        s.trace.events.push(e);
        drop(s);
        self.persist();
    }
    pub(crate) fn span(&self, event: &str, stage: &str) -> Span {
        self.operation(
            EventInput::interval("native", event, Binding::default()).datum("stage", stage),
        )
    }
    pub(crate) fn operation(&self, mut e: EventInput) -> Span {
        e.span_id = Some(format!("{}", self.0.borrow().trace.events.len()));
        self.push(e.clone());
        Span {
            trace: self.clone(),
            input: e,
            done: false,
        }
    }
    pub(crate) fn metadata(&self, data: Data) {
        for e in &mut self.0.borrow_mut().trace.events {
            e.data.extend(data.clone());
        }
        self.persist();
    }
    pub(crate) fn finish(&self, passed: bool) {
        let mut s = self.0.borrow_mut();
        s.trace.complete = passed
            && s.trace.loss_count == 0
            && s.trace
                .events
                .iter()
                .filter(|e| e.edge == Edge::Begin)
                .all(|e| {
                    s.trace
                        .events
                        .iter()
                        .any(|end| end.edge == Edge::End && end.span_id == e.span_id)
                })
            && s.trace.events.iter().all(|e| {
                !matches!(
                    e.outcome,
                    Some(
                        Outcome::Failed
                            | Outcome::Blocked
                            | Outcome::Interrupted
                            | Outcome::Unknown
                    )
                )
            });
        drop(s);
        self.persist();
    }
    /// Absorb helper files without changing their per-process stamps/clocks.
    pub(crate) fn helpers(&self, dir: &Path) {
        let files = std::fs::read_dir(dir);
        match files {
            Ok(files) => {
                for file in files.flatten() {
                    if file
                        .file_name()
                        .to_string_lossy()
                        .starts_with("timing-test-")
                    {
                        match read_trace(&file.path()) {
                            Ok(t) => {
                                let mut s = self.0.borrow_mut();
                                if !t.complete {
                                    s.trace.loss_count += 1;
                                }
                                s.trace.loss_count += t.loss_count;
                                for mut e in t.events {
                                    e.span_id = e.span_id.map(|id| format!("{}:{id}", t.clock_id));
                                    s.trace.events.push(e);
                                }
                            }
                            Err(_) => self.0.borrow_mut().trace.loss_count += 1,
                        }
                    }
                }
            }
            Err(_) => self.0.borrow_mut().trace.loss_count += 1,
        }
        self.persist();
    }
}
impl Span {
    pub(crate) fn finish(mut self, outcome: Outcome) {
        self.end(outcome);
    }
    fn end(&mut self, outcome: Outcome) {
        if !self.done {
            let mut e = self.input.clone();
            e.edge = Edge::End;
            e.outcome = Some(outcome);
            self.trace.push(e);
            self.done = true;
        }
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        self.end(Outcome::Unknown);
    }
}

pub(crate) fn native_binding(j: &NativeJob) -> Binding {
    Binding {
        check_id: Some(j.plan.id.clone()),
        asset: Some(j.plan.asset.clone()),
        asset_sha256: Some(j.asset_sha256.clone()),
        commit: Some(j.commit.clone()),
        tree: Some(j.tree.clone()),
        manifest_sha256: Some(j.manifest_sha256.clone()),
        plan_sha256: Some(j.plan_sha256.clone()),
        policy_sha256: Some(j.policy_sha256.clone()),
        kit_id: Some(j.plan.id.clone()),
        kit_metadata_sha256: Some(j.kit_sha256.clone()),
        ..Default::default()
    }
}
/// One transport/supervision operation, timed by the controller process itself.
pub(crate) fn controller(j: &NativeJob) -> Trace {
    let id = random_id().unwrap_or_else(|_| std::process::id().to_string());
    Trace::new(
        j.out_dir.join(format!("timing-controller-{id}.json")),
        native_binding(j),
        Source::ControllerMonotonic,
    )
}
pub(crate) fn modelled_native(j: &NativeJob, now: DateTime<Utc>, passed: bool) {
    // The fake creates JUnit before this trace. A scripted 'passed' with a
    // short inventory is still an invalid check, never a complete sample.
    let passed = passed
        && std::fs::read_to_string(j.out_dir.join("junit.xml"))
            .ok()
            .and_then(|xml| crate::evidence::junit::parse(&xml).ok())
            .is_some_and(|rows| {
                rows.iter()
                    .map(|r| r.test.as_str())
                    .collect::<std::collections::BTreeSet<_>>()
                    == j.plan.tests.iter().map(String::as_str).collect()
            });
    let mut t = LocalTrace {
        schema: EVENT_SCHEMA,
        binding: native_binding(j),
        clock_id: format!("fake:{}", j.plan.id),
        measurement: Measurement::Modelled,
        events: vec![],
        complete: passed,
        loss_count: 0,
    };
    for (i, name) in [
        "check.transfer",
        "check.ready",
        "check.run",
        "check.cleanup",
    ]
    .iter()
    .enumerate()
    {
        for edge in [Edge::Begin, Edge::End] {
            let mut e = EventInput::interval("native", name, Binding::default());
            e.edge = edge;
            e.span_id = Some(i.to_string());
            e.stamp = Some(Stamp {
                at: Some(now),
                monotonic_ns: None,
                clock_id: t.clock_id.clone(),
                source: Source::HostReported,
                measurement: Measurement::Modelled,
                precision_ms: 1,
                uncertainty_ms: None,
                source_ref: None,
            });
            if edge == Edge::End {
                e.outcome = Some(if passed {
                    Outcome::Succeeded
                } else {
                    Outcome::Failed
                });
            }
            e.data.insert("fixture_state".into(), "unknown".into());
            e.data.insert("image_state".into(), "unknown".into());
            e.data.insert("template_state".into(), "unknown".into());
            e.data
                .insert("deadline_seconds".into(), j.deadline_seconds.into());
            e.data.insert("deadline_kind".into(), "ceiling".into());
            e.data
                .insert("host_label".into(), j.plan.host.clone().into());
            t.events.push(e);
        }
    }
    // Missing timing must remain visible even when the runtime evidence passed.
    if write_trace(&j.out_dir.join("timing.json"), &t).is_err() {
        eprintln!("release: runtime timing incomplete");
    }
}

impl Trace {
    /// Linux workers report UTC plus /proc/uptime (10 ms, boot-scoped). Never
    /// subtract their monotonic values from the controller's clock.
    pub(crate) fn remote(&self, receipt: &serde_json::Value, ready_passed: bool) {
        let Some(rows) = receipt["timings"].as_array() else {
            self.0.borrow_mut().trace.loss_count += 1;
            self.persist();
            return;
        };
        let clock = receipt["timing_clock"].as_str().unwrap_or_default();
        if clock.is_empty() || rows.is_empty() {
            self.0.borrow_mut().trace.loss_count += 1;
        }
        let mut started =
            EventInput::instant("native", "check.start").datum("stage", "remote-worker-start");
        started.stamp = Some(Stamp {
            at: receipt["timing_started_at"]
                .as_str()
                .and_then(|s| s.parse().ok()),
            monotonic_ns: receipt["timing_started_ns"].as_u64(),
            clock_id: clock.into(),
            source: Source::HostReported,
            measurement: Measurement::Measured,
            precision_ms: 1_000,
            uncertainty_ms: None,
            source_ref: None,
        });
        self.0.borrow_mut().trace.events.push(started);
        for (i, row) in rows.iter().enumerate() {
            let event = row["event"].as_str().unwrap_or("");
            if !["check.run", "check.ready", "check.cleanup"].contains(&event) {
                self.0.borrow_mut().trace.loss_count += 1;
                continue;
            }
            for edge in [Edge::Begin, Edge::End] {
                let key = if edge == Edge::Begin { "begin" } else { "end" };
                let mut e = EventInput::interval("native", event, Binding::default())
                    .datum("stage", row["stage"].clone());
                e.edge = edge;
                e.span_id = Some(format!("remote-{i}"));
                e.stamp = Some(Stamp {
                    at: row[format!("{key}_at")]
                        .as_str()
                        .and_then(|v| v.parse().ok()),
                    monotonic_ns: row[format!("{key}_ns")].as_u64(),
                    clock_id: clock.into(),
                    source: Source::HostReported,
                    measurement: Measurement::Measured,
                    precision_ms: 1_000,
                    uncertainty_ms: None,
                    source_ref: None,
                });
                if edge == Edge::End {
                    e.outcome = Some(
                        if row["exit"] == 0 && (event != "check.ready" || ready_passed) {
                            Outcome::Succeeded
                        } else {
                            Outcome::Failed
                        },
                    );
                }
                self.0.borrow_mut().trace.events.push(e);
            }
        }
        self.persist();
    }
}

/// Scheduler lookup is scoped to this invocation. Resumed work never borrows
/// an unclosed span from an earlier controller clock.
// Scheduler lookups need only check catalogue rows. Avoid decoding large
// hosted inventories on every poll; the recorder writes one JSON object per
// line. Accept whitespace around the event separator as well.
fn check_line(line: &&str) -> bool {
    line.split_once("\"event\"").is_some_and(|(_, value)| {
        value
            .trim_start()
            .strip_prefix(':')
            .is_some_and(|value| value.trim_start().starts_with("\"check"))
    })
}
fn events(ctx: &crate::release::run::Ctx<'_>) -> Vec<Event> {
    let Some(r) = ctx.timing_recorder() else {
        return vec![];
    };
    match std::fs::read_to_string(r.ledger_path()) {
        Ok(s) => s
            .lines()
            .filter(check_line)
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .filter(|e| e.invocation_id == r.identity().invocation_id)
            .collect(),
        Err(_) => {
            r.latch_loss("runtime scheduler timing lookup");
            vec![]
        }
    }
}
pub(crate) fn open(ctx: &crate::release::run::Ctx<'_>, id: &str, event: &str) -> Option<String> {
    let events = events(ctx);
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
pub(crate) fn next_attempt(ctx: &crate::release::run::Ctx<'_>, id: &str) -> u32 {
    let Some(r) = ctx.timing_recorder() else {
        return 1;
    };
    std::fs::read_to_string(r.ledger_path())
        .unwrap_or_default()
        .lines()
        .filter(check_line)
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .filter(|e| {
            e.attempt_id == r.identity().attempt_id
                && e.name() == "check"
                && e.input.edge == Edge::Begin
                && e.input.binding.check_id.as_deref() == Some(id)
        })
        .filter_map(|e| e.input.binding.check_attempt)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}
pub(crate) fn previous_check_end(ctx: &crate::release::run::Ctx<'_>, id: &str) -> Option<EventId> {
    let r = ctx.timing_recorder()?;
    std::fs::read_to_string(r.ledger_path())
        .ok()?
        .lines()
        .filter(check_line)
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .rfind(|e| {
            e.name() == "check"
                && e.input.edge == Edge::End
                && e.input.binding.check_id.as_deref() == Some(id)
                && e.input.outcome == Some(Outcome::Succeeded)
        })
        .map(|e| e.event_id)
}
pub(crate) fn seen(ctx: &crate::release::run::Ctx<'_>, id: &str, event: &str) -> bool {
    events(ctx)
        .iter()
        .any(|e| e.input.event == event && e.input.binding.check_id.as_deref() == Some(id))
}
pub(crate) fn wait(
    ctx: &crate::release::run::Ctx<'_>,
    id: &str,
    event: &str,
    binding: Binding,
) -> Option<String> {
    open(ctx, id, event).or_else(|| {
        let mut input = EventInput::interval("native", event, binding);
        if event == "check.dependency-wait" {
            let docker = crate::manifest::release_policy::DOCKER_NATIVE;
            let attempt = events(ctx)
                .iter()
                .rev()
                .find(|e| {
                    e.name() == "check" && e.input.binding.check_id.as_deref() == Some(docker)
                })
                .and_then(|e| e.input.binding.check_attempt);
            input = input
                .datum("blocker_check_id", docker)
                .datum("blocker_check_attempt", serde_json::json!(attempt))
                .datum("reason", "docker-before-linux-sbx");
        }
        ctx.timing_begin(input)
    })
}
pub(crate) fn close(ctx: &crate::release::run::Ctx<'_>, id: &str, event: &str, outcome: Outcome) {
    if let Some(span) = open(ctx, id, event) {
        ctx.timing_end(Some(&span), outcome, Data::new());
    }
}
/// Telemetry slot tokens only; the existing scheduler remains authoritative.
pub(crate) fn slot(ctx: &crate::release::run::Ctx<'_>, host: &str) -> String {
    let events = events(ctx);
    let lanes: Vec<_> = events
        .iter()
        .filter(|e| {
            e.input.event == "check"
                && e.input.edge == Edge::Begin
                && !events
                    .iter()
                    .any(|end| end.input.edge == Edge::End && end.input.span_id == e.input.span_id)
        })
        .filter(|e| {
            e.input.binding.check_id.as_deref().is_some_and(|id| {
                ctx.plan.native(id).map(|p| p.host.as_str()).or_else(|| {
                    ctx.plan
                        .sbx_smoke
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| p.host.as_str())
                }) == Some(host)
            })
        })
        .filter_map(|e| e.input.lane.as_deref())
        .collect();
    if lanes.contains(&"0") { "1" } else { "0" }.into()
}
/// Timing trace import is auxiliary. Its failure latches measurement loss and
/// never replaces release evidence errors or prevents owned cleanup.
pub(crate) fn import(ctx: &crate::release::run::Ctx<'_>, dir: &Path, id: &str) {
    let Some(r) = ctx.timing_recorder() else {
        return;
    };
    let parent = open(ctx, id, "check");
    let mut found = false;
    if let Ok(files) = std::fs::read_dir(dir) {
        for file in files.flatten() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            if name == "timing.json"
                || (name.starts_with("timing-controller-") && name.ends_with(".json"))
            {
                found |= name == "timing.json";
                if import_trace(
                    &r,
                    ctx.w.clock.now(),
                    &file.path(),
                    &Binding::check(id),
                    parent.as_deref(),
                )
                .is_err()
                {
                    r.latch_loss("runtime trace import");
                }
            }
        }
    }
    if !found {
        r.latch_loss("runtime trace missing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};
    #[test]
    fn abandoned_cleanup_span_cannot_be_finished_as_a_timed_pass() {
        let s = TestSandbox::for_test(TestCase::component("release::runtime_smoke::timing::tests::abandoned_cleanup_span_cannot_be_finished_as_a_timed_pass"));
        let path = s.work().join("timing.json");
        let trace = Trace::new(
            path.clone(),
            Binding::check("native.linux-x64-docker"),
            Source::HostReported,
        );
        {
            let _cleanup = trace.span("check.cleanup", "reconcile");
        }
        trace.finish(true);
        let got = read_trace(&path).unwrap();
        assert!(!got.complete);
        assert_eq!(got.events[1].outcome, Some(Outcome::Unknown));
        assert!(
            got.events[1].stamp.as_ref().unwrap().monotonic_ns
                >= got.events[0].stamp.as_ref().unwrap().monotonic_ns
        );
    }
}
