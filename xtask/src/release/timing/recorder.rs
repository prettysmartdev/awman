//! The single append owner of one controller ledger (design 1.4), plus the
//! portable source-local trace format (design 8, `LocalTrace`).
//!
//! * Sequence numbers and event IDs are allocated under one mutex before
//!   the write; IDs are `<invocation_id>-<sequence>` and need no network.
//! * Every append failure latches a loss: one sanitized warning on stderr,
//!   a dirty `timing-health.json` beside the ledger, and no clean final
//!   checkpoint. Nothing here panics or returns a release error: a release
//!   may succeed with TIMING INCOMPLETE, never the reverse.
//! * `timing-health.json` is written dirty when an invocation starts
//!   recording and clean only by a loss-free `ledger.checkpoint`, so a lost
//!   or torn write can never leave a clean prefix claiming completeness.

use super::schema::*;
use crate::release::util::{private_dir, sha256, write_atomic};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const LEDGER_FILE: &str = "timings.jsonl";
pub const HEALTH_FILE: &str = "timing-health.json";
/// Private snapshots of imported traces, digest-addressed (design 8).
pub const TRACE_DIR: &str = "evidence/timing";
/// Provisional per-invocation ledgers under the state root (design 1.1).
pub const INVOCATIONS_DIR: &str = "timing-invocations";
const MAX_REASONS: usize = 16;

/// Events whose line is fsynced (critical lifecycle boundaries).
const SYNCED: &[&str] = &[
    "decision",
    "invocation",
    "invocation.attached",
    "invocation.interrupted",
    "attempt.opened",
    "attempt.pinned",
    "attempt.stop",
    "attempt.resumed",
    "attempt.superseded",
    "prepublication.complete",
    "receipt.created",
    "ledger.checkpoint",
];

pub struct RecorderConfig {
    pub ledger: PathBuf,
    pub identity: Identity,
    pub invocation_utc: DateTime<Utc>,
    pub invocation_instant: Instant,
    /// False for the fault world: its virtual timeline is MODELLED.
    pub real_world: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TimingHealth {
    pub loss_count: u64,
    pub dirty: bool,
    pub reasons: Vec<String>,
}

/// `timing-health.json` (design 1.4).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HealthFile {
    pub schema: u32,
    /// True from the start of a recording invocation until a loss-free
    /// checkpoint; true forever once any loss was latched.
    pub dirty: bool,
    pub loss_count: u64,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub invocations: BTreeMap<String, InvocationHealth>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InvocationHealth {
    pub loss_count: u64,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub checkpointed: bool,
}

pub fn read_health(dir: &Path) -> Option<Result<HealthFile>> {
    let path = dir.join(HEALTH_FILE);
    if !path.exists() {
        return None;
    }
    Some(
        std::fs::read(&path)
            .with_context(|| format!("read {}", path.display()))
            .and_then(|b| serde_json::from_slice(&b).context("parse timing health")),
    )
}

/// A cloneable, thread-safe handle to the ledger's single writer.
#[derive(Clone)]
pub struct Recorder {
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

struct Inner {
    ledger: PathBuf,
    identity: Identity,
    invocation_utc: DateTime<Utc>,
    invocation_instant: Instant,
    real_world: bool,
    sequence: u64,
    spans: u64,
    loss_count: u64,
    reasons: Vec<String>,
    warned: bool,
    health_persisted: bool,
    open: BTreeMap<SpanId, EventInput>,
    /// Lines this writer appended, copied verbatim on attachment.
    own: Vec<String>,
    imported: BTreeSet<String>,
    // Successful check rows from this writer only. Scheduler polls must not
    // reread and decode the growing ledger or borrow a previous invocation.
    checks: Vec<Event>,
}

impl Recorder {
    /// Start recording. Fails only when the ledger directory itself cannot
    /// be made private; callers report that on stderr and continue.
    pub fn open(config: RecorderConfig) -> Result<Self> {
        let dir = config
            .ledger
            .parent()
            .context("ledger has no parent directory")?
            .to_path_buf();
        private_dir(&dir)?;
        let mut inner = Inner {
            ledger: config.ledger,
            identity: config.identity,
            invocation_utc: config.invocation_utc,
            invocation_instant: config.invocation_instant,
            real_world: config.real_world,
            sequence: 0,
            spans: 0,
            loss_count: 0,
            reasons: Vec::new(),
            warned: false,
            health_persisted: true,
            open: BTreeMap::new(),
            own: Vec::new(),
            imported: BTreeSet::new(),
            checks: Vec::new(),
        };
        inner.prepare_target(config.invocation_utc);
        Ok(Recorder {
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panicking holder cannot leave a half-allocated sequence that
        // matters more than recording the rest: recover the guard.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn identity(&self) -> Identity {
        self.lock().identity.clone()
    }

    pub(crate) fn current_check_events(&self) -> Vec<Event> {
        self.lock().checks.clone()
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.lock().ledger.clone()
    }

    /// Actual UTC at invocation entry (never reconstructed from `Instant`).
    pub fn invocation_started(&self) -> DateTime<Utc> {
        self.lock().invocation_utc
    }

    /// Monotonic time since invocation entry.
    pub fn elapsed(&self) -> std::time::Duration {
        self.lock().invocation_instant.elapsed()
    }

    /// Bind this invocation to a lineage/attempt (or a new binding after
    /// pin or supersede). Persists an explicit `invocation.attached` line;
    /// lines already written are never reinterpreted in place.
    pub fn bind(&self, identity: Identity, now: DateTime<Utc>) {
        let mut g = self.lock();
        let invocation_id = g.identity.invocation_id.clone();
        g.identity = Identity {
            invocation_id,
            ..identity
        };
        let input = EventInput::instant("measurement", "invocation.attached")
            .with_binding(g.identity.binding.clone());
        g.write(now, input);
    }

    /// Move recording to the attempt ledger at `ledger`: this invocation's
    /// lines so far are copied with unchanged event IDs (loaders dedupe the
    /// provisional copy), then `invocation.attached` names the source file
    /// and its digest.
    pub fn attach(&self, ledger: &Path, identity: Identity, now: DateTime<Utc>) {
        let mut g = self.lock();
        let previous = g.ledger.clone();
        // Same path but the file was archived away (supersede): start the
        // new attempt ledger with this invocation's lines too.
        let moved = previous == ledger && !ledger.exists();
        if previous != ledger || moved {
            let digest = std::fs::read(&previous).ok().map(|b| sha256(&b));
            let reference = relative_reference(&previous, ledger);
            g.ledger = ledger.to_path_buf();
            g.prepare_target(now);
            let copy: String = g.own.iter().map(|l| format!("{l}\n")).collect();
            if !copy.is_empty() {
                if let Err(e) = append(&g.ledger, copy.as_bytes(), true) {
                    g.latch(format!("copy provisional lines: {e:#}"));
                }
            }
            let invocation_id = g.identity.invocation_id.clone();
            g.identity = Identity {
                invocation_id,
                ..identity
            };
            let mut input = EventInput::instant("measurement", "invocation.attached")
                .with_binding(g.identity.binding.clone());
            input.data.insert("raw_path".into(), reference.into());
            if let Some(d) = digest {
                input.data.insert("raw_sha256".into(), d.into());
            }
            g.write(now, input);
        } else {
            drop(g);
            self.bind(identity, now);
        }
    }

    pub fn record(&self, now: DateTime<Utc>, input: EventInput) -> Option<EventId> {
        self.lock().write(now, input)
    }

    /// Record the beginning of an interval. The span ID is allocated before
    /// any I/O and returned even when the write fails (health is latched).
    pub fn begin(&self, now: DateTime<Utc>, mut input: EventInput) -> SpanId {
        let mut g = self.lock();
        let span = input.span_id.clone().unwrap_or_else(|| g.new_span());
        if input.edge != Edge::Begin {
            let diag = EventInput::instant("measurement", "recorder.diagnostic")
                .with_reason(reason::SPAN_CONFLICT)
                .datum("reason", "begin-edge-mismatch")
                .datum("span", span.clone())
                .datum("event", input.event.clone());
            g.write(now, diag);
            return span;
        }
        input.span_id = Some(span.clone());
        g.write(now, input);
        span
    }

    /// A still-open span of `event` (an invocation opens at most one
    /// `admission` interval), so nested work can name its parent.
    pub fn open_span(&self, event: &str) -> Option<SpanId> {
        let g = self.lock();
        g.open
            .iter()
            .filter(|(_, input)| input.event == event)
            .map(|(span, _)| span.clone())
            .next_back()
    }

    /// End an interval begun by `begin`, with a controller stamp. Without a
    /// matching begin only a diagnostic is written: it can never complete
    /// an interval.
    pub fn end(&self, now: DateTime<Utc>, span: &str, outcome: Outcome, data: Data) {
        self.end_with_reason(now, span, outcome, None, data);
    }

    /// `end` with a stable reason/stop code on the end edge.
    pub fn end_with_reason(
        &self,
        now: DateTime<Utc>,
        span: &str,
        outcome: Outcome,
        reason_code: Option<&str>,
        data: Data,
    ) {
        let mut g = self.lock();
        match g.open.get(span).cloned() {
            Some(begin) => {
                let input = EventInput {
                    edge: Edge::End,
                    stamp: None,
                    predecessors: Vec::new(),
                    outcome: Some(outcome),
                    reason_code: reason_code.map(str::to_string),
                    data,
                    ..begin
                };
                g.write(now, input);
            }
            None => {
                let diag = EventInput::instant("measurement", "recorder.diagnostic")
                    .with_reason(reason::SPAN_CONFLICT)
                    .datum("reason", "end-without-begin")
                    .datum("span", span.to_string());
                g.write(now, diag);
            }
        }
    }

    /// Spans begun by this writer and not yet ended.
    pub fn open_spans(&self) -> Vec<SpanId> {
        self.lock().open.keys().cloned().collect()
    }

    /// Latch a loss observed outside the recorder (for example a typed
    /// call site that had no span to end).
    pub fn latch_loss(&self, why: &str) {
        self.lock().latch(why.to_string());
    }

    pub fn health(&self) -> TimingHealth {
        let g = self.lock();
        TimingHealth {
            loss_count: g.loss_count,
            dirty: g.loss_count > 0 || !g.health_persisted,
            reasons: g.reasons.clone(),
        }
    }

    /// Commit `{event_count, prefix_sha256, loss_count}` for every line in
    /// the ledger so far. `Ok` only for a clean, durable checkpoint.
    pub fn checkpoint(&self, now: DateTime<Utc>) -> Result<()> {
        let mut g = self.lock();
        anyhow::ensure!(
            g.health_persisted,
            "timing health could not be persisted; no valid checkpoint"
        );
        let bytes = match std::fs::read(&g.ledger) {
            Ok(b) => b,
            Err(e) => {
                g.latch(format!("read ledger for checkpoint: {e}"));
                anyhow::bail!("timing ledger unreadable: {e}");
            }
        };
        let complete_lines = bytes.iter().filter(|b| **b == b'\n').count() as u64;
        let input = EventInput::instant("measurement", "ledger.checkpoint")
            .datum("event_count", complete_lines)
            .datum("prefix_sha256", sha256(&bytes))
            .datum("loss_count", g.loss_count);
        let written = g.write(now, input).is_some();
        anyhow::ensure!(
            written && g.loss_count == 0,
            "timing incomplete: {} lost ledger write(s)",
            g.loss_count
        );
        let invocation = g.identity.invocation_id.clone();
        let dir = g.dir();
        let mut health = load_health(&dir);
        health.dirty = false;
        health
            .invocations
            .entry(invocation)
            .or_default()
            .checkpointed = true;
        if let Err(e) = write_health(&dir, &health) {
            g.health_persisted = false;
            g.warn(&format!("timing health: {e:#}"));
            anyhow::bail!("timing health could not be persisted");
        }
        Ok(())
    }

    /// Whether a trace with this raw digest was already imported here.
    pub fn imported(&self, raw_sha256: &str) -> bool {
        self.lock().imported.contains(raw_sha256)
    }
}

impl Inner {
    fn dir(&self) -> PathBuf {
        self.ledger
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    fn new_span(&mut self) -> SpanId {
        self.spans += 1;
        format!("{}-s{}", self.identity.invocation_id, self.spans)
    }

    /// Prepare the current ledger for appends: private directory, repair a
    /// torn final line (retained and reported, never skipped), learn which
    /// traces it already imported, and mark the health file dirty.
    fn prepare_target(&mut self, now: DateTime<Utc>) {
        let dir = self.dir();
        if let Err(e) = private_dir(&dir) {
            self.latch(format!("ledger directory: {e:#}"));
            return;
        }
        let existing = std::fs::read(&self.ledger).unwrap_or_default();
        for line in existing.split(|b| *b == b'\n') {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
                if v["event"] == "trace.imported" {
                    if let Some(d) = v["data"]["raw_sha256"].as_str() {
                        self.imported.insert(d.to_string());
                    }
                }
            }
        }
        let mut health = load_health(&dir);
        health.schema = 1;
        health.dirty = true;
        health
            .invocations
            .entry(self.identity.invocation_id.clone())
            .or_default()
            .loss_count = self.loss_count;
        health.loss_count = health.invocations.values().map(|i| i.loss_count).sum();
        if let Err(e) = write_health(&dir, &health) {
            self.health_persisted = false;
            self.latch(format!("timing health: {e:#}"));
        }
        if !existing.is_empty() && existing.last() != Some(&b'\n') {
            if let Err(e) = append(&self.ledger, b"\n", true) {
                self.latch(format!("terminate torn line: {e:#}"));
            }
            let input = EventInput::instant("measurement", "ledger.repaired")
                .with_reason(reason::LEDGER_TRUNCATED);
            self.write(now, input);
        }
    }

    fn stamp(&self, now: DateTime<Utc>) -> Stamp {
        if self.real_world {
            Stamp {
                at: Some(now),
                monotonic_ns: Some(self.elapsed_ns()),
                clock_id: format!("controller:{}", self.identity.invocation_id),
                source: Source::ControllerMonotonic,
                measurement: Measurement::Measured,
                precision_ms: 1,
                uncertainty_ms: None,
                source_ref: None,
            }
        } else {
            // The fault world's virtual UTC is not comparable with Instant.
            Stamp {
                at: Some(now),
                monotonic_ns: None,
                clock_id: format!("virtual:{}", self.identity.invocation_id),
                source: Source::ControllerUtc,
                measurement: Measurement::Modelled,
                precision_ms: 1,
                uncertainty_ms: None,
                source_ref: None,
            }
        }
    }

    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.invocation_instant.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn write(&mut self, now: DateTime<Utc>, mut input: EventInput) -> Option<EventId> {
        let mut stamp = input.stamp.take().unwrap_or_else(|| self.stamp(now));
        if !self.real_world {
            stamp.measurement = Measurement::Modelled;
        }
        input.stamp = Some(stamp);
        if input.edge == Edge::Begin && input.span_id.is_none() {
            input.span_id = Some(self.new_span());
        }
        let sequence = self.sequence;
        self.sequence += 1;
        let event_id = format!("{}-{sequence:06}", self.identity.invocation_id);
        let id = &self.identity;
        let event = Event {
            schema: EVENT_SCHEMA,
            event_id: event_id.clone(),
            sequence,
            sample_id: id.sample_id.clone(),
            attempt_id: id.attempt_id.clone(),
            invocation_id: id.invocation_id.clone(),
            supersedes_attempt_id: id.supersedes_attempt_id.clone(),
            context: id.context.clone(),
            observed_at: now,
            observed_monotonic_ns: self.elapsed_ns(),
            input,
        };
        let line = match serde_json::to_string(&event) {
            Ok(l) => l,
            Err(e) => {
                self.latch(format!("serialize {}: {e}", event.input.event));
                return None;
            }
        };
        let sync = SYNCED.contains(&event.input.event.as_str());
        match append(&self.ledger, format!("{line}\n").as_bytes(), sync) {
            Ok(()) => {
                match event.input.edge {
                    Edge::Begin => {
                        if let Some(span) = &event.input.span_id {
                            self.open.insert(span.clone(), event.input.clone());
                        }
                    }
                    Edge::End => {
                        if let Some(span) = &event.input.span_id {
                            self.open.remove(span);
                        }
                    }
                    _ => {}
                }
                if event.input.event == "trace.imported" {
                    if let Some(d) = event.data_str("raw_sha256") {
                        self.imported.insert(d.to_string());
                    }
                }
                if event.input.event.starts_with("check") {
                    self.checks.push(event);
                }
                self.own.push(line);
                Some(event_id)
            }
            Err(e) => {
                self.latch(format!("append {}: {e:#}", event.input.event));
                None
            }
        }
    }

    fn warn(&mut self, what: &str) {
        if !self.warned {
            self.warned = true;
            eprintln!(
                "release: warning: timing ledger write failed ({}); this attempt's timing is INCOMPLETE (the release itself is unaffected)",
                sanitize(what)
            );
        }
    }

    fn latch(&mut self, why: String) {
        self.loss_count += 1;
        let why = sanitize(&why);
        if self.reasons.len() < MAX_REASONS {
            self.reasons.push(why.clone());
        }
        self.warn(&why);
        let dir = self.dir();
        let mut health = load_health(&dir);
        health.schema = 1;
        health.dirty = true;
        let entry = health
            .invocations
            .entry(self.identity.invocation_id.clone())
            .or_default();
        entry.loss_count = self.loss_count;
        if entry.reasons.len() < MAX_REASONS {
            entry.reasons.push(why.clone());
        }
        health.loss_count = health.invocations.values().map(|i| i.loss_count).sum();
        if health.reasons.len() < MAX_REASONS {
            health.reasons.push(why);
        }
        if write_health(&dir, &health).is_err() {
            self.health_persisted = false;
        }
    }
}

fn load_health(dir: &Path) -> HealthFile {
    match read_health(dir) {
        Some(Ok(h)) => h,
        // An unreadable marker is never read as clean.
        Some(Err(e)) => HealthFile {
            schema: 1,
            dirty: true,
            loss_count: 1,
            reasons: vec![sanitize(&format!("{e:#}"))],
            invocations: BTreeMap::new(),
        },
        None => HealthFile {
            schema: 1,
            ..Default::default()
        },
    }
}

fn write_health(dir: &Path, health: &HealthFile) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(health)?;
    bytes.push(b'\n');
    write_atomic(&dir.join(HEALTH_FILE), &bytes)
}

/// Append complete bytes to a private (0600) file.
fn append(path: &Path, bytes: &[u8], sync: bool) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    f.write_all(bytes)?;
    if sync {
        f.sync_data()?;
    }
    Ok(())
}

/// A reference to `from` relative to the state root two levels above `to`
/// (`<root>/<attempt>/timings.jsonl`), else its file name only: ledgers
/// never carry absolute private paths.
fn relative_reference(from: &Path, to: &Path) -> String {
    let base = to.parent().and_then(Path::parent);
    base.and_then(|b| from.strip_prefix(b).ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| {
            from.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
}

/// Bounded, single-line, no home-directory paths.
fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(240)
        .collect();
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        if home.len() > 1 {
            out = out.replace(home.as_ref(), "~");
        }
    }
    out
}

// ── portable source-local traces ────────────────────────────────────────────

/// A trace written by the process that executed the work (a host worker,
/// kit, test helper or hosted step). Helpers that cannot link this crate
/// emit the same JSON shape directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalTrace {
    pub schema: u32,
    #[serde(default)]
    pub binding: Binding,
    pub clock_id: String,
    pub measurement: Measurement,
    pub events: Vec<EventInput>,
    /// Set only by a normal, verified finish; never in a `finally` path.
    pub complete: bool,
    #[serde(default)]
    pub loss_count: u64,
}

pub fn write_trace(path: &Path, trace: &LocalTrace) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(trace)?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

pub fn read_trace(path: &Path) -> Result<LocalTrace> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    parse_trace(&bytes)
}

fn parse_trace(bytes: &[u8]) -> Result<LocalTrace> {
    let v: serde_json::Value = serde_json::from_slice(bytes).context("parse timing trace")?;
    anyhow::ensure!(
        v["schema"] == EVENT_SCHEMA,
        "unsupported timing trace schema {}",
        v["schema"]
    );
    serde_json::from_value(v).context("parse timing trace")
}

/// Import a source-local trace into the controller ledger: verify schema
/// and binding, snapshot the raw bytes digest-addressed under
/// `evidence/timing/`, namespace span IDs by digest + clock, preserve the
/// source timestamps, and skip a trace already imported. A binding mismatch
/// records `trace.rejected` and is an error (timing-invalid); existing
/// release evidence checks are unaffected.
pub fn import_trace(
    recorder: &Recorder,
    observed_at: DateTime<Utc>,
    path: &Path,
    expected_binding: &Binding,
    parent_span: Option<&str>,
) -> Result<Vec<EventId>> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let digest = sha256(&bytes);
    if recorder.imported(&digest) {
        return Ok(Vec::new());
    }
    let trace = match parse_trace(&bytes) {
        Ok(t) => t,
        Err(e) => {
            recorder.record(
                observed_at,
                EventInput::instant("measurement", "trace.rejected")
                    .with_binding(expected_binding.clone())
                    .with_reason(reason::SOURCE_EVIDENCE_MISSING)
                    .datum("raw_sha256", digest)
                    .datum("reason", sanitize(&format!("{e:#}"))),
            );
            return Err(e);
        }
    };
    let misses = trace.binding.satisfies(expected_binding);
    if !misses.is_empty() {
        recorder.record(
            observed_at,
            EventInput::instant("measurement", "trace.rejected")
                .with_binding(expected_binding.clone())
                .with_reason(reason::REQUIRED_BINDING_MISSING)
                .datum("raw_sha256", digest)
                .datum("reason", format!("binding mismatch: {}", misses.join(","))),
        );
        anyhow::bail!("timing trace binding mismatch: {}", misses.join(", "));
    }
    let dir = recorder
        .ledger_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let snapshot_rel = format!("{TRACE_DIR}/{digest}.json");
    let snapshot = dir.join(&snapshot_rel);
    if !snapshot.exists() {
        if let Err(e) =
            private_dir(&dir.join(TRACE_DIR)).and_then(|_| write_atomic(&snapshot, &bytes))
        {
            recorder.latch_loss(&format!("trace snapshot: {e:#}"));
        }
    }
    let ns = |span: &str| format!("t{}:{}:{span}", &digest[..12], trace.clock_id);
    let mut ids = Vec::new();
    for mut input in trace.events.clone() {
        let mut stamp = input.stamp.take().unwrap_or(Stamp {
            at: None,
            monotonic_ns: None,
            clock_id: trace.clock_id.clone(),
            source: Source::HostReported,
            measurement: trace.measurement,
            precision_ms: 1,
            uncertainty_ms: None,
            source_ref: None,
        });
        if stamp.at.is_none() && input.reason_code.is_none() {
            input.reason_code = Some(reason::SOURCE_TIME_MISSING.into());
        }
        if stamp.clock_id.is_empty() {
            stamp.clock_id = trace.clock_id.clone();
        }
        // A trace never claims better provenance than it declares.
        if trace.measurement > stamp.measurement {
            stamp.measurement = trace.measurement;
        }
        stamp.source_ref.get_or_insert_with(|| snapshot_rel.clone());
        input.stamp = Some(stamp);
        input.span_id = input.span_id.as_deref().map(ns);
        input.parent_span_id = match input.parent_span_id.as_deref() {
            Some(p) => Some(ns(p)),
            None => parent_span.map(str::to_string),
        };
        let mut binding = trace.binding.clone();
        binding.merge(&input.binding);
        let conflicts = input.binding.clone().merge(&trace.binding);
        if !conflicts.is_empty() {
            input.reason_code = Some(reason::SPAN_CONFLICT.into());
        }
        input.binding = binding;
        input
            .data
            .insert("trace_sha256".into(), digest.clone().into());
        if let Some(id) = recorder.record(observed_at, input) {
            ids.push(id);
        }
    }
    recorder.record(
        observed_at,
        EventInput::instant("measurement", "trace.imported")
            .with_binding(trace.binding.clone())
            .with_parent(parent_span)
            .datum("raw_sha256", digest)
            .datum("raw_path", snapshot_rel)
            .datum("complete", trace.complete)
            .datum("loss_count", trace.loss_count)
            .datum("event_count", trace.events.len() as u64),
    );
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::TestSandbox;

    pub(crate) fn config(ledger: PathBuf, invocation: &str) -> RecorderConfig {
        RecorderConfig {
            ledger,
            identity: Identity {
                invocation_id: invocation.into(),
                ..Default::default()
            },
            invocation_utc: "2026-11-28T10:00:00Z".parse().unwrap(),
            invocation_instant: Instant::now(),
            real_world: true,
        }
    }

    fn t(s: &str) -> DateTime<Utc> {
        format!("2026-11-28T{s}Z").parse().unwrap()
    }

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn scheduler_observations_pair_across_attachment_but_never_across_invocations() {
        let s = TestSandbox::named("release::timing::recorder::scheduler");
        let provisional = s.root().join("provisional/timings.jsonl");
        let ledger = s.root().join("attempt/timings.jsonl");
        let r = Recorder::open(config(provisional, "first")).unwrap();
        let span = r.begin(
            t("10:00:00"),
            EventInput::interval("native", "check.dependency-wait", Binding::check("linux")),
        );
        r.attach(&ledger, r.identity(), t("10:00:01"));
        r.record(t("10:00:02"), EventInput::instant("hosted", "hosted.poll"));
        r.end(t("10:00:03"), &span, Outcome::Succeeded, Data::new());
        let checks = r.current_check_events();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].input.edge, Edge::Begin);
        assert_eq!(checks[1].input.edge, Edge::End);
        assert_eq!(checks[0].input.span_id, checks[1].input.span_id);
        let persisted: Vec<Event> = std::fs::read_to_string(&ledger)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Event>(line).unwrap())
            .filter(|e| e.input.event.starts_with("check"))
            .collect();
        assert_eq!(checks, persisted);
        let resumed = Recorder::open(config(ledger, "resumed")).unwrap();
        assert!(resumed.current_check_events().is_empty());
        resumed.begin(
            t("10:01:00"),
            EventInput::interval("native", "check", Binding::check("linux")),
        );
        let fresh = resumed.current_check_events();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].invocation_id, "resumed");
    }

    #[test]
    fn unwritten_check_events_cannot_satisfy_scheduler_observations() {
        let s = TestSandbox::named("release::timing::recorder::scheduler_loss");
        let ledger = s.root().join("attempt/timings.jsonl");
        std::fs::create_dir_all(&ledger).unwrap();
        let r = Recorder::open(config(ledger, "failed")).unwrap();
        assert!(r
            .record(
                t("10:00:00"),
                EventInput::instant("native", "check.inputs-ready")
            )
            .is_none());
        assert!(r.current_check_events().is_empty());
        assert!(r.checkpoint(t("10:00:01")).is_err());
    }

    #[test]
    fn spans_pair_by_id_sequences_are_contiguous_and_checkpoint_is_clean() {
        let s = TestSandbox::named("release::timing::recorder::clean");
        let ledger = s.root().join("a/timings.jsonl");
        let r = Recorder::open(config(ledger.clone(), "inv1")).unwrap();
        let span = r.begin(
            t("10:00:00"),
            EventInput::interval("seal", "seal.hash", Binding::asset("x")),
        );
        r.record(
            t("10:00:01"),
            EventInput::instant("verify", "receipt.created"),
        );
        r.end(t("10:00:02"), &span, Outcome::Succeeded, Data::new());
        r.checkpoint(t("10:00:03")).unwrap();
        let ls = lines(&ledger);
        assert_eq!(ls.len(), 4);
        for (i, l) in ls.iter().enumerate() {
            assert_eq!(l["sequence"], i as u64);
            assert_eq!(l["schema"], 2);
            assert!(
                l["stamp"]["at"].is_string(),
                "persisted stamp is never null"
            );
        }
        assert_eq!(ls[2]["span_id"], ls[0]["span_id"]);
        assert_eq!(ls[2]["binding"]["asset"], "x", "end keeps begin metadata");
        assert_eq!(ls[3]["data"]["event_count"], 3);
        let health = read_health(&s.root().join("a")).unwrap().unwrap();
        assert!(!health.dirty);
        assert!(r.open_spans().is_empty());
    }

    #[test]
    fn a_failed_append_latches_loss_and_refuses_a_clean_checkpoint() {
        let s = TestSandbox::named("release::timing::recorder::loss");
        let dir = s.root().join("a");
        // The ledger path is a directory: every append fails.
        std::fs::create_dir_all(dir.join("timings.jsonl")).unwrap();
        let r = Recorder::open(config(dir.join("timings.jsonl"), "inv1")).unwrap();
        let span = r.begin(
            t("10:00:00"),
            EventInput::interval("seal", "seal.hash", Binding::default()),
        );
        assert!(
            !span.is_empty(),
            "a span is returned even when the write fails"
        );
        assert!(r
            .record(t("10:00:01"), EventInput::instant("x", "decision"))
            .is_none());
        let h = r.health();
        assert!(h.dirty && h.loss_count >= 2);
        assert!(r.checkpoint(t("10:00:02")).is_err());
        let health = read_health(&dir).unwrap().unwrap();
        assert!(health.dirty && health.loss_count >= 2, "{health:?}");
    }

    #[test]
    fn unpersistable_health_never_yields_a_checkpoint() {
        let s = TestSandbox::named("release::timing::recorder::health");
        let dir = s.root().join("a");
        std::fs::create_dir_all(dir.join(HEALTH_FILE)).unwrap();
        let r = Recorder::open(config(dir.join("timings.jsonl"), "inv1")).unwrap();
        r.record(t("10:00:00"), EventInput::instant("x", "decision"));
        assert!(r.health().dirty);
        assert!(r.checkpoint(t("10:00:01")).is_err());
        assert!(!std::fs::read_to_string(dir.join("timings.jsonl"))
            .unwrap()
            .contains("ledger.checkpoint"));
    }

    #[test]
    fn end_without_begin_is_only_a_diagnostic_and_a_torn_line_is_repaired_and_reported() {
        let s = TestSandbox::named("release::timing::recorder::torn");
        let dir = s.root().join("a");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("timings.jsonl"), b"{\"schema\":2,\"event_id\":\"x").unwrap();
        let r = Recorder::open(config(dir.join("timings.jsonl"), "inv1")).unwrap();
        r.end(t("10:00:00"), "nope", Outcome::Succeeded, Data::new());
        let text = std::fs::read_to_string(dir.join("timings.jsonl")).unwrap();
        let ls: Vec<_> = text.lines().collect();
        assert_eq!(ls.len(), 3, "the torn line is retained: {text}");
        assert!(ls[1].contains("ledger.repaired") && ls[1].contains("ledger-truncated"));
        assert!(ls[2].contains("end-without-begin") && !ls[2].contains("\"edge\":\"end\""));
    }

    #[test]
    fn attachment_copies_provisional_lines_and_names_their_digest() {
        let s = TestSandbox::named("release::timing::recorder::attach");
        let provisional = s.root().join("timing-invocations/inv1/timings.jsonl");
        let r = Recorder::open(config(provisional.clone(), "inv1")).unwrap();
        let span = r.begin(
            t("10:00:00"),
            EventInput::interval("invocation", "invocation", Binding::default()),
        );
        let attempt = s.root().join("v1.0.0/timings.jsonl");
        let identity = Identity {
            sample_id: "S".into(),
            attempt_id: "A".into(),
            ..Default::default()
        };
        r.attach(&attempt, identity, t("10:00:01"));
        r.end(t("10:00:02"), &span, Outcome::Succeeded, Data::new());
        let ls = lines(&attempt);
        assert_eq!(ls[0]["event_id"], "inv1-000000");
        assert_eq!(
            ls[0]["sample_id"], "",
            "provisional lines are never rewritten"
        );
        assert_eq!(ls[1]["event"], "invocation.attached");
        assert_eq!(ls[1]["sample_id"], "S");
        assert_eq!(ls[1]["invocation_id"], "inv1");
        assert_eq!(
            ls[1]["data"]["raw_path"],
            "timing-invocations/inv1/timings.jsonl"
        );
        assert!(ls[1]["data"]["raw_sha256"].is_string());
        assert_eq!(ls[2]["edge"], "end");
        assert_eq!(lines(&provisional).len(), 1, "the provisional copy stays");
    }

    #[test]
    fn fault_world_events_are_modelled_without_a_monotonic_claim() {
        let s = TestSandbox::named("release::timing::recorder::fault");
        let mut c = config(s.root().join("a/timings.jsonl"), "inv1");
        c.real_world = false;
        let r = Recorder::open(c).unwrap();
        let explicit = Stamp::api(Some(t("09:00:00")), None);
        r.record(
            t("10:00:00"),
            EventInput::instant("x", "hosted.job.queued").with_stamp(explicit),
        );
        r.record(t("10:00:00"), EventInput::instant("x", "decision"));
        let ls = lines(&s.root().join("a/timings.jsonl"));
        for l in &ls {
            assert_eq!(l["stamp"]["measurement"], "modelled");
        }
        assert!(ls[1]["stamp"].get("monotonic_ns").is_none());
        assert_eq!(
            ls[0]["stamp"]["at"], "2026-11-28T09:00:00Z",
            "source time kept"
        );
    }

    #[test]
    fn traces_import_once_with_namespaced_spans_and_reject_a_foreign_binding() {
        let s = TestSandbox::named("release::timing::recorder::trace");
        let ledger = s.root().join("a/timings.jsonl");
        let r = Recorder::open(config(ledger.clone(), "inv1")).unwrap();
        let stamp = |at: &str| Stamp {
            at: Some(t(at)),
            monotonic_ns: Some(1),
            clock_id: "host:1".into(),
            source: Source::HostReported,
            measurement: Measurement::Measured,
            precision_ms: 1,
            uncertainty_ms: Some(5),
            source_ref: None,
        };
        let mut begin = EventInput::interval("native", "check.ready", Binding::default());
        begin.span_id = Some("r".into());
        begin.stamp = Some(stamp("10:00:00"));
        let mut end = begin.clone();
        end.edge = Edge::End;
        end.stamp = Some(stamp("10:00:05"));
        let trace = LocalTrace {
            schema: 2,
            binding: Binding::check("native.macos-arm64"),
            clock_id: "host:1".into(),
            measurement: Measurement::Measured,
            events: vec![begin, end],
            complete: true,
            loss_count: 0,
        };
        let path = s.root().join("trace.json");
        write_trace(&path, &trace).unwrap();
        assert_eq!(read_trace(&path).unwrap(), trace);
        let ids = import_trace(
            &r,
            t("10:01:00"),
            &path,
            &Binding::check("native.macos-arm64"),
            Some("P"),
        )
        .unwrap();
        assert_eq!(ids.len(), 2);
        assert!(
            import_trace(&r, t("10:02:00"), &path, &Binding::default(), None)
                .unwrap()
                .is_empty(),
            "a repeated import is deduplicated"
        );
        let ls = lines(&ledger);
        assert!(ls[0]["span_id"].as_str().unwrap().starts_with('t'));
        assert_eq!(ls[0]["span_id"], ls[1]["span_id"]);
        assert_eq!(ls[0]["parent_span_id"], "P");
        assert_eq!(ls[0]["stamp"]["at"], "2026-11-28T10:00:00Z");
        assert_eq!(ls[0]["binding"]["check_id"], "native.macos-arm64");
        let digest = ls[2]["data"]["raw_sha256"].as_str().unwrap();
        assert!(s
            .root()
            .join(format!("a/evidence/timing/{digest}.json"))
            .exists());
        assert!(
            import_trace(
                &r,
                t("10:03:00"),
                &path,
                &Binding::check("sbx.macos-arm64"),
                None
            )
            .is_ok(),
            "already imported: no second copy even under another expectation"
        );
        let other = s.root().join("other.json");
        write_trace(
            &other,
            &LocalTrace {
                complete: false,
                ..trace
            },
        )
        .unwrap();
        assert!(import_trace(
            &r,
            t("10:04:00"),
            &other,
            &Binding::check("sbx.macos-arm64"),
            None
        )
        .is_err());
        assert!(std::fs::read_to_string(&ledger)
            .unwrap()
            .contains("trace.rejected"));
    }
}
