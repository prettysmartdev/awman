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

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};
    #[test]
    fn abandoned_cleanup_span_cannot_be_finished_as_a_timed_pass() {
        let s = TestSandbox::for_test(TestCase::component("release::native::telemetry::tests::abandoned_cleanup_span_cannot_be_finished_as_a_timed_pass"));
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
