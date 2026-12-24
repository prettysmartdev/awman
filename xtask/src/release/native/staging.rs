//! Owned staging and execution workers for SSH native checks (WI 0140 §2.6).
//!
//! Invariant: **the controller thread performs no SSH I/O for a native
//! check.** Each SSH check that holds a slot has exactly one owned worker
//! thread. It runs the whole remote sequence (allocation, host fixtures,
//! immutable blob staging, start, status, collection and cleanup) and
//! publishes its state in a shared [`WorkerView`]. The collector only reads
//! that view, so hosted polling, other checks, cancellation and collection
//! continue while a transfer or a remote command is outstanding.
//!
//! Bounds: one worker per SSH check holding a slot (at most two per host by
//! the scheduler's slot rule), and at most [`MAX_TRANSFERS`] concurrent
//! uploads per controller process ([`TransferPool`]). Every remote command is
//! bounded by its own deadline and is killed when the worker is cancelled or
//! the operator interrupts ([`run_bounded`]).
//!
//! A staged or started state is never a result: the worker hands a finished
//! run back only through the durable `result.json` that the controller then
//! verifies with the existing evidence path.

use super::{
    durable, forget, keep_evidence, kv, read_handshake, record_leak, recorded_leak,
    runtime_deadline_code, safe_extract, ssh_deadline, step_outcome, telemetry, timed, timed_data,
    Intent, Lease, NativeJob, SshLink,
};
use crate::release::error::{Step, Stop};
use crate::release::timing::{Binding, EventInput};
use crate::release::util::{is_sha256, sha256_file};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Concurrent uploads per controller process.
pub const MAX_TRANSFERS: usize = 2;
/// Bound for one blob upload (unchanged from the former `receive` bound).
pub const STAGE_SECONDS: u64 = 1800;
/// Unused cached blobs older than this are evicted (once per invocation and
/// host, before the first upload). Never part of a run's own cleanup.
pub const EVICT_DAYS: u32 = 7;
/// How long dropping a worker waits for it to stop its owned subprocess.
pub const JOIN_SECONDS: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStage {
    Queued,
    Staging,
    Running,
    Collecting,
    Cleanup,
    Done,
}

impl CheckStage {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStage::Queued => "queued",
            CheckStage::Staging => "staging",
            CheckStage::Running => "running",
            CheckStage::Collecting => "collecting",
            CheckStage::Cleanup => "cleanup",
            CheckStage::Done => "done",
        }
    }
}

/// One immutable input staged for a check, identified only by its digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobUse {
    /// `kit | asset`
    pub role: String,
    pub sha256: String,
    pub bytes: u64,
    /// The verified blob was already in the host's cache.
    pub reused: bool,
    pub sent_bytes: u64,
}

/// Cancellation: the worker's own flag or the operator's interrupt.
#[derive(Clone)]
pub struct Cancel {
    own: Arc<AtomicBool>,
    global: Arc<AtomicBool>,
}

impl Cancel {
    pub fn new(own: Arc<AtomicBool>, global: Arc<AtomicBool>) -> Cancel {
        Cancel { own, global }
    }
    pub fn is_set(&self) -> bool {
        self.own.load(Ordering::SeqCst) || self.global.load(Ordering::SeqCst)
    }
    fn check(&self) -> Step {
        if self.is_set() {
            return Err(interrupted());
        }
        Ok(())
    }
}

fn interrupted() -> Stop {
    Stop::new(
        "interrupted",
        "interrupted by the operator; the allocation and its intent are kept for reconciliation",
    )
}

/// Run `cmd` with a wall-clock deadline, killing its process group when the
/// deadline passes (`TimedOut`) or `cancel` is set (`Interrupted`). `stdin`
/// streams a file (an upload); otherwise stdin is empty.
pub fn run_bounded(
    cmd: &mut Command,
    stdin: Option<&Path>,
    deadline: Duration,
    cancel: Option<&Cancel>,
) -> std::io::Result<Output> {
    use std::io::{Read, Seek};
    match stdin {
        Some(p) => {
            cmd.stdin(std::fs::File::open(p)?);
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    // File captures cannot be held open like pipes by a descendant after
    // the SSH leader exits. Keep draining inside the process-owner bound.
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    cmd.stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let reap = |child: &mut std::process::Child| {
        #[cfg(unix)]
        let group = nix::unistd::Pid::from_raw(child.id() as i32);
        #[cfg(unix)]
        let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        let _ = child.kill();
        let _ = child.wait();
        // SIGKILL is asynchronous: a descendant can outlive this call by a
        // scheduling quantum. Return only once the group is gone (bounded).
        #[cfg(unix)]
        {
            let gone = Instant::now() + Duration::from_secs(1);
            while nix::sys::signal::killpg(group, None).is_ok() && Instant::now() < gone {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    let until = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                reap(&mut child);
                break status;
            }
            Ok(None) => {}
            Err(e) => {
                reap(&mut child);
                return Err(e);
            }
        }
        let cancelled = cancel.is_some_and(Cancel::is_set);
        if cancelled || Instant::now() >= until {
            reap(&mut child);
            return Err(if cancelled {
                std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")
            } else {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "no result within {} s; the command was stopped",
                        deadline.as_secs()
                    ),
                )
            });
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    stdout.rewind()?;
    stderr.rewind()?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout.read_to_end(&mut out)?;
    stderr.read_to_end(&mut err)?;
    Ok(Output {
        status,
        stdout: out,
        stderr: err,
    })
}

// ── transfer pool ────────────────────────────────────────────────────────────

#[derive(Default)]
struct PoolState {
    active: usize,
    peak: usize,
    /// `(host, sha256)` blobs being queried or uploaded right now.
    inflight: BTreeSet<(String, String)>,
    /// Hosts whose cache was already offered for eviction this invocation.
    evicted: BTreeSet<String>,
}

/// Bounds concurrent uploads and serializes work on the same blob of the
/// same host, so two checks that share bytes upload them once.
pub struct TransferPool {
    limit: usize,
    state: Mutex<PoolState>,
    cv: Condvar,
}

/// Exclusive use of one `(host, sha256)` while it is queried or uploaded.
pub struct BlobClaim<'a> {
    pool: &'a TransferPool,
    key: (String, String),
}

/// One of the `MAX_TRANSFERS` upload slots.
pub struct Permit<'a> {
    pool: &'a TransferPool,
}

impl TransferPool {
    pub fn new(limit: usize) -> Arc<TransferPool> {
        Arc::new(TransferPool {
            limit: limit.max(1),
            state: Mutex::default(),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_until(&self, cancel: &Cancel, mut ready: impl FnMut(&mut PoolState) -> bool) -> Step {
        let mut s = self.lock();
        loop {
            cancel.check()?;
            if ready(&mut s) {
                return Ok(());
            }
            s = self
                .cv
                .wait_timeout(s, Duration::from_millis(100))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    pub fn claim_blob(&self, host: &str, sha256: &str, cancel: &Cancel) -> Step<BlobClaim<'_>> {
        let key = (host.to_string(), sha256.to_string());
        self.wait_until(cancel, |s| s.inflight.insert(key.clone()))?;
        Ok(BlobClaim { pool: self, key })
    }

    pub fn permit(&self, cancel: &Cancel) -> Step<Permit<'_>> {
        let limit = self.limit;
        self.wait_until(cancel, |s| {
            if s.active < limit {
                s.active += 1;
                s.peak = s.peak.max(s.active);
                true
            } else {
                false
            }
        })?;
        Ok(Permit { pool: self })
    }

    /// True exactly once per host and pool (one eviction pass per invocation).
    pub fn first_visit(&self, host: &str) -> bool {
        self.lock().evicted.insert(host.to_string())
    }

    /// Highest number of concurrent uploads seen (tests and measurement).
    #[cfg(test)]
    pub fn peak(&self) -> usize {
        self.lock().peak
    }
}

impl Drop for BlobClaim<'_> {
    fn drop(&mut self) {
        self.pool.lock().inflight.remove(&self.key);
        self.pool.cv.notify_all();
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.pool.lock().active -= 1;
        self.pool.cv.notify_all();
    }
}

// ── the worker ───────────────────────────────────────────────────────────────

/// What the worker publishes, and what the controller hands it.
pub struct WorkerView {
    pub stage: CheckStage,
    pub since: awman_time::DateTime<awman_time::Utc>,
    /// `"kit upload 486 MB"`, `"waiting for a transfer slot"` …
    pub detail: String,
    pub blobs: Vec<BlobUse>,
    /// The supervisor's authenticated start handshake, until the controller
    /// turns it into the lease.
    pub started: Option<Vec<u8>>,
    /// The end of the worker: the durable result (or `None` when nothing
    /// finished), or the stop. Never a staged state.
    pub finished: Option<Step<Option<(PathBuf, i32)>>>,
    /// Controller → worker: the lease written with the controller's clock.
    lease: Option<Lease>,
    /// Controller → worker: a status request and whether the lease's
    /// deadline (controller clock) has passed.
    tick: Option<bool>,
}

type Shared = Arc<(Mutex<WorkerView>, Condvar)>;

/// What a new worker starts with.
pub enum Mode {
    /// Stage and start the allocation named by this (already durable) intent.
    Stage(Intent),
    /// Monitor, collect and clean a leased run started earlier.
    Monitor(Lease),
    /// Clean a leased run whose result is void, then report this stop.
    Discard(Lease, Stop),
}

/// One owned worker thread for one SSH check.
pub struct CheckWorker {
    shared: Shared,
    cancel: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    pub intent: Option<Intent>,
}

impl CheckWorker {
    pub fn spawn(
        link: SshLink,
        job: NativeJob,
        mode: Mode,
        pool: Arc<TransferPool>,
        interrupted: Arc<AtomicBool>,
    ) -> CheckWorker {
        let shared: Shared = Arc::new((
            Mutex::new(WorkerView {
                stage: CheckStage::Queued,
                since: awman_time::Utc::now(),
                detail: "queued".into(),
                blobs: Vec::new(),
                started: None,
                finished: None,
                lease: match &mode {
                    Mode::Stage(_) => None,
                    Mode::Monitor(l) | Mode::Discard(l, _) => Some(l.clone()),
                },
                tick: None,
            }),
            Condvar::new(),
        ));
        let own = Arc::new(AtomicBool::new(false));
        let intent = match &mode {
            Mode::Stage(i) => Some(i.clone()),
            _ => None,
        };
        let w = Worker {
            link,
            job,
            pool,
            shared: shared.clone(),
            cancel: Cancel::new(own.clone(), interrupted),
        };
        let join = std::thread::Builder::new()
            .name(format!("native-{}", w.job.plan.id))
            .spawn(move || w.run(mode))
            .ok();
        let worker = CheckWorker {
            shared,
            cancel: own,
            join,
            intent,
        };
        if worker.join.is_none() {
            worker.view().finished = Some(Err(Stop::new(
                "state-corrupt",
                "cannot start the native check worker thread",
            )));
        }
        worker
    }

    fn view(&self) -> std::sync::MutexGuard<'_, WorkerView> {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn stage(&self) -> (CheckStage, String) {
        let v = self.view();
        (v.stage, v.detail.clone())
    }

    pub fn blobs(&self) -> Vec<BlobUse> {
        self.view().blobs.clone()
    }

    pub fn has_lease(&self) -> bool {
        self.view().lease.is_some()
    }

    pub fn take_started(&self) -> Option<Vec<u8>> {
        self.view().started.take()
    }

    pub fn take_finished(&mut self) -> Option<Step<Option<(PathBuf, i32)>>> {
        let done = self.view().finished.take()?;
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        Some(done)
    }

    /// Hand the worker the lease the controller just recorded.
    pub fn hand_lease(&self, lease: Lease) {
        self.view().lease = Some(lease);
        self.shared.1.notify_all();
    }

    /// Ask for one status round (coalesced with a pending one).
    pub fn tick(&self, deadline_passed: bool) {
        let mut v = self.view();
        v.tick = Some(v.tick.unwrap_or(false) || deadline_passed);
        drop(v);
        self.shared.1.notify_all();
    }

    /// Stop the worker and its subprocess; true once the thread has ended.
    /// Its allocation, intent or lease are kept for reconciliation.
    pub fn cancel_and_join(&mut self, within: Duration) -> bool {
        self.cancel.store(true, Ordering::SeqCst);
        self.shared.1.notify_all();
        let Some(j) = self.join.take() else {
            return true;
        };
        let until = Instant::now() + within;
        while !j.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        if j.is_finished() {
            let _ = j.join();
            true
        } else {
            // Still draining a subprocess kill; keep the handle so a later
            // drain can join it. Never detached silently.
            self.join = Some(j);
            false
        }
    }
}

impl Drop for CheckWorker {
    fn drop(&mut self) {
        self.cancel_and_join(Duration::from_secs(JOIN_SECONDS));
    }
}

struct Worker {
    link: SshLink,
    job: NativeJob,
    pool: Arc<TransferPool>,
    shared: Shared,
    cancel: Cancel,
}

impl Worker {
    fn view(&self) -> std::sync::MutexGuard<'_, WorkerView> {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, stage: CheckStage, detail: impl Into<String>) {
        let mut v = self.view();
        if v.stage != stage {
            v.since = awman_time::Utc::now();
        }
        v.stage = stage;
        v.detail = detail.into();
    }

    fn ssh(&self, args: &[&str]) -> Step<Vec<u8>> {
        self.link
            .ssh_within(args, None, ssh_deadline(args[0]), Some(&self.cancel))
    }

    fn run(self, mode: Mode) {
        let end = match mode {
            Mode::Stage(intent) => match self.stage(&intent) {
                Ok(facts) => {
                    self.view().started = Some(facts);
                    self.monitor()
                }
                Err(e) => Err(e),
            },
            Mode::Monitor(_) => self.monitor(),
            Mode::Discard(lease, stop) => self.discard(&lease).and(Err(stop)),
        };
        let mut v = self.view();
        if v.stage != CheckStage::Done {
            v.since = awman_time::Utc::now();
        }
        v.stage = CheckStage::Done;
        v.detail = match &end {
            Ok(_) => "finished".into(),
            Err(e) => e.code.clone(),
        };
        v.finished = Some(end);
        drop(v);
        self.shared.1.notify_all();
    }

    /// Today's start sequence, with blobs staged through the host cache.
    /// Returns the authenticated start handshake.
    fn stage(&self, intent: &Intent) -> Step<Vec<u8>> {
        let job = &self.job;
        let (root, allocation) = (intent.root.as_str(), intent.allocation.as_str());
        self.set(CheckStage::Queued, "querying the recorded allocation");
        let facts = self.ssh(&["query", root, allocation])?;
        match kv(&facts).get("state").map(String::as_str).unwrap_or("") {
            // Started before an interruption (or a lost response): adopt it.
            "started" => return self.authenticated(intent, facts),
            "foreign" => {
                forget(job);
                return Err(Stop::new(
                    "linux-host-prerequisite",
                    format!(
                        "allocation {root} on {} is not ours; it was left untouched",
                        self.link.destination
                    ),
                ));
            }
            // The launch was interrupted before its identity was recorded:
            // stop whatever it owns, then prepare the same allocation again.
            "launching" => self.link.cleanup(root, allocation, Some(&self.cancel))?,
            _ => {}
        }
        self.set(CheckStage::Staging, "allocating");
        let allocated = String::from_utf8_lossy(&self.ssh(&["alloc", root, allocation])?)
            .trim()
            .to_string();
        if allocated != root {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!("unexpected allocation {allocated}"),
            ));
        }
        for d in job.plan.downloads() {
            let _claim = self
                .pool
                .claim_blob(&self.link.destination, &d.sha256, &self.cancel)?;
            self.set(CheckStage::Staging, format!("host fixture {}", d.id));
            let trace = telemetry::controller(job);
            let span = trace.operation(
                EventInput::interval("native", "check.transfer", Binding::default())
                    .datum("stage", "host-fixture-fetch")
                    .datum("fixture", d.id.clone())
                    .datum("sha256", d.sha256.clone())
                    .datum("direction", "public-to-host"),
            );
            let result = self.ssh(&["fixture", root, &d.id, &d.sha256, &d.url, &d.file]);
            span.finish(step_outcome(&result));
            if let Ok(bytes) = &result {
                let facts = kv(bytes);
                trace.metadata(serde_json::Map::from_iter([
                    (
                        "fixture_state".into(),
                        serde_json::json!(facts
                            .get("fixture_state")
                            .map(String::as_str)
                            .unwrap_or("unknown")),
                    ),
                    (
                        "state_source".into(),
                        "host-reported-cache-verification".into(),
                    ),
                    (
                        "bytes".into(),
                        serde_json::json!(facts.get("bytes").and_then(|s| s.parse::<u64>().ok())),
                    ),
                ]));
            }
            trace.finish(result.is_ok());
            result?;
        }
        if self.pool.first_visit(&self.link.destination) {
            // Best effort and bounded; a failure never blocks the check.
            self.set(CheckStage::Staging, "evicting unused cached blobs");
            let _ = self.ssh(&["blob-evict", &EVICT_DAYS.to_string()]);
        }
        let kit = self.blob(
            "kit",
            &job.kit_tar,
            &job.kit_tar_sha256,
            root,
            allocation,
            ("kit.tar", "600"),
            "kit-upload",
        )?;
        self.view().blobs.push(kit);
        let asset = self.blob(
            "asset",
            &job.asset,
            &job.asset_sha256,
            root,
            allocation,
            ("asset", "700"),
            "asset-upload",
        )?;
        self.view().blobs.push(asset);
        self.set(CheckStage::Running, "starting the kit runner");
        let started = timed(
            job,
            "check.transfer",
            "worker-script-and-start-handshake",
            || self.ssh(&["start", root, &job.asset_sha256, allocation]),
        )?;
        self.authenticated(intent, started)
    }

    /// An identity that does not authenticate a process is never trusted:
    /// the allocation is cleaned instead.
    fn authenticated(&self, intent: &Intent, facts: Vec<u8>) -> Step<Vec<u8>> {
        let boot = kv(&facts).get("boot").cloned().unwrap_or_default();
        if read_handshake(&facts).is_some() && !boot.is_empty() {
            return Ok(facts);
        }
        self.link
            .cleanup(&intent.root, &intent.allocation, Some(&self.cancel))?;
        forget(&self.job);
        Err(Stop::new(
            "linux-host-prerequisite",
            format!(
                "the {} run on {} reported no process identity; its allocation was cleaned",
                self.job.plan.id, self.link.destination
            ),
        ))
    }

    /// Put one immutable input into the run root through the host's
    /// digest-addressed cache: verify the local bytes, upload only when the
    /// host has no verified copy, then make a private copy for this run.
    #[allow(clippy::too_many_arguments)]
    fn blob(
        &self,
        role: &str,
        local: &Path,
        sha256: &str,
        root: &str,
        allocation: &str,
        (dest, mode): (&str, &str),
        stage: &str,
    ) -> Step<BlobUse> {
        let job = &self.job;
        self.set(CheckStage::Staging, format!("verifying the local {role}"));
        let actual =
            sha256_file(local).map_err(|e| Stop::new("kit-invalid", format!("{role}: {e:#}")))?;
        if !is_sha256(sha256) || actual != sha256 {
            return Err(Stop::new(
                "kit-invalid",
                format!(
                    "{}: the local {role} bytes ({actual}) differ from the attested digest {sha256:?}",
                    job.plan.id
                ),
            ));
        }
        let bytes = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        let waited = Instant::now();
        self.set(
            CheckStage::Staging,
            format!("waiting for the shared {role}"),
        );
        let _claim = self
            .pool
            .claim_blob(&self.link.destination, sha256, &self.cancel)?;
        let state = kv(&self.ssh(&["blob-query", sha256])?)
            .remove("state")
            .unwrap_or_default();
        let reused = state == "present";
        let mut permit = None;
        if !reused {
            self.set(CheckStage::Staging, "waiting for a transfer slot");
            permit = Some(self.pool.permit(&self.cancel)?);
        }
        let data = serde_json::Map::from_iter([
            ("bytes".into(), serde_json::json!(bytes)),
            (
                "sent_bytes".into(),
                serde_json::json!(if reused { 0 } else { bytes }),
            ),
            ("reused".into(), serde_json::json!(reused)),
            ("sha256".into(), serde_json::json!(sha256)),
            ("cache_state".into(), serde_json::json!(state)),
            (
                "transfer_wait_ms".into(),
                serde_json::json!(waited.elapsed().as_millis() as u64),
            ),
            ("direction".into(), "controller-to-host".into()),
        ]);
        self.set(
            CheckStage::Staging,
            if reused {
                format!("{role} cached on host ({} MB)", bytes >> 20)
            } else {
                format!("{role} upload {} MB", bytes >> 20)
            },
        );
        timed_data(job, "check.transfer", stage, data, || {
            if !reused {
                self.receive(local, sha256, allocation)?;
            }
            drop(permit.take());
            self.ssh(&["blob-use", root, allocation, sha256, dest, mode])
        })?;
        Ok(BlobUse {
            role: role.into(),
            sha256: sha256.into(),
            bytes,
            reused,
            sent_bytes: if reused { 0 } else { bytes },
        })
    }

    /// Upload into the host's private temp; the host verifies and renames.
    /// A lost response is reconciled by asking for the blob again, never by
    /// a second upload of bytes the host already verified.
    fn receive(&self, local: &Path, sha256: &str, allocation: &str) -> Step {
        let sent = self.link.upload(
            &["blob-receive", sha256, allocation],
            local,
            Duration::from_secs(STAGE_SECONDS),
            &self.cancel,
        );
        match sent {
            Ok(_) => Ok(()),
            Err(e) if e.code == "linux-host-unreachable" => {
                let state = kv(&self.ssh(&["blob-query", sha256])?)
                    .remove("state")
                    .unwrap_or_default();
                if state == "present" {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Wait for the lease, then answer the controller's status requests
    /// until the run finishes; collect, clean and return the durable result.
    fn monitor(&self) -> Step<Option<(PathBuf, i32)>> {
        let lease = loop {
            self.cancel.check()?;
            let v = self.view();
            if let Some(l) = v.lease.clone() {
                break l;
            }
            let _ = self.shared.1.wait_timeout(v, Duration::from_millis(100));
        };
        self.set(
            CheckStage::Running,
            format!("running on {}", self.link.destination),
        );
        let pid = lease.pid.to_string();
        let ident = [
            lease.root.as_str(),
            lease.allocation.as_str(),
            pid.as_str(),
            lease.start.as_str(),
            lease.boot_id.as_str(),
        ];
        let with = |cmd: &'static str| std::iter::once(cmd).chain(ident).collect::<Vec<_>>();
        let job = &self.job;
        let finished_at = loop {
            let deadline_passed = loop {
                self.cancel.check()?;
                let mut v = self.view();
                if let Some(d) = v.tick.take() {
                    break d;
                }
                let _ = self.shared.1.wait_timeout(v, Duration::from_millis(100));
            };
            let facts = kv(&self.ssh(&with("status"))?);
            match facts.get("state").map(String::as_str).unwrap_or("") {
                "done" => break facts.get("finished_at").cloned(),
                "running" if !deadline_passed => continue,
                "running" => {
                    self.ssh(&with("kill"))?;
                    self.discard(&lease)?;
                    return Err(Stop::new(
                        runtime_deadline_code(job),
                        format!(
                            "{} exceeded its {} s budget on {}",
                            job.plan.id, job.deadline_seconds, self.link.destination
                        ),
                    ));
                }
                "foreign" => {
                    forget(job);
                    return Err(Stop::new(
                        "linux-host-prerequisite",
                        format!(
                            "allocation {} on {} is not ours; it was left untouched",
                            lease.root, self.link.destination
                        ),
                    ));
                }
                _ => {
                    // Dead and incomplete (host reboot, lost process): clean
                    // only our allocation; the next make release reruns it.
                    self.discard(&lease)?;
                    return Err(Stop::new(
                        "linux-host-unreachable",
                        format!(
                            "the {} run on {} stopped before finishing",
                            job.plan.id, self.link.destination
                        ),
                    ));
                }
            }
        };
        if let Some(at) = finished_at.filter(|t| t.bytes().all(|b| b.is_ascii_digit())) {
            // Remote finish (host clock, seconds) for delayed-collection timing.
            let _ = std::fs::write(job.out_dir.join("remote-finished-at"), at);
        }
        self.set(CheckStage::Collecting, "collecting the result");
        let swept = kv(&self.ssh(&["sweep", &lease.root, &lease.allocation])?)
            .get("swept")
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0);
        if swept > 0 {
            record_leak(job, &format!("{swept} on {}", self.link.destination))?;
        }
        let bundle = job.out_dir.join("remote-out.tar");
        let bytes = timed(job, "check.transfer", "result-download", || {
            self.ssh(&["collect", &lease.root, &lease.allocation])
        })?;
        std::fs::write(&bundle, bytes).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        let unpacked = job.out_dir.join("remote-out");
        safe_extract(&bundle, &unpacked)
            .map_err(|e| Stop::new("native-result-invalid", e.message))?;
        keep_evidence(&unpacked, &job.out_dir)?;
        self.discard(&lease)?;
        if let Some(leak) = recorded_leak(job) {
            return Err(leak);
        }
        durable(job).map(Some).ok_or_else(|| {
            Stop::new(
                "native-result-invalid",
                format!("{} returned no result.json", job.plan.id),
            )
        })
    }

    /// Stop, remove and forget the leased allocation.
    fn discard(&self, lease: &Lease) -> Step {
        self.set(CheckStage::Cleanup, "reconciling the allocation");
        timed(
            &self.job,
            "check.cleanup",
            "remote-supervisor-reconcile",
            || {
                self.link
                    .cleanup(&lease.root, &lease.allocation, Some(&self.cancel))
            },
        )?;
        forget(&self.job);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    /// hygiene-allow(H2): tests the production subprocess owner with private TestSandbox environment and a bounded parent supervisor; no real SSH or agent is run.
    fn an_exited_leader_cannot_leave_pipe_drainers_waiting_for_descendants() {
        let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "release::native::staging::descendant_capture",
        ));
        let began = Instant::now();
        let out = run_bounded(
            Command::new("sh")
                .env_clear()
                .envs(s.env().iter())
                .args(["-c", "sleep 3 & printf captured; printf diagnostic >&2"]),
            None,
            Duration::from_millis(100),
            None,
        )
        .unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "leader exit must not join a pipe reader outside the deadline"
        );
        assert!(out.status.success());
        assert_eq!(out.stdout, b"captured");
        assert_eq!(out.stderr, b"diagnostic");
        s.finish();
    }

    fn cancel() -> (Arc<AtomicBool>, Cancel) {
        let own = Arc::new(AtomicBool::new(false));
        (own.clone(), Cancel::new(own, Arc::default()))
    }

    #[test]
    fn the_pool_never_exceeds_its_transfer_limit() {
        let pool = TransferPool::new(MAX_TRANSFERS);
        let (_, c) = cancel();
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pairs = std::sync::Barrier::new(MAX_TRANSFERS);
        std::thread::scope(|s| {
            let pairs = &pairs;
            for _ in 0..6 {
                let (pool, c, live) = (&pool, c.clone(), live.clone());
                s.spawn(move || {
                    let _p = pool.permit(&c).unwrap();
                    let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(n <= MAX_TRANSFERS, "{n} concurrent uploads");
                    pairs.wait();
                    live.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(pool.peak(), MAX_TRANSFERS);
    }

    #[test]
    fn the_same_blob_on_the_same_host_is_claimed_by_one_worker_at_a_time() {
        let pool = TransferPool::new(MAX_TRANSFERS);
        let (_, c) = cancel();
        let first = pool.claim_blob("build@kvm1", &"a".repeat(64), &c).unwrap();
        // Another host or digest is independent.
        drop(pool.claim_blob("build@kvm2", &"a".repeat(64), &c).unwrap());
        drop(pool.claim_blob("build@kvm1", &"b".repeat(64), &c).unwrap());
        let (own, waiting) = cancel();
        let (tx, rx) = std::sync::mpsc::channel();
        let blocked = std::thread::scope(|s| {
            let h = s.spawn(|| {
                tx.send(()).unwrap();
                pool.claim_blob("build@kvm1", &"a".repeat(64), &waiting)
                    .map(drop)
            });
            rx.recv_timeout(Duration::from_secs(2))
                .expect("contending worker ready");
            own.store(true, Ordering::SeqCst);
            h.join().unwrap()
        });
        assert_eq!(blocked.unwrap_err().code, "interrupted");
        drop(first);
        drop(pool.claim_blob("build@kvm1", &"a".repeat(64), &c).unwrap());
        assert!(pool.first_visit("build@kvm1"));
        assert!(!pool.first_visit("build@kvm1"));
    }

    #[cfg(unix)]
    #[test]
    /// hygiene-allow(H2): invokes the production bounded subprocess owner with a private TestSandbox environment; proves cancellation of that owner rather than substituting another supervisor.
    fn a_cancelled_command_is_killed_promptly() {
        let sandbox = awman_test_support::TestSandbox::for_test(
            awman_test_support::TestCase::component("release::native::staging::cancel"),
        );
        let pid = sandbox.root().join("started");
        let marker = pid.clone();
        let env = sandbox.env().clone();
        let (own, c) = cancel();
        let began = Instant::now();
        let h = std::thread::spawn(move || {
            run_bounded(
                Command::new("sh")
                    .env_clear()
                    .envs(env.iter())
                    .args(["-c", "echo $$ > \"$1\"; exec sleep 300", "sh"])
                    .arg(marker),
                None,
                Duration::from_secs(300),
                Some(&c),
            )
        });
        awman_test_support::wait_for("owned command started", Duration::from_secs(5), || {
            pid.exists().then_some(())
        });
        own.store(true, Ordering::SeqCst);
        let err = h.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(began.elapsed() < Duration::from_secs(10));
    }
}
