//! Native checks without runners (design 3.4, 7.9, 7.10).
//!
//! The command verifies the attested kit, extracts it safely, and runs
//! `<kit>/bin/xtask test kit-run` either locally (`LocalHost`, the Apple
//! Silicon Mac) or over SSH (`SshHost`, the Linux KVM host). Neither a checkout
//! nor Cargo is used on either host.
//!
//! Before any host work an intent (`native/<id>/intent.json`, random
//! allocation ID and root) is written atomically; after the started process
//! confirms its identity it becomes a lease (`lease.json`): allocation, host
//! boot ID, PID and process start time, deadline. Resume adopts a durable
//! completed result first, adopts or cleans the allocation an intent names,
//! waits for authenticated live work, and only kills work whose identity it
//! can prove it owns. Owned processes that outlive a finished run void its
//! result.

use super::error::{Step, Stop};
use super::journal::NativeRecord;
use super::plan::{Download, NativePlan};
use super::util::{is_sha256, private_dir, random_id, read_json, sha256_file, write_json};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod cleanup;
mod evidence;
pub(crate) mod fake;
pub mod inputs;
pub(crate) mod rehearsal;
pub mod staging;
pub(crate) mod telemetry;
use super::timing::{Binding, Data, EventInput, Outcome};
pub(crate) use cleanup::cleanup_attempt;
pub use staging::{BlobUse, CheckStage};

fn timed<T>(job: &NativeJob, event: &str, stage: &str, work: impl FnOnce() -> Step<T>) -> Step<T> {
    timed_data(job, event, stage, Data::new(), work)
}
fn timed_data<T>(
    job: &NativeJob,
    event: &str,
    stage: &str,
    data: Data,
    work: impl FnOnce() -> Step<T>,
) -> Step<T> {
    let trace = telemetry::controller(job);
    let span = trace.operation(
        EventInput::interval("native", event, Binding::default())
            .datum("stage", stage)
            .with_data(data),
    );
    let result = work();
    span.finish(step_outcome(&result));
    trace.finish(result.is_ok());
    result
}

/// The timing outcome of a step: interrupted or blocked work is never Failed.
fn step_outcome<T>(result: &Step<T>) -> Outcome {
    match result {
        Ok(_) => Outcome::Succeeded,
        Err(e) if e.kind == super::error::Kind::Blocked => Outcome::Blocked,
        Err(e)
            if matches!(
                e.kind,
                super::error::Kind::Interrupted | super::error::Kind::Killed
            ) =>
        {
            Outcome::Interrupted
        }
        Err(_) => Outcome::Failed,
    }
}

fn timed_cleanup(job: &NativeJob, work: impl FnOnce() -> Step<bool>) -> Step<bool> {
    let trace = telemetry::controller(job);
    let span = trace.span("check.cleanup", "local-supervisor-reconcile");
    let result = work();
    let passed = matches!(result, Ok(false));
    span.finish(if passed {
        Outcome::Succeeded
    } else {
        Outcome::Failed
    });
    trace.finish(passed);
    result
}

/// Longest Unix socket path the kernel accepts on macOS (sun_path 104 incl. NUL).
pub const SUN_PATH_MAX: usize = 103;
/// Bytes the artifact harness appends below `--tmproot` for its deepest
/// guest socket unless the kit declares `socket_suffix_bytes` (incident I1).
pub const DEFAULT_SOCKET_SUFFIX: usize = 64;
/// Largest expanded kit accepted (bytes).
pub const KIT_MAX_BYTES: u64 = 8 << 30;

#[derive(Clone)]
pub struct NativeJob {
    pub plan: NativePlan,
    pub commit: String,
    pub tree: String,
    pub asset: PathBuf,
    pub asset_sha256: String,
    pub kit_tar: PathBuf,
    /// Digest of the attested kit archive (`KitRecord.sha256`): the identity
    /// of the staged kit blob. Re-hashed before any upload.
    pub kit_tar_sha256: String,
    /// Hash of extracted kit.json, pinned when the tar attestation was verified.
    pub kit_sha256: String,
    pub manifest_sha256: String,
    pub plan_sha256: String,
    pub policy_sha256: String,
    /// The verified, extracted kit.
    pub kit_dir: PathBuf,
    /// Verified local copies of every download (local host only).
    pub downloads: Vec<(Download, PathBuf)>,
    /// Durable per-check state: lease, result, raw evidence.
    pub out_dir: PathBuf,
    pub deadline_seconds: u64,
}

pub trait NativeHost {
    fn cancel(&self, job: &NativeJob, world: &super::world::World) -> Step;
    fn describe(&self) -> String;
    /// Preflight: every capability this host needs, before long work.
    fn probe(&self, plan: &NativePlan) -> Step;
    /// Start (or adopt) the check. Idempotent: a completed durable result or
    /// authenticated live work is never restarted. Never blocks on a
    /// transfer: `Pending` means owned staging work is still outstanding.
    fn start(&self, job: &NativeJob, world: &super::world::World) -> Step<Launch>;
    /// `Some((durable result.json, kit-run exit))` once finished.
    fn poll(&self, job: &NativeJob, world: &super::world::World) -> Step<Option<(PathBuf, i32)>>;
    /// Where the check is, for progress and the journal. Never a result.
    fn stage(&self, _job: &NativeJob) -> Option<(CheckStage, String)> {
        None
    }
    /// Immutable inputs staged so far (digest, bytes, cache reuse).
    fn blobs(&self, _job: &NativeJob) -> Vec<BlobUse> {
        Vec::new()
    }
    /// Interrupt path: stop owned workers within `within`, keeping every
    /// intent and lease for reconciliation. False while still draining.
    fn drain(&self, _within: std::time::Duration) -> bool {
        true
    }
}

/// What `NativeHost::start` achieved without blocking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Owned staging work is outstanding; nothing has started yet.
    Pending(CheckStage, String),
    /// The run is started, adopted or already finished: poll it.
    Started,
}

/// The durable result already copied into the private state, if any.
pub fn durable(job: &NativeJob) -> Option<(PathBuf, i32)> {
    let result = job.out_dir.join("result.json");
    let exit = std::fs::read_to_string(job.out_dir.join("exit"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    result.exists().then_some((result, exit))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lease {
    pub allocation: String,
    pub host: String,
    pub boot_id: String,
    pub root: String,
    pub pid: u32,
    pub start: String,
    pub deadline: awman_time::DateTime<awman_time::Utc>,
}

// ── kit verification and safe extraction ─────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct Kit {
    pub schema: u32,
    pub native_id: String,
    pub commit: String,
    pub tree: String,
    pub triple: String,
    pub manifest_sha256: String,
    pub plan_sha256: String,
    pub policy_sha256: String,
    pub files: BTreeMap<String, String>,
    pub fixtures: serde_json::Value,
    pub previous_release: Option<serde_json::Value>,
    #[serde(alias = "expected_tests")]
    pub tests: Vec<String>,
    #[serde(default)]
    pub socket_suffix_bytes: Option<usize>,
}

/// Extract `tar` into a fresh `dest`: only relative regular files and
/// directories, no links or devices, no duplicates, bounded size;
/// executable bits only under `bin/` and the compiled test payload.
pub fn safe_extract(tar_path: &Path, dest: &Path) -> Step {
    let bad = |m: String| Stop::new("kit-invalid", format!("{}: {m}", tar_path.display()));
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(|e| bad(e.to_string()))?;
    }
    private_dir(dest).map_err(|e| bad(format!("{e:#}")))?;
    let file = std::fs::File::open(tar_path).map_err(|e| bad(e.to_string()))?;
    let mut archive = tar::Archive::new(file);
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    for entry in archive.entries().map_err(|e| bad(e.to_string()))? {
        let mut entry = entry.map_err(|e| bad(e.to_string()))?;
        let path = entry.path().map_err(|e| bad(e.to_string()))?.into_owned();
        let normal = path.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        });
        if !normal || path.as_os_str().is_empty() {
            return Err(bad(format!("unsafe path {}", path.display())));
        }
        let rel: PathBuf = path
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect();
        if rel.as_os_str().is_empty() {
            continue;
        }
        if !seen.insert(rel.clone()) {
            return Err(bad(format!("duplicate entry {}", rel.display())));
        }
        let kind = entry.header().entry_type();
        let target = dest.join(&rel);
        if kind.is_dir() {
            private_dir(&target).map_err(|e| bad(format!("{e:#}")))?;
            continue;
        }
        if !kind.is_file() {
            return Err(bad(format!("{} is not a regular file", rel.display())));
        }
        total = total
            .checked_add(entry.header().size().unwrap_or(u64::MAX))
            .ok_or_else(|| bad("expanded kit size overflows".into()))?;
        if total > KIT_MAX_BYTES {
            return Err(bad("expanded kit exceeds the size limit".into()));
        }
        if let Some(parent) = target.parent() {
            private_dir(parent).map_err(|e| bad(format!("{e:#}")))?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| bad(format!("{}: {e}", rel.display())))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| bad(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = (rel.starts_with("bin")
                || rel.starts_with("payload/target/debug/deps")
                || rel == Path::new("payload/target/debug/awman-fake-cli"))
                && entry.header().mode().unwrap_or(0) & 0o100 != 0;
            std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(if exec { 0o700 } else { 0o600 }),
            )
            .map_err(|e| bad(e.to_string()))?;
        }
    }
    Ok(())
}

/// Check the extracted kit: every file bound by `digests.json`, `kit.json`
/// for this check, commit and the plan's exact test selection.
pub fn check_kit(dir: &Path, plan: &NativePlan, commit: &str) -> Step<Kit> {
    let bad = |m: String| Stop::new("kit-invalid", format!("kit {}: {m}", plan.id));
    let digests: BTreeMap<String, String> =
        read_json(&dir.join("digests.json")).map_err(|e| bad(format!("{e:#}")))?;
    let mut files = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| bad(e.to_string()))? {
            let p = e.map_err(|e| bad(e.to_string()))?.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel != "digests.json" {
                    files.insert(rel);
                }
            }
        }
    }
    let listed: BTreeSet<String> = digests.keys().cloned().collect();
    if files != listed {
        return Err(bad(format!(
            "digests.json does not bind exactly the kit files (unlisted {:?}, missing {:?})",
            files.difference(&listed).collect::<Vec<_>>(),
            listed.difference(&files).collect::<Vec<_>>()
        )));
    }
    for (rel, want) in &digests {
        if sha256_file(&dir.join(rel)).map_err(|e| bad(format!("{e:#}")))? != *want {
            return Err(bad(format!("{rel} does not match digests.json")));
        }
    }
    let kit: Kit = read_json(&dir.join("kit.json")).map_err(|e| bad(format!("{e:#}")))?;
    if kit.schema != 1 || kit.native_id != plan.id || kit.commit != commit {
        return Err(bad("kit.json names another check, commit or schema".into()));
    }
    let mut runtime = digests.clone();
    runtime.remove("kit.json");
    if kit.files != runtime || kit.triple != plan.triple {
        return Err(bad(
            "kit runtime files or target differ from the plan".into()
        ));
    }
    let fixtures = serde_json::json!(plan
        .fixtures
        .iter()
        .map(|f| serde_json::json!({
            "id": f.id, "file": f.file, "arch": f.arch, "sha256": f.sha256
        }))
        .collect::<Vec<_>>());
    let previous =
        plan.previous_release.as_ref().filter(|p| !p.is_null()).map(
            |p| serde_json::json!({"triple":plan.triple,"asset":p["asset"],"sha256":p["sha256"]}),
        );
    if kit.fixtures != fixtures || kit.previous_release != previous {
        return Err(bad(
            "kit fixture or predecessor pins differ from the plan".into()
        ));
    }
    let want: BTreeSet<_> = plan.tests.iter().collect();
    let have: BTreeSet<_> = kit.tests.iter().collect();
    if want != have || have.len() != kit.tests.len() {
        return Err(bad(
            "kit test selection differs from the release plan".into()
        ));
    }
    if !dir.join("bin/xtask").is_file() {
        return Err(bad("bin/xtask is missing".into()));
    }
    Ok(kit)
}

// ── result verification ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct NativeResult {
    pub schema: u32,
    pub native_id: String,
    pub commit: String,
    pub tree: String,
    pub artifact_sha256: String,
    pub kit_sha256: String,
    pub outcome: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub reason_code: Option<String>,
    pub tests: Vec<TestResult>,
    #[serde(default)]
    pub host: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub finished: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TestResult {
    pub id: String,
    pub outcome: String,
}

/// A result proves a pass only when it binds this check's commit, tree,
/// asset and kit, reports exactly the expected tests, each passed, and the
/// exit code agrees. Copying a `passed` field proves nothing (design 7.2).
pub fn verify_result(job: &NativeJob, path: &Path, exit: i32) -> Step<NativeRecord> {
    let id = &job.plan.id;
    let invalid = |m: String| Stop::new("native-result-invalid", format!("{id}: {m}"));
    let r: NativeResult = read_json(path).map_err(|e| invalid(format!("{e:#}")))?;
    if r.schema != 1 {
        return Err(invalid(format!("unsupported result schema {}", r.schema)));
    }
    if &r.native_id != id || r.commit != job.commit || r.tree != job.tree {
        return Err(invalid("result names another check, commit or tree".into()));
    }
    if r.artifact_sha256 != job.asset_sha256 || r.kit_sha256 != job.kit_sha256 {
        return Err(invalid(
            "result is not bound to the exact asset and kit".into(),
        ));
    }
    let record = |outcome: &str| -> Step<NativeRecord> {
        Ok(NativeRecord {
            service: read_json::<serde_json::Value>(path)?
                .get("service")
                .cloned(),
            outcome: outcome.into(),
            result_sha256: sha256_file(path)?,
            asset_sha256: r.artifact_sha256.clone(),
            kit_sha256: r.kit_sha256.clone(),
            reason: r.reason.clone(),
            finished: r
                .finished
                .as_deref()
                .and_then(|t| awman_time::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&awman_time::Utc)),
            host: r
                .host
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string()),
                    )
                })
                .collect(),
        })
    };
    match (r.outcome.as_str(), exit) {
        ("blocked", 2) => {
            return Err(Stop::new(
                "native-blocked",
                format!(
                    "{id} blocked [{}] {}",
                    r.reason_code.as_deref().unwrap_or("unknown"),
                    r.reason.as_deref().unwrap_or("")
                ),
            ))
        }
        ("failed", 1) => {
            let failing: Vec<_> = r
                .tests
                .iter()
                .filter(|t| t.outcome != "passed")
                .map(|t| t.id.as_str())
                .collect();
            return Err(Stop::new(
                "native-failed",
                format!("{id}: {}", failing.join(", ")),
            ));
        }
        ("passed", 0) => {}
        (o, e) => return Err(invalid(format!("outcome `{o}` with exit {e}"))),
    }
    let mut seen = BTreeSet::new();
    for t in &r.tests {
        if !seen.insert(t.id.as_str()) {
            return Err(invalid(format!("test {} reported twice", t.id)));
        }
        if t.outcome != "passed" {
            return Err(invalid(format!(
                "passed result contains {} = {}",
                t.id, t.outcome
            )));
        }
    }
    let want: BTreeSet<&str> = job.plan.tests.iter().map(String::as_str).collect();
    if seen != want {
        return Err(invalid(format!(
            "executed tests differ from the plan (missing {:?}, extra {:?})",
            want.difference(&seen).collect::<Vec<_>>(),
            seen.difference(&want).collect::<Vec<_>>()
        )));
    }
    evidence::verify(job, path)?;
    record("passed")
}

// ── recovery identity ────────────────────────────────────────────────────────

/// Written atomically before anything is allocated or started (design
/// 7.10). A controller killed at any later point leaves this identity, and
/// resume uses it to adopt or clean exactly this allocation instead of
/// creating a second one. It becomes a `Lease` once the started process has
/// confirmed its own PID and start time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    pub allocation: String,
    pub host: String,
    pub root: String,
    /// Boot of the local host when the intent was recorded. Empty for the
    /// SSH host, whose supervisor reports its boot in the start handshake.
    #[serde(default)]
    pub boot_id: String,
}

/// An earlier invocation left work for this job (a durable result, a lease
/// or an intent), so `start` adopts or cleans it rather than launching anew.
pub fn recorded_work(job: &NativeJob) -> bool {
    durable(job).is_some() || lease_path(job).exists() || intent_path(job).exists()
}

fn lease_path(job: &NativeJob) -> PathBuf {
    job.out_dir.join("lease.json")
}

fn intent_path(job: &NativeJob) -> PathBuf {
    job.out_dir.join("intent.json")
}

/// Drop the recovery records once their allocation is gone.
fn forget(job: &NativeJob) {
    let _ = std::fs::remove_file(lease_path(job));
    let _ = std::fs::remove_file(intent_path(job));
}

fn valid_allocation(allocation: &str) -> bool {
    allocation.len() == 32
        && allocation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Work recorded on another host is never abandoned by starting a second
/// run here; the operator resumes with the host that owns it.
fn check_host(job: &NativeJob, recorded: &str, host: &str) -> Step {
    if recorded == host {
        return Ok(());
    }
    Err(Stop::new(
        "native-blocked",
        format!(
            "{} has unfinished work recorded on {recorded}, not {host}",
            job.plan.id
        ),
    )
    .with_remedy(format!(
        "run make release with the host that owns the work ({recorded}) so it is adopted or cleaned"
    )))
}

fn read_lease(job: &NativeJob, host: &str) -> Step<Option<Lease>> {
    match read_json::<Lease>(&lease_path(job)) {
        Ok(lease) => {
            check_host(job, &lease.host, host)?;
            Ok(Some(lease))
        }
        Err(e) if std::fs::symlink_metadata(lease_path(job)).is_ok() => Err(Stop::new(
            "state-corrupt",
            format!("{} has an unreadable ownership lease: {e:#}", job.plan.id),
        )),
        Err(_) => Ok(None),
    }
}

/// The recorded intent, or a new one written before any host work.
fn load_intent(
    job: &NativeJob,
    host: &str,
    boot_id: String,
    root_for: impl Fn(&str) -> String,
) -> Step<Intent> {
    let path = intent_path(job);
    if path.exists() {
        let intent: Intent = read_json(&path)?;
        check_host(job, &intent.host, host)?;
        if !valid_allocation(&intent.allocation) || intent.root != root_for(&intent.allocation) {
            return Err(Stop::new(
                "state-corrupt",
                format!("{} names an invalid allocation", path.display()),
            ));
        }
        return Ok(intent);
    }
    let allocation = random_id()?;
    let intent = Intent {
        root: root_for(&allocation),
        allocation,
        host: host.into(),
        boot_id,
    };
    write_json(&path, &intent)?;
    Ok(intent)
}

fn new_lease(
    job: &NativeJob,
    world: &super::world::World,
    intent: &Intent,
    boot_id: String,
    pid: u32,
    start: String,
) -> Lease {
    // Adopted work gets a fresh backstop deadline: the kit enforces its own
    // budget from its actual start, so it cannot overrun by more than that.
    Lease {
        allocation: intent.allocation.clone(),
        host: intent.host.clone(),
        boot_id,
        root: intent.root.clone(),
        pid,
        start,
        deadline: world.clock.now() + awman_time::Duration::seconds(job.deadline_seconds as i64),
    }
}

/// Record the lease, then retire the intent it replaces.
fn confirm(job: &NativeJob, lease: &Lease) -> Step {
    // Durable recovery identity first; telemetry never widens that window.
    write_json(&lease_path(job), lease)?;
    let _ = std::fs::remove_file(intent_path(job));
    let trace = telemetry::controller(job);
    trace.push(
        EventInput::instant("native", "check.start")
            .with_binding(Binding::default())
            .datum("stage", "authenticated-worker-handshake")
            .datum("host_label", job.plan.host.clone())
            .datum(
                "host_boot_identity_sha256",
                super::util::sha256(lease.boot_id.as_bytes()),
            )
            .datum("deadline_seconds", job.deadline_seconds)
            .datum("deadline_kind", "ceiling"),
    );
    trace.finish(true);
    Ok(())
}

/// Owned processes that outlived the kit runner. The record is durable, so a
/// resumed controller never accepts the result that came with them.
fn record_leak(job: &NativeJob, detail: &str) -> Step {
    write_json(&job.out_dir.join("leaks.json"), &detail)?;
    Ok(())
}

fn recorded_leak(job: &NativeJob) -> Option<Stop> {
    let detail: String = read_json(&job.out_dir.join("leaks.json")).ok()?;
    Some(Stop::new(
        "native-result-invalid",
        format!(
            "{}: owned processes were still running after the kit runner exited ({detail}); they were stopped and the result is not accepted",
            job.plan.id
        ),
    ))
}

/// `key=value` lines.
fn kv(bytes: &[u8]) -> BTreeMap<String, String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| {
            l.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// The PID and start time a started process wrote about itself.
fn read_handshake(text: &[u8]) -> Option<(u32, String)> {
    let facts = kv(text);
    let pid = facts.get("pid")?.parse::<u32>().ok().filter(|p| *p > 1)?;
    let start = facts.get("start")?.clone();
    (!start.is_empty()).then_some((pid, start))
}

// ── helpers for owned processes ──────────────────────────────────────────────

fn process_start(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

fn local_boot_id() -> String {
    if let Ok(id) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        return id.trim().to_string();
    }
    Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

/// Processes whose process group is `pgid` (`ps`, available on both hosts).
fn group_members(pgid: u32) -> Vec<u32> {
    let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,pgid="]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let group = fields.next()?.parse::<u32>().ok()?;
            (group == pgid).then_some(pid)
        })
        .collect()
}

/// Copy the completed evidence out of a disposable root before cleanup.
fn keep_evidence(from: &Path, to: &Path) -> Step {
    private_dir(to)?;
    for e in
        std::fs::read_dir(from).map_err(|e| Stop::new("native-result-invalid", e.to_string()))?
    {
        let p = e
            .map_err(|e| Stop::new("native-result-invalid", e.to_string()))?
            .path();
        if p.is_file() {
            std::fs::copy(&p, to.join(p.file_name().unwrap()))
                .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        }
    }
    Ok(())
}

// ── LocalHost: the Apple Silicon Mac running the command ─────────────────────

/// The local kit wrapper. Its first action is the start handshake: it writes
/// its own PID and start time into the allocation, so the lease records an
/// identity the process itself confirmed. If the allocation was abandoned
/// (renamed) before that, the write fails and no work starts. It records the
/// kit exit code next to result.json so a later controller can collect a
/// run it did not start.
const LOCAL_WRAPPER: &str = r#"printf 'pid=%s\nstart=%s\n' "$$" "$(ps -o lstart= -p $$)" > "$AWMAN_KIT_ROOT/started.tmp" && mv "$AWMAN_KIT_ROOT/started.tmp" "$AWMAN_KIT_ROOT/started" || exit 125
"$@"; echo $? > "$AWMAN_KIT_OUT/exit""#;

/// How long the controller waits for the start handshake.
const HANDSHAKE_SECONDS: u64 = 10;

pub struct LocalHost {
    /// Parent of private allocations; canonical `/private/tmp` on macOS.
    pub tmp_parent: PathBuf,
    /// Children started by this process, reaped while polling.
    pub children: std::cell::RefCell<Vec<std::process::Child>>,
}

impl LocalHost {
    pub fn new() -> LocalHost {
        // The shared short-root parent, canonical (`/private/tmp` on macOS) so
        // the recorded allocation root and its socket budget are exact.
        let short = crate::test::temp_root::short_parent();
        LocalHost {
            tmp_parent: short.canonicalize().unwrap_or(short),
            children: Default::default(),
        }
    }

    fn allocation_root(&self, allocation: &str) -> PathBuf {
        self.tmp_parent.join(format!("awr-{}", &allocation[..12]))
    }

    pub fn socket_budget_ok(&self, suffix: usize) -> bool {
        self.allocation_root("000000000000")
            .join("t")
            .to_string_lossy()
            .len()
            + suffix
            <= SUN_PATH_MAX
    }

    fn owns(&self, root: &Path, allocation: &str) -> bool {
        root.starts_with(&self.tmp_parent)
            && std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
            && std::fs::read_to_string(root.join("owner")).is_ok_and(|o| o.trim() == allocation)
    }

    fn reap(&self) {
        for c in self.children.borrow_mut().iter_mut() {
            let _ = c.try_wait();
        }
    }

    /// The wrapper process named by the lease is running (same boot, same
    /// PID and start time).
    fn alive(&self, lease: &Lease) -> bool {
        self.reap();
        lease.boot_id == local_boot_id()
            && process_start(lease.pid).as_deref() == Some(lease.start.as_str())
    }

    /// Give a wrapper that just wrote its exit code a moment to leave, so it
    /// is not mistaken for a leaked process.
    fn settle(&self, lease: &Lease) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.alive(lease) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Stop every process this allocation owns, before its root is removed:
    /// the authenticated wrapper's process group, processes whose private
    /// HOME/TMPDIR lies under the root, and the rest of the wrapper's group
    /// once one of those proves the group is still ours. Unrelated processes
    /// are never signalled. Returns what was still running apart from a live
    /// wrapper.
    fn stop_owned(&self, lease: &Lease) -> Vec<u32> {
        if lease.boot_id != local_boot_id() {
            // A reboot ended every process of that allocation.
            return Vec::new();
        }
        if self.alive(lease) {
            kill_group(lease.pid);
        }
        let members = group_members(lease.pid);
        let mut stopped = crate::test::isolation::cleanup_owned_processes(Path::new(&lease.root));
        if stopped.iter().any(|p| members.contains(p)) {
            kill_group(lease.pid);
            stopped.extend(members);
        }
        stopped.sort_unstable();
        stopped.dedup();
        stopped.retain(|p| *p != lease.pid);
        self.reap();
        stopped
    }

    fn remove_root(&self, root: &str, allocation: &str) {
        let root = Path::new(root);
        if self.owns(root, allocation) {
            let _ = std::fs::remove_dir_all(root);
        }
    }

    fn read_started(root: &Path) -> Option<(u32, String)> {
        read_handshake(&std::fs::read(root.join("started")).ok()?)
    }

    /// Resume after an interruption between recording the intent and the
    /// lease. A run whose handshake authenticates it (alive, or finished with
    /// an exit code) is adopted. Anything else is made unusable first, then
    /// its owned processes are stopped and its root removed. Returns whether
    /// the run was adopted.
    fn adopt_or_clean(
        &self,
        job: &NativeJob,
        world: &super::world::World,
        intent: &Intent,
    ) -> Step<bool> {
        let root = PathBuf::from(&intent.root);
        if !path_present(&root)? {
            let parked = PathBuf::from(format!("{}.abandoned", intent.root));
            if self.owns(&parked, &intent.allocation) {
                crate::test::isolation::cleanup_owned_processes(&root);
                std::fs::rename(&parked, &root).map_err(anyhow::Error::from)?;
            } else if path_present(&parked)? {
                return Err(Stop::new(
                    "mac-host",
                    "unable to verify parked allocation ownership",
                ));
            } else {
                return Ok(false);
            }
        }
        if !self.owns(&root, &intent.allocation) {
            return Err(Stop::new(
                "mac-host",
                format!("{} is not ours; it was left untouched", root.display()),
            ));
        }
        let lease_for =
            |(pid, start)| new_lease(job, world, intent, intent.boot_id.clone(), pid, start);
        if let Some(lease) = Self::read_started(&root).map(lease_for) {
            if self.alive(&lease) || root.join("out/exit").exists() {
                confirm(job, &lease)?;
                return Ok(true);
            }
        }
        // Park the allocation: a wrapper that has not yet completed its
        // handshake can no longer start work under the original path.
        let parked = PathBuf::from(format!("{}.abandoned", intent.root));
        let stale = if std::fs::rename(&root, &parked).is_ok() {
            parked
        } else {
            root.clone()
        };
        match Self::read_started(&stale).map(lease_for) {
            Some(lease) => {
                self.stop_owned(&lease);
            }
            None => {
                crate::test::isolation::cleanup_owned_processes(&root);
            }
        }
        if [
            crate::manifest::release_policy::APPLE_NATIVE,
            crate::manifest::release_policy::DOCKER_NATIVE,
        ]
        .contains(&job.plan.id.as_str())
        {
            // Processes are stopped. Restore the reservation's canonical scratch path
            // for reconciliation; retain the intent and directory on any failure.
            if stale != root {
                std::fs::rename(&stale, &root).map_err(anyhow::Error::from)?;
            }
            cleanup_runtime_allocation(job, &root)?;
            keep_evidence(&root.join("out"), &job.out_dir)?;
            self.remove_root(&intent.root, &intent.allocation);
            if path_present(&root)? {
                return Err(Stop::new(
                    "native-blocked",
                    "local native intent cleanup incomplete",
                ));
            }
            return Ok(false);
        }
        std::fs::remove_dir_all(&stale).map_err(anyhow::Error::from)?;
        Ok(false)
    }

    /// Allocate the root, start the wrapper and complete the handshake.
    fn launch(&self, job: &NativeJob, world: &super::world::World, intent: &Intent) -> Step {
        let root = PathBuf::from(&intent.root);
        std::fs::create_dir(&root).map_err(|e| {
            Stop::new(
                "mac-host",
                format!("cannot allocate {}: {e}", root.display()),
            )
        })?;
        private_dir(&root)?;
        std::fs::write(root.join("owner"), &intent.allocation)
            .map_err(|e| Stop::new("mac-host", e.to_string()))?;
        for d in ["tmp", "out", "home", "fixtures"] {
            private_dir(&root.join(d))?;
        }
        for (d, file) in &job.downloads {
            timed_data(
                job,
                "check.transfer",
                &format!("fixture-copy:{}", d.id),
                serde_json::Map::from_iter([
                    ("sha256".into(), serde_json::json!(d.sha256)),
                    (
                        "bytes".into(),
                        serde_json::json!(std::fs::metadata(file).ok().map(|m| m.len())),
                    ),
                    ("direction".into(), "controller-to-allocation".into()),
                    ("fixture_state".into(), "unknown".into()),
                    (
                        "state_source".into(),
                        "verified-input-copy-current-sample".into(),
                    ),
                ]),
                // Shared rule: digest re-verified, predecessor 0700.
                || inputs::stage_pinned(file, d, &root.join("fixtures")),
            )?;
        }
        let log = std::fs::File::create(job.out_dir.join("kit-run.log"))
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", LOCAL_WRAPPER, "kit-run"])
            .arg(job.kit_dir.join("bin/xtask"))
            .args(["test", "kit-run", "--kit"])
            .arg(&job.kit_dir)
            .arg("--artifact")
            .arg(&job.asset)
            .args(["--artifact-sha256", &job.asset_sha256, "--fixtures"])
            .arg(root.join("fixtures"))
            .arg("--tmproot")
            .arg(root.join("tmp"))
            .arg("--out")
            .arg(root.join("out"))
            .current_dir(root.join("tmp"))
            .env("AWMAN_KIT_ROOT", &root)
            .env("AWMAN_KIT_OUT", root.join("out"))
            .env("HOME", root.join("home"))
            // Keeps every descendant's private roots under the allocation,
            // which is how cleanup recognises them.
            .env("TMPDIR", root.join("tmp"))
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::null())
            .stdout(
                log.try_clone()
                    .map_err(|e| Stop::new("state-corrupt", e.to_string()))?,
            )
            .stderr(log);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd
            .spawn()
            .map_err(|e| Stop::new("kit-invalid", format!("cannot start the kit runner: {e}")))?;
        let pid = child.id();
        self.children.borrow_mut().push(child);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(HANDSHAKE_SECONDS);
        let start = loop {
            match Self::read_started(&root) {
                Some((p, start)) if p == pid => break Some(start),
                Some(_) => break None,
                None if std::time::Instant::now() >= until => break None,
                None => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        };
        let Some(start) = start else {
            // Our own unreaped child: its PID cannot have been reused.
            kill_group(pid);
            crate::test::isolation::cleanup_owned_processes(&root);
            cleanup_runtime_allocation(job, &root)?;
            self.remove_root(&intent.root, &intent.allocation);
            forget(job);
            return Err(Stop::new(
                "native-blocked",
                format!(
                    "the {} kit runner did not confirm its start within {HANDSHAKE_SECONDS} s; see native/{}/kit-run.log",
                    job.plan.id, job.plan.id
                ),
            ));
        };
        confirm(
            job,
            &new_lease(job, world, intent, intent.boot_id.clone(), pid, start),
        )
    }

    /// Stop, remove and forget the leased allocation.
    fn discard(&self, job: &NativeJob, lease: &Lease) -> Step {
        timed(job, "check.cleanup", "local-discard-and-reconcile", || {
            self.stop_owned(lease);
            cleanup_runtime_allocation(job, Path::new(&lease.root))?;
            self.remove_root(&lease.root, &lease.allocation);
            if path_present(Path::new(&lease.root))? {
                return Err(Stop::new(
                    "native-blocked",
                    "local native cleanup could not prove allocation removal",
                ));
            }
            forget(job);
            Ok(())
        })
    }
}

impl Default for LocalHost {
    fn default() -> Self {
        Self::new()
    }
}

fn which(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", tool])
        .status()
        .is_ok_and(|s| s.success())
}

impl NativeHost for LocalHost {
    fn cancel(&self, job: &NativeJob, world: &super::world::World) -> Step {
        if let Some(lease) = read_lease(job, "local")? {
            if !valid_allocation(&lease.allocation)
                || Path::new(&lease.root) != self.allocation_root(&lease.allocation)
            {
                return Err(Stop::new("state-corrupt", "invalid local cleanup lease"));
            }
            return self.discard(job, &lease);
        }
        if intent_path(job).exists() {
            let intent = load_intent(job, "local", String::new(), |a| {
                self.allocation_root(a).to_string_lossy().into()
            })?;
            if self.adopt_or_clean(job, world, &intent)? {
                let lease = read_lease(job, "local")?
                    .ok_or_else(|| Stop::new("state-corrupt", "adopted cleanup has no lease"))?;
                self.discard(job, &lease)?;
            }
            forget(job);
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "this Mac".into()
    }

    fn probe(&self, plan: &NativePlan) -> Step {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err(Stop::new(
                "mac-host",
                format!(
                    "{} runs locally and needs an Apple Silicon Mac; run make release there",
                    plan.id
                ),
            ));
        }
        if plan.id == crate::manifest::release_policy::APPLE_NATIVE {
            let mut command = Command::new("container");
            command.args(["system", "status"]);
            let out =
                super::util::output_bounded(&mut command, None, std::time::Duration::from_secs(20))
                    .map_err(|e| Stop::new("apple-service-unavailable", e.to_string()))?;
            if !out.status.success() {
                return Err(Stop::new(
                    "apple-service-unavailable",
                    "container system status failed",
                ));
            }
            return Ok(());
        }
        let hv = Command::new("sysctl")
            .args(["-n", "kern.hv_support"])
            .output();
        if !hv.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1") {
            return Err(Stop::new(
                "mac-host",
                "Hypervisor.framework is unavailable (kern.hv_support != 1)",
            ));
        }
        for tool in ["git", "codesign", "sandbox-exec", "ps"] {
            if !which(tool) {
                return Err(Stop::new("mac-host", format!("`{tool}` is not on PATH")));
            }
        }
        if !self.socket_budget_ok(DEFAULT_SOCKET_SUFFIX) {
            return Err(Stop::new(
                "mac-host",
                format!(
                    "socket path budget exceeded under {}",
                    self.tmp_parent.display()
                ),
            ));
        }
        let need_mb = 4096u64;
        let df = Command::new("df")
            .args(["-Pk"])
            .arg(&self.tmp_parent)
            .output();
        let free_kb = df
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .nth(1)
                    .map(str::to_string)
            })
            .and_then(|l| {
                l.split_whitespace()
                    .nth(3)
                    .and_then(|v| v.parse::<u64>().ok())
            });
        if free_kb.is_some_and(|kb| kb / 1024 < need_mb) {
            return Err(Stop::new(
                "mac-host",
                format!(
                    "{} has less than {need_mb} MB free for the kit, fixtures and VM state",
                    self.tmp_parent.display()
                ),
            ));
        }
        Ok(())
    }

    fn start(&self, job: &NativeJob, world: &super::world::World) -> Step<Launch> {
        // The local kit, asset and verified fixtures are used in place (only
        // pinned fixtures are copied), so start stays synchronous and short.
        if durable(job).is_some() {
            return Ok(Launch::Started);
        }
        if let Some(lease) = read_lease(job, "local")? {
            if self.alive(&lease) || Path::new(&lease.root).join("out/exit").exists() {
                // Authenticated live work or a finished run: poll adopts it.
                return Ok(Launch::Started);
            }
            // Dead and incomplete: stop and clean only our allocation.
            self.discard(job, &lease)?;
        }
        let intent = load_intent(job, "local", local_boot_id(), |a| {
            self.allocation_root(a).to_string_lossy().into()
        })?;
        if self.adopt_or_clean(job, world, &intent)? {
            return Ok(Launch::Started);
        }
        // The local kit uses verified paths directly. Keep access separate
        // from fixture copies rather than counting the launch envelope twice.
        let trace = telemetry::controller(job);
        let access = trace.operation(
            EventInput::interval("native", "check.transfer", Binding::default())
                .datum("stage", "local-asset-and-kit-direct-access")
                .datum("disposition", "direct-path")
                .datum("bytes", 0_u64),
        );
        let available = job.asset.is_file() && job.kit_dir.join("bin/xtask").is_file();
        access.finish(if available {
            Outcome::Succeeded
        } else {
            Outcome::Unknown
        });
        trace.finish(available);
        self.launch(job, world, &intent)?;
        Ok(Launch::Started)
    }

    fn stage(&self, job: &NativeJob) -> Option<(CheckStage, String)> {
        lease_path(job)
            .exists()
            .then(|| (CheckStage::Running, "running locally".to_string()))
    }

    fn poll(&self, job: &NativeJob, world: &super::world::World) -> Step<Option<(PathBuf, i32)>> {
        self.reap();
        if let Some(leak) = recorded_leak(job) {
            if let Some(lease) = read_lease(job, "local")? {
                self.discard(job, &lease)?;
            }
            return Err(leak);
        }
        if let Some(done) = durable(job) {
            return Ok(Some(done));
        }
        let lease = read_lease(job, "local")?.ok_or_else(|| {
            Stop::new(
                "native-blocked",
                format!("{} has no running check; run make release", job.plan.id),
            )
        })?;
        let root = PathBuf::from(&lease.root);
        let out = root.join("out");
        if out.join("exit").exists() {
            self.settle(&lease);
            let sweep_trace = telemetry::controller(job);
            let sweep = sweep_trace.span("check.cleanup", "local-owned-process-sweep");
            let leaked = self.stop_owned(&lease);
            sweep.finish(if leaked.is_empty() {
                Outcome::Succeeded
            } else {
                Outcome::Failed
            });
            sweep_trace.metadata(serde_json::Map::from_iter([(
                "leaked".into(),
                serde_json::json!(leaked.len()),
            )]));
            sweep_trace.finish(leaked.is_empty());
            if !out.join("result.json").exists() {
                self.discard(job, &lease)?;
                return Err(Stop::new(
                    "native-result-invalid",
                    format!(
                        "{} exited without result.json; see native/{}/kit-run.log",
                        job.plan.id, job.plan.id
                    ),
                ));
            }
            if !leaked.is_empty() {
                record_leak(job, &format!("pids {leaked:?}"))?;
            }
            timed(job, "check.transfer", "local-result-copy", || {
                keep_evidence(&out, &job.out_dir)
            })?;
            if timed_cleanup(job, || cleanup_runtime_allocation(job, &root))? {
                record_leak(job, "owned runtime object survived the kit runner")?;
            }
            // Original raw evidence was retained before reconciliation.
            self.remove_root(&lease.root, &lease.allocation);
            forget(job);
            if let Some(leak) = recorded_leak(job) {
                return Err(leak);
            }
            return Ok(durable(job));
        }
        if !self.alive(&lease) {
            self.discard(job, &lease)?;
            return Err(Stop::new(
                "native-blocked",
                format!("the {} kit runner stopped without a result; make release reruns only this check", job.plan.id),
            ));
        }
        if world.clock.now() > lease.deadline {
            self.discard(job, &lease)?;
            return Err(Stop::new(
                runtime_deadline_code(job),
                format!(
                    "{} exceeded its {} s budget",
                    job.plan.id, job.deadline_seconds
                ),
            ));
        }
        Ok(None)
    }
}

// ── SshHost: the Linux KVM host ──────────────────────────────────────────────

/// One constant remote supervisor. Arguments arrive as positional
/// parameters, already validated; nothing user-controlled is evaluated.
/// Allocation and start are idempotent and queryable by the allocation ID
/// recorded in the intent before the first remote call, so a resumed
/// controller adopts or cleans the same allocation.
const SUPERVISOR: &str = r#"set -eu
cmd=$1; shift
owned() { [ -d "$1" ] && [ ! -L "$1" ] && [ -O "$1" ] && [ -f "$1/owner" ] && [ "$(cat "$1/owner")" = "$2" ] && case $1 in /tmp/awr-*) true;; *) false;; esac; }
boot() { cat /proc/sys/kernel/random/boot_id; }
# Immutable digest-addressed blob cache of this account (WI 0140 §2.6).
blobs() { b="$HOME/.cache/awman-release/blobs"; mkdir -p -m 700 "$b/sha256" "$b/tmp" "$b/users" "$b/locks"; }
hex() { case $1 in *[!0-9a-f]*|'') return 1;; esac; [ ${#1} -eq "$2" ]; }
digest() { sha256sum "$1" | cut -d' ' -f1; }
leader() { sed -n "s/^$2=//p" "$1/started" 2>/dev/null || true; }
# Give a wrapper that just wrote its exit code a moment to leave.
settle() {
  pid=$(leader "$1" pid); i=0
  while [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
}
# Kill this allocation's processes: any whose environment holds a path
# under the root, and members of the kit session started on this boot.
sweep() {
  root=$1; n=0; sid=
  if [ "$(leader "$root" boot)" = "$(boot)" ]; then sid=$(leader "$root" pid); fi
  for d in /proc/[0-9]*; do
    p=${d#/proc/}
    [ "$p" = "$$" ] && continue
    hit=
    if tr '\0' '\n' < "$d/environ" 2>/dev/null | grep -q "^[^=]*=$root/"; then hit=1; fi
    if [ -z "$hit" ] && [ -n "$sid" ] && [ "$(sed 's/.*) //' "$d/stat" 2>/dev/null | cut -d' ' -f4)" = "$sid" ]; then hit=1; fi
    if [ -n "$hit" ] && kill -KILL "$p" 2>/dev/null; then n=$((n+1)); fi
  done
  echo "swept=$n"
}
case $cmd in
docker-probe)
  command -v docker >/dev/null 2>&1 || { echo docker.server=no; exit 0; }
  # Match RuntimeService in test/kit.rs: explicit endpoint, no context/config
  # override. Otherwise admission can probe a different engine than the kit.
  unset DOCKER_CONTEXT DOCKER_CONFIG DOCKER_API_VERSION
  export DOCKER_HOST="${DOCKER_HOST-unix:///var/run/docker.sock}"
  if timeout --kill-after=5 20 docker version --format '{{.Server.Version}}' > /dev/null 2>&1; then echo docker.server=yes; else echo docker.server=no; fi
  ;;
probe)
  echo "arch=$(uname -m)"
  if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then echo kvm=yes; else echo kvm=no; fi
  for t in git setsid tar curl sha256sum ps timeout flock mktemp; do
    if command -v "$t" >/dev/null 2>&1; then echo "tool.$t=yes"; else echo "tool.$t=no"; fi
  done
  echo "seccomp=$(grep -c '^Seccomp:' /proc/self/status 2>/dev/null || echo 0)"
  echo "free_kb=$(df -Pk /tmp | awk 'NR==2 {print $4}')"
  echo "glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
  ;;
query)
  root=$1; owner=$2
  if [ ! -e "$root" ] && [ ! -L "$root" ]; then echo state=absent; exit 0; fi
  owned "$root" "$owner" || { echo state=foreign; exit 0; }
  if [ -f "$root/started" ]; then echo state=started; cat "$root/started"
  elif [ -d "$root/launch" ]; then echo state=launching
  else echo state=allocated; fi
  ;;
alloc)
  root=$1; owner=$2
  case $root in /tmp/awr-*) ;; *) echo "invalid allocation $root" >&2; exit 4;; esac
  if [ -e "$root" ] || [ -L "$root" ]; then
    owned "$root" "$owner" || { echo "allocation $root is not ours" >&2; exit 3; }
  else
    mkdir -m 700 "$root"; printf %s "$owner" > "$root/owner"
  fi
  for d in tmp out home fixtures kit; do [ -d "$root/$d" ] || mkdir -m 700 "$root/$d"; done
  echo "$root"
  ;;
fixture)
  root=$1; id=$2; sha=$3; url=$4; file=$5
  cache="$HOME/.cache/awman-release/fixtures"; mkdir -p -m 700 "$cache"
  hex "$sha" 64 || exit 4
  mkdir -p -m 700 "$cache/locks"
  exec 9>"$cache/locks/$sha"; flock -x -w 900 9
  fixture_state=warm
  if [ ! -f "$cache/$sha" ] || [ "$(sha256sum "$cache/$sha" | cut -d' ' -f1)" != "$sha" ]; then
    if [ ! -f "$cache/$sha" ]; then fixture_state=cold; else fixture_state=unknown; fi
    part=$(mktemp "$cache/$sha.part.XXXXXXXX")
    trap 'rm -f "$part"' EXIT HUP INT TERM
    curl -fsSL --max-time 900 -o "$part" "$url"
    [ "$(digest "$part")" = "$sha" ] || { echo "fixture $id digest mismatch" >&2; exit 3; }
    mv "$part" "$cache/$sha"
    trap - EXIT HUP INT TERM
  fi
  mkdir -p "$root/fixtures/$(dirname "$file")"; cp "$cache/$sha" "$root/fixtures/$file"
  [ "$(digest "$root/fixtures/$file")" = "$sha" ] || { echo "fixture copy digest mismatch" >&2; exit 3; }
  case $file in previous-release/*) chmod 700 "$root/fixtures/$file"; [ -x "$root/fixtures/$file" ] || { echo "predecessor $id is not executable" >&2; exit 3; };; esac
  printf 'fixture_state=%s\nbytes=%s\n' "$fixture_state" "$(wc -c < "$root/fixtures/$file")"
  ;;
blob-query)
  sha=$1; hex "$sha" 64 || exit 4; blobs; exec 9>"$b/locks/$sha"; flock -x -w 120 9; f="$b/sha256/$sha"
  if [ -f "$f" ] && [ ! -L "$f" ]; then
    if [ "$(digest "$f")" = "$sha" ]; then printf 'state=present\nbytes=%s\n' "$(wc -c < "$f")"; exit 0; fi
    # Never used, never silently deleted: quarantined for inspection.
    n=0; while [ -e "$b/tmp/corrupt.$sha.$n" ]; do n=$((n+1)); done
    mv "$f" "$b/tmp/corrupt.$sha.$n"; echo state=corrupt; exit 0
  fi
  echo state=absent
  ;;
blob-receive)
  sha=$1; owner=$2; hex "$sha" 64 || exit 4; hex "$owner" 32 || exit 4; blobs
  exec 9>"$b/locks/$sha"; flock -x -w 120 9
  t="$b/tmp/$owner.$sha"; f="$b/sha256/$sha"
  rm -f "$t"; (umask 077; cat > "$t")
  [ "$(digest "$t")" = "$sha" ] || { rm -f "$t"; echo "blob $sha digest mismatch" >&2; exit 3; }
  chmod 600 "$t"
  if [ -f "$f" ] && [ ! -L "$f" ] && [ "$(digest "$f")" = "$sha" ]; then rm -f "$t"; else mv -f "$t" "$f"; fi
  printf 'bytes=%s\n' "$(wc -c < "$f")"
  ;;
blob-use)
  root=$1; owner=$2; sha=$3; dest=$4; mode=$5
  owned "$root" "$owner"; hex "$sha" 64 || exit 4; blobs
  case $dest in kit.tar|asset) ;; *) exit 4;; esac
  case $mode in 600|700) ;; *) exit 4;; esac
  exec 9>"$b/locks/$sha"; flock -x -w 120 9
  # Marker creation and eviction share this account/digest lock.
  mkdir -p -m 700 "$b/users/$sha"; : > "$b/users/$sha/$owner"
  f="$b/sha256/$sha"; [ -f "$f" ] && [ ! -L "$f" ] || { echo "blob $sha is not cached" >&2; exit 3; }
  touch "$f"; rm -f "$root/$dest.part"
  cp "$f" "$root/$dest.part"; chmod "$mode" "$root/$dest.part"
  [ "$(digest "$root/$dest.part")" = "$sha" ] || { rm -f "$root/$dest.part"; echo "blob $sha copy mismatch" >&2; exit 3; }
  mv -f "$root/$dest.part" "$root/$dest"
  ;;
blob-evict)
  days=$1; case $days in ''|*[!0-9]*) exit 4;; esac; blobs; n=0
  # A marker whose allocation is gone and older than 24 h no longer protects.
  for m in "$b"/users/*/*; do
    [ -f "$m" ] || continue; a=${m##*/}
    if [ -d "/tmp/awr-$(printf %s "$a" | cut -c1-12)" ]; then continue; fi
    if [ -n "$(find "$m" -mmin +1440 2>/dev/null)" ]; then rm -f "$m"; fi
  done
  for f in "$b"/sha256/*; do
    [ -f "$f" ] || continue; s=${f##*/}
    hex "$s" 64 || continue
    exec 9>"$b/locks/$s"; flock -x -n 9 || continue
    if [ -n "$(ls -A "$b/users/$s" 2>/dev/null)" ]; then continue; fi
    if [ -n "$(find "$f" -mtime +"$days" 2>/dev/null)" ]; then rm -f "$f"; rmdir "$b/users/$s" 2>/dev/null || true; n=$((n+1)); fi
  done
  echo "evicted=$n"
  ;;
start)
  root=$1; sha=$2; owner=$3
  owned "$root" "$owner"
  # Started at most once per allocation; a repeated start reports the
  # identity recorded by the first.
  if mkdir "$root/launch" 2>/dev/null; then
    tar -xf "$root/kit.tar" -C "$root/kit" --no-same-owner --no-overwrite-dir
    chmod 700 "$root/asset"
    cd "$root/tmp"
    # The wrapper records its own identity while it is certainly alive: a
    # fast kit can exit, and be reaped, before the supervisor could ps it.
    HOME="$root/home" TMPDIR="$root/tmp" AWMAN_KIT_ROOT="$root" AWMAN_KIT_OUT="$root/out" setsid nohup sh -c 'printf "pid=%s\nstart=%s\n" "$$" "$(ps -o lstart= -p $$)" > "$AWMAN_KIT_ROOT/ident.tmp" && mv "$AWMAN_KIT_ROOT/ident.tmp" "$AWMAN_KIT_ROOT/ident" || exit 125
"$@"; echo $? > "$AWMAN_KIT_OUT/exit"' kit-run \
      "$root/kit/bin/xtask" test kit-run --kit "$root/kit" \
      --artifact "$root/asset" --artifact-sha256 "$sha" --fixtures "$root/fixtures" \
      --tmproot "$root/tmp" --out "$root/out" > "$root/out/kit-run.log" 2>&1 < /dev/null &
    # Bounded like the controller's HANDSHAKE_SECONDS (10 s).
    i=0; while [ ! -f "$root/ident" ] && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i+1)); done
    [ -f "$root/ident" ] || { echo "the kit runner in $root did not confirm its start" >&2; exit 5; }
    { sed -n 's/^pid=/pid=/p' "$root/ident"; printf 'boot=%s\n' "$(boot)"; sed -n 's/^start=/start=/p' "$root/ident"; } > "$root/started.tmp"
    mv "$root/started.tmp" "$root/started"
  fi
  [ -f "$root/started" ] || { echo "the start of $root was interrupted" >&2; exit 5; }
  cat "$root/started"
  ;;
status)
  root=$1; owner=$2; pid=$3; start=$4; bootid=$5
  owned "$root" "$owner" || { echo state=foreign; exit 0; }
  if [ -f "$root/out/exit" ] && [ -f "$root/out/result.json" ]; then printf 'state=done\nfinished_at=%s\n' "$(stat -c %Y "$root/out/exit" 2>/dev/null || true)"; exit 0; fi
  if [ "$(boot)" = "$bootid" ] && [ "$(ps -o lstart= -p "$pid" 2>/dev/null)" = "$start" ]; then echo state=running; else echo state=dead; fi
  ;;
sweep)
  root=$1; owner=$2
  owned "$root" "$owner"
  settle "$root"; sweep "$root"
  ;;
collect)
  root=$1; owner=$2
  owned "$root" "$owner"
  tar -cf - -C "$root/out" .
  ;;
kill)
  root=$1; owner=$2; pid=$3; start=$4; bootid=$5
  owned "$root" "$owner"
  if [ "$(boot)" = "$bootid" ] && [ "$(ps -o lstart= -p "$pid" 2>/dev/null)" = "$start" ]; then kill -KILL -- "-$pid" 2>/dev/null || true; fi
  ;;
cleanup)
  root=$1; owner=$2
  # This run's blob-use markers and upload temps; shared blobs stay cached.
  if hex "$owner" 32; then
    b="$HOME/.cache/awman-release/blobs"
    rm -f "$b"/users/*/"$owner" "$b/tmp/$owner".* 2>/dev/null || true
  fi
  owned "$root" "$owner" || { echo swept=0; exit 0; }
  sweep "$root"
  if [ -f "$root/out/runtime-owned.json" ]; then
    timeout --kill-after=5 120 "$root/kit/bin/xtask" test kit-reconcile --kit "$root/kit" --out "$root/out" --tmproot "$root/tmp"
  fi
  rm -rf -- "$root"
  ;;
esac
"#;

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Wall-clock deadline for each supervisor command (design 7.9). The SSH
/// connect and keepalive options only detect a dead connection; a live host
/// whose command stalls is stopped at this deadline.
pub fn ssh_deadline(op: &str) -> std::time::Duration {
    std::time::Duration::from_secs(match op {
        // curl on the host is bounded at 900 s.
        "fixture" => 960,
        // One kit or asset upload.
        "blob-receive" => staging::STAGE_SECONDS,
        // Kit extraction; result bundle download.
        "start" | "collect" => 300,
        "cleanup" => 180,
        // Hashing and copying a cached blob of up to a few hundred MB.
        "blob-query" | "blob-use" => 180,
        _ => 60,
    })
}

/// The SSH transport to one destination. Cloned into the check's worker,
/// which runs every remote command of a check off the controller thread.
#[derive(Clone)]
pub struct SshLink {
    pub destination: String,
    pub control_dir: PathBuf,
    pub program: PathBuf,
}

impl SshLink {
    fn command(&self, args: &[&str], bulk: bool) -> Step<Command> {
        let control = self.control_dir.join("cm");
        if control.to_string_lossy().len() > SUN_PATH_MAX {
            return Err(Stop::new(
                "linux-host-prerequisite",
                "SSH control socket path is too long",
            ));
        }
        // Mark the supervisor before it extracts or launches anything. On a
        // lost pre-handshake response, cleanup must own this process and tar,
        // not only the eventual kit runner's session.
        let owner_env = if args.first() == Some(&"start") {
            vec![
                "env".to_owned(),
                format!("AWMAN_RELEASE_LAUNCH_ROOT={}/", args[1]),
            ]
        } else {
            Vec::new()
        };
        let remote = owner_env
            .into_iter()
            .chain(std::iter::once("sh".to_string()))
            .chain(["-c".to_string(), SUPERVISOR.to_string(), "sup".to_string()])
            .chain(args.iter().map(|a| a.to_string()))
            .map(|a| shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ");
        let mut c = Command::new(&self.program);
        c.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ServerAliveInterval=15",
        ])
        .args([
            "-o",
            "ServerAliveCountMax=4",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ClearAllForwardings=yes",
        ]);
        if bulk {
            // A dedicated, compressed connection for one upload, so short
            // commands on the shared control connection are never queued
            // behind it. Compression is the transport's only: the stored
            // blob and its digest are the attested bytes.
            c.args([
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "Compression=yes",
            ]);
        } else {
            c.args(["-o", "ControlMaster=auto", "-o", "ControlPersist=120", "-o"])
                .arg(format!("ControlPath={}", control.display()));
        }
        c.arg(&self.destination).arg("--").arg(remote);
        Ok(c)
    }

    fn run(
        &self,
        args: &[&str],
        stdin: Option<&Path>,
        deadline: std::time::Duration,
        cancel: Option<&staging::Cancel>,
        bulk: bool,
    ) -> Step<Vec<u8>> {
        let op = args[0];
        let mut c = self.command(args, bulk)?;
        let out = match staging::run_bounded(&mut c, stdin, deadline, cancel) {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return Err(Stop::new(
                    "linux-host-unreachable",
                    format!(
                    "ssh {} {op} gave no result within its {} s deadline; the command was stopped",
                    self.destination,
                    deadline.as_secs()
                ),
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                return Err(Stop::new(
                    "interrupted",
                    format!(
                        "ssh {} {op} was stopped by the interrupt; the allocation is kept for reconciliation",
                        self.destination
                    ),
                ))
            }
            Err(e) if stdin.is_some() && e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Stop::new("state-corrupt", format!("{op} input: {e}")))
            }
            Err(e) => return Err(Stop::new("tool-missing", format!("ssh: {e}"))),
        };
        if out.status.code() == Some(255) {
            return Err(Stop::new(
                "linux-host-unreachable",
                format!(
                    "ssh {} {op} failed (8 s connect timeout): {}",
                    self.destination,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        if !out.status.success() {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!(
                    "{op} on {}: {}",
                    self.destination,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        Ok(out.stdout)
    }

    fn ssh_within(
        &self,
        args: &[&str],
        stdin: Option<&Path>,
        deadline: std::time::Duration,
        cancel: Option<&staging::Cancel>,
    ) -> Step<Vec<u8>> {
        self.run(args, stdin, deadline, cancel, false)
    }

    /// Stream `local` as the command's stdin over a dedicated connection.
    fn upload(
        &self,
        args: &[&str],
        local: &Path,
        deadline: std::time::Duration,
        cancel: &staging::Cancel,
    ) -> Step<Vec<u8>> {
        self.run(args, Some(local), deadline, Some(cancel), true)
    }

    fn cleanup(&self, root: &str, allocation: &str, cancel: Option<&staging::Cancel>) -> Step {
        let out = self
            .ssh_within(
                &["cleanup", root, allocation],
                None,
                ssh_deadline("cleanup"),
                cancel,
            )
            .map_err(|e| {
                if e.code == "linux-host-prerequisite" {
                    Stop::new(
                        "native-result-invalid",
                        format!("owned runtime cleanup failed: {}", e.message),
                    )
                } else {
                    e
                }
            })?;
        if kv(&out).get("leaked").is_some_and(|v| v != "0") {
            return Err(Stop::new(
                "native-result-invalid",
                "owned runtime object survived the kit runner",
            ));
        }
        Ok(())
    }
}

/// The Linux KVM/Docker host over SSH. All remote work of a started check
/// runs in its owned [`staging::CheckWorker`]; the methods the collector
/// calls only read the worker's published state or local files.
pub struct SshHost {
    pub destination: String,
    /// Private local directory for the SSH control socket.
    pub control_dir: PathBuf,
    /// The SSH client (`ssh`); tests substitute a local stand-in.
    pub program: PathBuf,
    /// Upload bound shared by every SSH check of this controller.
    pub pool: std::sync::Arc<staging::TransferPool>,
    worker: std::sync::Mutex<Option<staging::CheckWorker>>,
}

impl SshHost {
    pub fn new(
        destination: String,
        control_dir: PathBuf,
        program: PathBuf,
        pool: std::sync::Arc<staging::TransferPool>,
    ) -> SshHost {
        SshHost {
            destination,
            control_dir,
            program,
            pool,
            worker: Default::default(),
        }
    }

    fn link(&self) -> SshLink {
        SshLink {
            destination: self.destination.clone(),
            control_dir: self.control_dir.clone(),
            program: self.program.clone(),
        }
    }

    /// Synchronous remote command: probes and explicit cancellation only,
    /// never on the collector's path of a running check.
    fn ssh(&self, args: &[&str], stdin: Option<&Path>) -> Step<Vec<u8>> {
        self.ssh_within(args, stdin, ssh_deadline(args[0]))
    }

    fn ssh_within(
        &self,
        args: &[&str],
        stdin: Option<&Path>,
        deadline: std::time::Duration,
    ) -> Step<Vec<u8>> {
        self.link().ssh_within(args, stdin, deadline, None)
    }

    fn remote_root(allocation: &str) -> String {
        format!("/tmp/awr-{}", &allocation[..12])
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<staging::CheckWorker>> {
        self.worker.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn(&self, job: &NativeJob, world: &super::world::World, mode: staging::Mode) {
        *self.slot() = Some(staging::CheckWorker::spawn(
            self.link(),
            job.clone(),
            mode,
            self.pool.clone(),
            world.interrupted.clone(),
        ));
    }

    /// Turn the worker's authenticated start handshake into the lease (with
    /// the controller's clock) and hand it back to the worker.
    fn adopt(
        &self,
        job: &NativeJob,
        world: &super::world::World,
        worker: &staging::CheckWorker,
        facts: &[u8],
    ) -> Step {
        let intent = match &worker.intent {
            Some(i) => i.clone(),
            None => return Err(Stop::new("state-corrupt", "started worker has no intent")),
        };
        let boot = kv(facts).get("boot").cloned().unwrap_or_default();
        let (pid, start) = read_handshake(facts)
            .ok_or_else(|| Stop::new("state-corrupt", "unauthenticated start handshake"))?;
        let lease = new_lease(job, world, &intent, boot, pid, start);
        confirm(job, &lease)?;
        worker.hand_lease(lease);
        Ok(())
    }

    /// Stop, remove and forget the leased allocation (synchronous: used only
    /// by explicit cancellation, never by the collector).
    fn discard(&self, job: &NativeJob, lease: &Lease) -> Step {
        timed(job, "check.cleanup", "remote-supervisor-reconcile", || {
            self.link().cleanup(&lease.root, &lease.allocation, None)
        })?;
        forget(job);
        Ok(())
    }
}

impl NativeHost for SshHost {
    fn cancel(&self, job: &NativeJob, _world: &super::world::World) -> Step {
        // Stop the owned worker first, so no transfer races the cleanup.
        if let Some(mut w) = self.slot().take() {
            w.cancel_and_join(std::time::Duration::from_secs(staging::JOIN_SECONDS));
        }
        if let Some(lease) = read_lease(job, &self.destination)? {
            if !valid_allocation(&lease.allocation)
                || lease.root != Self::remote_root(&lease.allocation)
            {
                return Err(Stop::new("state-corrupt", "invalid remote cleanup lease"));
            }
            return self.discard(job, &lease);
        }
        if intent_path(job).exists() {
            let intent = load_intent(job, &self.destination, String::new(), Self::remote_root)?;
            self.link()
                .cleanup(&intent.root, &intent.allocation, None)?;
            forget(job);
        }
        Ok(())
    }
    fn describe(&self) -> String {
        self.destination.clone()
    }

    fn probe(&self, plan: &NativePlan) -> Step {
        let facts = kv(&self.ssh(&["probe"], None)?);
        let get = |k: &str| facts.get(k).map(String::as_str).unwrap_or("");
        let want_arch = if plan.triple.starts_with("x86_64") {
            "x86_64"
        } else {
            "aarch64"
        };
        if get("arch") != want_arch {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!(
                    "{} is {}, {} needs {want_arch}",
                    self.destination,
                    get("arch"),
                    plan.id
                ),
            ));
        }
        let docker = plan.id == crate::manifest::release_policy::DOCKER_NATIVE;
        if docker {
            let facts = kv(&self.ssh(&["docker-probe"], None)?);
            if facts.get("docker.server").map(String::as_str) != Some("yes") {
                return Err(Stop::new(
                    "docker-daemon-unavailable",
                    format!("Docker server is unavailable on {}", self.destination),
                ));
            }
        }
        if !docker && get("kvm") != "yes" {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!(
                    "/dev/kvm is not usable by this login on {}",
                    self.destination
                ),
            ));
        }
        for t in [
            "git",
            "setsid",
            "tar",
            "curl",
            "sha256sum",
            "ps",
            "timeout",
            "flock",
            "mktemp",
        ] {
            if get(&format!("tool.{t}")) != "yes" {
                return Err(Stop::new(
                    "linux-host-prerequisite",
                    format!("`{t}` is missing on {}", self.destination),
                ));
            }
        }
        if !docker && get("seccomp") == "0" {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!(
                    "seccomp is unavailable on {}; offline denial cannot be enforced",
                    self.destination
                ),
            ));
        }
        let free_mb = get("free_kb").parse::<u64>().unwrap_or(0) / 1024;
        if free_mb < 4096 {
            return Err(Stop::new(
                "linux-host-prerequisite",
                format!(
                    "/tmp on {} has {free_mb} MB free; the kit, fixtures and VM state need 4096 MB",
                    self.destination
                ),
            ));
        }
        Ok(())
    }

    fn start(&self, job: &NativeJob, world: &super::world::World) -> Step<Launch> {
        if durable(job).is_some() {
            return Ok(Launch::Started);
        }
        let mut slot = self.slot();
        if let Some(w) = slot.as_mut() {
            if let Some(facts) = w.take_started() {
                self.adopt(job, world, w, &facts)?;
                return Ok(Launch::Started);
            }
            if w.has_lease() {
                return Ok(Launch::Started);
            }
            if let Some(end) = w.take_finished() {
                *slot = None;
                // Staging ended without a start: report its stop.
                return end.map(|_| Launch::Started);
            }
            let (stage, detail) = w.stage();
            return Ok(Launch::Pending(stage, detail));
        }
        drop(slot);
        if read_lease(job, &self.destination)?.is_some() {
            // A lease means live or finished remote work; poll adopts it.
            return Ok(Launch::Started);
        }
        // The intent is durable before the worker makes its first remote
        // call, so every allocation can be found again by its ID.
        let intent = load_intent(job, &self.destination, String::new(), Self::remote_root)?;
        self.spawn(job, world, staging::Mode::Stage(intent));
        Ok(Launch::Pending(CheckStage::Queued, "queued".into()))
    }

    fn poll(&self, job: &NativeJob, world: &super::world::World) -> Step<Option<(PathBuf, i32)>> {
        let mut slot = self.slot();
        if let Some(w) = slot.as_mut() {
            if let Some(end) = w.take_finished() {
                *slot = None;
                return end;
            }
            if let Some(facts) = w.take_started() {
                self.adopt(job, world, w, &facts)?;
            }
            if w.has_lease() {
                let deadline = read_lease(job, &self.destination)?.map(|l| l.deadline);
                w.tick(deadline.is_some_and(|d| world.clock.now() > d));
            }
            return Ok(None);
        }
        drop(slot);
        if let Some(leak) = recorded_leak(job) {
            if let Some(lease) = read_lease(job, &self.destination)? {
                self.spawn(job, world, staging::Mode::Discard(lease, leak));
                return Ok(None);
            }
            return Err(leak);
        }
        if let Some(done) = durable(job) {
            return Ok(Some(done));
        }
        let lease = read_lease(job, &self.destination)?.ok_or_else(|| {
            Stop::new(
                "native-blocked",
                format!("{} has no running check; run make release", job.plan.id),
            )
        })?;
        let passed = world.clock.now() > lease.deadline;
        self.spawn(job, world, staging::Mode::Monitor(lease));
        if let Some(w) = self.slot().as_ref() {
            w.tick(passed);
        }
        Ok(None)
    }

    fn stage(&self, _job: &NativeJob) -> Option<(CheckStage, String)> {
        self.slot().as_ref().map(|w| w.stage())
    }

    fn blobs(&self, _job: &NativeJob) -> Vec<BlobUse> {
        self.slot().as_ref().map(|w| w.blobs()).unwrap_or_default()
    }

    fn drain(&self, within: std::time::Duration) -> bool {
        let mut slot = self.slot();
        let stopped = slot.as_mut().is_none_or(|w| w.cancel_and_join(within));
        if stopped {
            // Its intent or lease stays on disk; a later start reconciles it.
            *slot = None;
        }
        stopped
    }
}

/// Download pinned inputs into the private content-addressed cache and
/// return verified local copies (local host only; the SSH host fetches its
/// own by public URL and digest, so no file or credential is relayed).
/// Every pinned fixture already carries its verified-size marker, so
/// `fetch_downloads` will neither fetch nor rehash anything.
pub fn downloads_cached(cache: &Path, plan: &NativePlan) -> bool {
    plan.downloads().iter().all(|d| {
        let size = std::fs::metadata(cache.join(&d.sha256))
            .map(|m| m.len())
            .ok();
        size.is_some_and(|s| {
            std::fs::read_to_string(cache.join(format!("{}.verified", d.sha256)))
                .is_ok_and(|m| m.trim() == s.to_string())
        })
    })
}

pub fn fetch_downloads(
    forge: &dyn super::forge::Forge,
    cache: &Path,
    plan: &NativePlan,
) -> Step<Vec<(Download, PathBuf)>> {
    // The cache owns its directory: a fresh state root (release-doctor's
    // scratch, a first attempt) has none yet, and it must be private.
    private_dir(cache).map_err(|e| {
        Stop::new(
            "state-corrupt",
            format!("download cache {}: {e:#}", cache.display()),
        )
    })?;
    let mut out = Vec::new();
    for d in plan.downloads() {
        if !is_sha256(&d.sha256) || !d.url.starts_with("https://") {
            return Err(Stop::new(
                "pin-pending",
                format!("{} has no published pin", d.id),
            ));
        }
        let file = cache.join(&d.sha256);
        // A verified marker (size recorded at verification) avoids rehashing
        // large fixtures on every poll; any size change forces a rehash.
        let marker = cache.join(format!("{}.verified", d.sha256));
        let size = std::fs::metadata(&file).map(|m| m.len()).ok();
        let marked = size.is_some_and(|s| {
            std::fs::read_to_string(&marker).is_ok_and(|m| m.trim() == s.to_string())
        });
        let cached = file.exists() && sha256_file(&file).ok().as_deref() == Some(d.sha256.as_str());
        if !(marked || cached) {
            let part = cache.join(format!("{}.part", d.sha256));
            forge
                .download_public(&d.url, &part)
                .map_err(|e| Stop::new("pin-unreachable", format!("{}: {}", d.id, e.message)))?;
            if sha256_file(&part)? != d.sha256 {
                let _ = std::fs::remove_file(&part);
                return Err(Stop::new(
                    "pin-unreachable",
                    format!("{} downloaded bytes differ from the pin", d.id),
                ));
            }
            std::fs::rename(&part, &file).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        }
        if !marked {
            let len = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
            std::fs::write(&marker, len.to_string())
                .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        }
        out.push((d, file));
    }
    Ok(out)
}

/// Production host factory. The SSH control socket lives in a private,
/// short temporary directory owned by this process (removed on exit).
pub struct RealHosts {
    pub control: tempfile::TempDir,
    /// One upload bound for every SSH check of this controller process.
    pub transfers: std::sync::Arc<staging::TransferPool>,
}

impl RealHosts {
    pub fn new() -> anyhow::Result<RealHosts> {
        Ok(RealHosts {
            control: tempfile::Builder::new().prefix("awr-").tempdir_in("/tmp")?,
            transfers: staging::TransferPool::new(staging::MAX_TRANSFERS),
        })
    }
}

impl super::world::Hosts for RealHosts {
    fn host(&self, plan: &NativePlan, linux_host: Option<&str>) -> Step<Box<dyn NativeHost>> {
        match plan.host.as_str() {
            "local" => Ok(Box::new(LocalHost::new())),
            _ => {
                let destination = linux_host.ok_or_else(|| {
                    Stop::new(
                        "linux-host-missing",
                        format!(
                            "{} needs a Linux KVM host and no LINUX_HOST is set",
                            plan.id
                        ),
                    )
                })?;
                Ok(Box::new(SshHost::new(
                    destination.into(),
                    self.control.path().to_path_buf(),
                    PathBuf::from("ssh"),
                    self.transfers.clone(),
                )))
            }
        }
    }
}

/// Whether anything, including a dangling symlink, occupies `path`. Ownership
/// and removal proofs must not follow links: a dangling link at an allocation
/// root is an unverified object, never an absent allocation.
fn path_present(path: &Path) -> Step<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow::Error::from(e).into()),
    }
}

fn cleanup_runtime_allocation(job: &NativeJob, root: &Path) -> Step<bool> {
    if [
        crate::manifest::release_policy::APPLE_NATIVE,
        crate::manifest::release_policy::DOCKER_NATIVE,
    ]
    .contains(&job.plan.id.as_str())
        && root.join("out/runtime-owned.json").exists()
    {
        // Execute only the kit whose complete digest inventory was attested.
        check_kit(&job.kit_dir, &job.plan, &job.commit)?;
        let mut c = Command::new(job.kit_dir.join("bin/xtask"));
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c.args(["test", "kit-reconcile", "--kit"])
            .arg(&job.kit_dir)
            .arg("--out")
            .arg(root.join("out"))
            .arg("--tmproot")
            .arg(root.join("tmp"));
        let output = super::util::output_bounded(&mut c, None, std::time::Duration::from_secs(120))
            .map_err(|e| {
                Stop::new(
                    "native-result-invalid",
                    format!("owned runtime cleanup: {e}"),
                )
            })?;
        if !output.status.success() {
            return Err(Stop::new(
                "native-result-invalid",
                "owned runtime object could not be removed",
            ));
        }
        let count = kv(&output.stdout)
            .get("leaked")
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| Stop::new("native-result-invalid", "missing owned cleanup receipt"))?;
        return Ok(count > 0);
    }
    Ok(false)
}

fn runtime_deadline_code(job: &NativeJob) -> &'static str {
    if [
        crate::manifest::release_policy::APPLE_NATIVE,
        crate::manifest::release_policy::DOCKER_NATIVE,
    ]
    .contains(&job.plan.id.as_str())
    {
        "native-failed"
    } else {
        "timeout"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_with(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, body) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_size(body.len() as u64);
            h.set_mode(0o755);
            if *kind == tar::EntryType::Symlink {
                h.set_link_name("/etc/passwd").unwrap();
            }
            // Bypass the builder's own path checks to model a hostile archive.
            let bytes = name.as_bytes();
            h.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
            h.set_cksum();
            b.append(&h, *body).unwrap();
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn kit_extraction_refuses_traversal_links_and_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let bad_cases: Vec<Vec<u8>> = vec![
            tar_with(&[("../escape", tar::EntryType::Regular, b"x")]),
            tar_with(&[("/abs", tar::EntryType::Regular, b"x")]),
            tar_with(&[("link", tar::EntryType::Symlink, b"")]),
            tar_with(&[("dev", tar::EntryType::Char, b"")]),
            tar_with(&[
                ("a", tar::EntryType::Regular, b"x"),
                ("a", tar::EntryType::Regular, b"y"),
            ]),
        ];
        for (i, bytes) in bad_cases.iter().enumerate() {
            let p = tmp.path().join(format!("k{i}.tar"));
            std::fs::write(&p, bytes).unwrap();
            let err = safe_extract(&p, &tmp.path().join(format!("out{i}"))).unwrap_err();
            assert_eq!(err.code, "kit-invalid", "{i}: {err}");
        }
        assert!(!tmp.path().join("escape").exists());
        let good = tmp.path().join("good.tar");
        std::fs::write(
            &good,
            tar_with(&[
                ("bin/xtask", tar::EntryType::Regular, b"#!"),
                (
                    "payload/target/debug/deps/artifact-123",
                    tar::EntryType::Regular,
                    b"test",
                ),
                (
                    "payload/target/debug/awman-fake-cli",
                    tar::EntryType::Regular,
                    b"fake",
                ),
                ("workspace/untrusted", tar::EntryType::Regular, b"no exec"),
                ("kit.json", tar::EntryType::Regular, b"{}"),
            ]),
        )
        .unwrap();
        let out = tmp.path().join("good");
        safe_extract(&good, &out).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(out.join("bin/xtask"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(out.join("kit.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            for (name, mode) in [
                ("payload/target/debug/deps/artifact-123", 0o700),
                ("payload/target/debug/awman-fake-cli", 0o700),
                ("workspace/untrusted", 0o600),
            ] {
                assert_eq!(
                    std::fs::metadata(out.join(name))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    mode
                );
            }
        }
    }

    #[test]
    fn remote_arguments_are_single_quoted_and_the_socket_root_fits() {
        assert_eq!(shell_quote("a'b; rm -rf /"), "'a'\\''b; rm -rf /'");
        let mac = LocalHost {
            tmp_parent: PathBuf::from("/private/tmp"),
            children: Default::default(),
        };
        assert!(mac.socket_budget_ok(DEFAULT_SOCKET_SUFFIX));
        let long = LocalHost {
            tmp_parent: PathBuf::from(format!("/private/var/folders/{}", "x".repeat(60))),
            children: Default::default(),
        };
        assert!(!long.socket_budget_ok(DEFAULT_SOCKET_SUFFIX));
    }

    // ── fixtures for the host adapters ───────────────────────────────────────

    use crate::release::forge_dir;
    use crate::release::world::World;
    use std::time::Duration;

    fn contract_plan() -> serde_json::Value {
        serde_json::from_slice(include_bytes!(
            "../../tests/release_contract/fixtures/release-plan.json"
        ))
        .unwrap()
    }

    /// A seeded fault world (virtual clock, public pinned inputs).
    fn seeded(dir: &Path) -> (World, super::super::plan::Plan) {
        let store = forge_dir::seed(dir, "v0.15.0", contract_plan());
        let plan = serde_json::from_value(store.plans["default"].clone()).unwrap();
        (forge_dir::world(dir, Default::default()), plan)
    }

    /// A job whose kit `bin/xtask` is a shell stand-in: `pass` writes a
    /// result, `hang` runs until killed, `leak` passes but leaves an owned
    /// child behind. Each start appends to `<root>/starts`.
    fn job(tmp: &Path, plan: &super::super::plan::Plan, host: &str, mode: &str) -> NativeJob {
        let mut native = plan.native.iter().find(|n| n.host == host).unwrap().clone();
        native.fixtures.clear();
        native.previous_release = None;
        let kit = tmp.join("kit");
        std::fs::create_dir_all(kit.join("bin")).unwrap();
        std::fs::write(
            kit.join("bin/xtask"),
            r#"#!/bin/sh
echo started >> "$AWMAN_KIT_OUT/../starts"
case "$(cat "$0.mode")" in
hang) exec sleep 300 ;;
leak) sleep 300 & echo $! > "$AWMAN_KIT_OUT/leaked" ;;
esac
printf '{}' > "$AWMAN_KIT_OUT/result.json"
"#,
        )
        .unwrap();
        std::fs::write(kit.join("bin/xtask.mode"), mode).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                kit.join("bin/xtask"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let kit_tar = tmp.join("kit.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&kit_tar).unwrap());
        b.append_dir_all(".", &kit).unwrap();
        b.finish().unwrap();
        std::fs::write(tmp.join("asset"), "asset").unwrap();
        let out_dir = tmp.join("state");
        private_dir(&out_dir).unwrap();
        NativeJob {
            plan: native,
            commit: "R".into(),
            tree: "T".into(),
            asset: tmp.join("asset"),
            asset_sha256: sha256_file(&tmp.join("asset")).unwrap(),
            kit_tar_sha256: sha256_file(&kit_tar).unwrap(),
            kit_tar,
            kit_sha256: "b".repeat(64),
            manifest_sha256: "c".repeat(64),
            plan_sha256: "d".repeat(64),
            policy_sha256: "e".repeat(64),
            kit_dir: kit,
            downloads: vec![],
            out_dir,
            deadline_seconds: 600,
        }
    }

    /// A live, non-zombie process.
    fn running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| !rest.starts_with('Z')))
            .unwrap_or(false)
    }

    fn poll_until_finished(
        host: &dyn NativeHost,
        job: &NativeJob,
        w: &World,
    ) -> Step<Option<(PathBuf, i32)>> {
        awman_test_support::wait::wait_for(
            "the native run to finish",
            Duration::from_secs(30),
            || match host.poll(job, w) {
                Ok(None) => None,
                other => Some(other),
            },
        )
    }

    #[test]
    fn a_fresh_download_cache_is_created_private_before_downloading() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let native = plan.native.iter().find(|n| n.host == "local").unwrap();
        // release-doctor passes `<fresh scratch>/fixtures`, which does not exist.
        let cache = tmp.path().join("scratch/fixtures");
        let got = fetch_downloads(w.forge.as_ref(), &cache, native).unwrap();
        assert_eq!(got.len(), native.downloads().len());
        for (d, file) in &got {
            assert_eq!(sha256_file(file).unwrap(), d.sha256);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_remote_command_is_stopped_at_its_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = tmp.path().join("ssh");
        // A connected host whose command never finishes.
        std::fs::write(&ssh, "#!/bin/sh\nexec sleep 300\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = ssh_host(tmp.path(), ssh, &staging::TransferPool::new(1));
        let began = std::time::Instant::now();
        let err = host
            .ssh_within(&["status"], None, Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(err.code, "linux-host-unreachable");
        assert!(err.message.contains("deadline"), "{err}");
        assert!(began.elapsed() < Duration::from_secs(20));
        for op in [
            "probe",
            "query",
            "alloc",
            "fixture",
            "blob-query",
            "blob-receive",
            "blob-use",
            "blob-evict",
            "start",
            "status",
            "sweep",
            "collect",
            "kill",
            "cleanup",
        ] {
            assert!(ssh_deadline(op) <= Duration::from_secs(1800), "{op}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn docker_admission_probes_the_endpoint_the_native_kit_will_use() {
        use awman_test_support::{TestCase, TestSandbox};
        use std::os::unix::fs::PermissionsExt;

        let mut s = TestSandbox::for_test(TestCase::component(
            "release::native::tests::docker_admission_probes_the_endpoint_the_native_kit_will_use",
        ));
        let docker = s.bin().join("docker");
        std::fs::write(
            &docker,
            r#"#!/bin/sh
[ "$1" = version ] || exit 64
[ -z "${DOCKER_CONTEXT+x}" ] || exit 65
[ -z "${DOCKER_CONFIG+x}" ] || exit 66
[ -z "${DOCKER_API_VERSION+x}" ] || exit 67
[ "$DOCKER_HOST" = "$EXPECTED_ENGINE" ] || exit 68
echo 29.0.0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
        s.register_exe("docker", &docker);
        for endpoint in [None, Some("unix:///tmp/release docker.sock")] {
            let mut command = s
                .command("sh")
                .args(["-c", SUPERVISOR, "sup", "docker-probe"])
                .env("DOCKER_CONTEXT", "unrelated-context")
                .env("DOCKER_CONFIG", s.work().join("unrelated-config"))
                .env("DOCKER_API_VERSION", "1.24")
                .env(
                    "EXPECTED_ENGINE",
                    endpoint.unwrap_or("unix:///var/run/docker.sock"),
                )
                .env_remove("DOCKER_HOST")
                .deadline(Duration::from_secs(5));
            if let Some(endpoint) = endpoint {
                command = command.env("DOCKER_HOST", endpoint);
            }
            let result = command.run();
            result.assert_success();
            assert_eq!(result.stdout_text().trim(), "docker.server=yes");
        }
    }

    /// A local stand-in for `ssh` that runs the supervisor with a private
    /// HOME (so the blob cache lives under `tmp`). Each `blob-receive` is
    /// logged to `<tmp>/receives`. While `<tmp>/lose-start` exists the start
    /// response is dropped; `<tmp>/lose-receive` drops one upload response
    /// after the host stored the blob; `<tmp>/stall-receive` stalls uploads.
    #[cfg(target_os = "linux")]
    fn fake_ssh(tmp: &Path) -> PathBuf {
        let ssh = tmp.join("ssh");
        let fake = tmp.display().to_string();
        std::fs::write(
            &ssh,
            format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done; shift
case "$1" in *"'sup' 'blob-receive'"*)
  echo "$1" | sed -n "s/.*'blob-receive' '\([0-9a-f]*\)'.*/\1/p" >> '{fake}/receives'
  if [ -e '{fake}/stall-receive' ]; then exec sleep 300; fi
  if [ -e '{fake}/lose-receive' ]; then rm -f '{fake}/lose-receive'; HOME='{fake}' sh -c "$1" >/dev/null; exit 255; fi
  ;;
esac
if [ -e '{fake}/lose-start' ]; then
  case "$1" in *"'sup' 'start'"*) HOME='{fake}' sh -c "$1" >/dev/null; exit 255;; esac
fi
HOME='{fake}' exec sh -c "$1"
"#
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        ssh
    }

    fn ssh_host(
        tmp: &Path,
        program: PathBuf,
        pool: &std::sync::Arc<staging::TransferPool>,
    ) -> SshHost {
        SshHost::new(
            "build@kvm1".into(),
            tmp.to_path_buf(),
            program,
            pool.clone(),
        )
    }

    /// Call `start` the way the collector does until the check has started
    /// (or its staging failed).
    fn launch(host: &dyn NativeHost, job: &NativeJob, w: &World) -> Step {
        awman_test_support::wait::wait_for("the check to start", Duration::from_secs(60), || {
            match host.start(job, w) {
                Ok(Launch::Pending(..)) => None,
                Ok(Launch::Started) => Some(Ok(())),
                Err(e) => Some(Err(e)),
            }
        })
    }

    fn receives(tmp: &Path) -> Vec<String> {
        std::fs::read_to_string(tmp.join("receives"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn blob(tmp: &Path, sha: &str) -> PathBuf {
        tmp.join(".cache/awman-release/blobs/sha256").join(sha)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_start_response_is_adopted_on_resume_not_started_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "ssh", "hang");
        let ssh = fake_ssh(tmp.path());
        std::fs::write(tmp.path().join("lose-start"), "").unwrap();
        let host = ssh_host(
            tmp.path(),
            ssh,
            &staging::TransferPool::new(staging::MAX_TRANSFERS),
        );
        let err = launch(&host, &job, &w).unwrap_err();
        assert_eq!(err.code, "linux-host-unreachable", "{err}");
        assert!(!lease_path(&job).exists());
        let intent: Intent = read_json(&intent_path(&job)).unwrap();
        let root = PathBuf::from(&intent.root);
        let first = read_handshake(&std::fs::read(root.join("started")).unwrap()).unwrap();

        std::fs::remove_file(tmp.path().join("lose-start")).unwrap();
        launch(&host, &job, &w).unwrap();
        let lease: Lease = read_json(&lease_path(&job)).unwrap();
        assert_eq!(lease.allocation, intent.allocation);
        assert_eq!((lease.pid, lease.start.clone()), first);
        assert!(!intent_path(&job).exists());
        assert_eq!(
            std::fs::read_to_string(root.join("starts")).unwrap(),
            "started\n"
        );
        // The adopted allocation was not staged again.
        assert_eq!(receives(tmp.path()).len(), 2, "kit and asset uploaded once");
        assert!(host.poll(&job, &w).unwrap().is_none());

        w.clock.sleep(job.deadline_seconds + 1);
        let err = poll_until_finished(&host, &job, &w).unwrap_err();
        assert_eq!(err.code, "timeout", "{err}");
        assert!(!root.exists());
        assert!(!lease_path(&job).exists());
        awman_test_support::wait::wait_for(
            "the timed-out run to stop",
            Duration::from_secs(10),
            || (!running(lease.pid)).then_some(()),
        );
    }

    /// The Linux KVM and Docker checks share the asset (and here the kit):
    /// one upload per digest, a private verified copy per run, separate
    /// evidence and cleanup, and the cached blob survives both cleanups.
    #[cfg(target_os = "linux")]
    #[test]
    fn checks_sharing_a_blob_upload_it_once_and_keep_private_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let a = job(tmp.path(), &plan, "ssh", "pass");
        let mut b = a.clone();
        b.out_dir = tmp.path().join("state-b");
        private_dir(&b.out_dir).unwrap();
        let pool = staging::TransferPool::new(staging::MAX_TRANSFERS);
        let ssh = fake_ssh(tmp.path());
        let (ha, hb) = (
            ssh_host(tmp.path(), ssh.clone(), &pool),
            ssh_host(tmp.path(), ssh, &pool),
        );
        // Both stage concurrently in their workers, as the scheduler's two
        // slots allow; this thread only ticks them, like the collector.
        assert!(matches!(ha.start(&a, &w).unwrap(), Launch::Pending(..)));
        assert!(matches!(hb.start(&b, &w).unwrap(), Launch::Pending(..)));
        launch(&ha, &a, &w).unwrap();
        launch(&hb, &b, &w).unwrap();
        let mut sent = receives(tmp.path());
        sent.sort();
        let mut want = vec![a.asset_sha256.clone(), a.kit_tar_sha256.clone()];
        want.sort();
        assert_eq!(sent, want, "each digest is uploaded once");
        let la: Lease = read_json(&lease_path(&a)).unwrap();
        let lb: Lease = read_json(&lease_path(&b)).unwrap();
        assert_ne!(la.root, lb.root, "separate run-private roots");
        for root in [&la.root, &lb.root] {
            let asset = Path::new(root).join("asset");
            assert_eq!(sha256_file(&asset).unwrap(), a.asset_sha256);
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&asset).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let users = tmp
            .path()
            .join(".cache/awman-release/blobs/users")
            .join(&a.asset_sha256);
        assert_eq!(
            std::fs::read_dir(&users).unwrap().count(),
            2,
            "one marker per run"
        );
        let blobs = ha.blobs(&a);
        assert_eq!(blobs.len(), 2);
        let reused = blobs
            .iter()
            .chain(hb.blobs(&b).iter())
            .filter(|u| u.reused)
            .count();
        assert_eq!(reused, 2, "the second run reused both cached blobs");

        for (h, j) in [(&ha, &a), (&hb, &b)] {
            let (path, exit) = poll_until_finished(h, j, &w).unwrap().unwrap();
            assert_eq!(exit, 0);
            assert!(path.starts_with(&j.out_dir));
            assert!(j.out_dir.join("remote-finished-at").exists());
        }
        assert!(!Path::new(&la.root).exists() && !Path::new(&lb.root).exists());
        assert_eq!(
            std::fs::read_dir(&users).unwrap().count(),
            0,
            "markers removed by cleanup"
        );
        assert_eq!(
            sha256_file(&blob(tmp.path(), &a.asset_sha256)).unwrap(),
            a.asset_sha256
        );
    }

    /// A cache entry whose bytes do not match its digest is quarantined and
    /// replaced by a verified upload; a file with the right name elsewhere
    /// is never used.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_corrupt_cache_entry_is_quarantined_and_uploaded_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "ssh", "pass");
        let cached = blob(tmp.path(), &job.asset_sha256);
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, "tampered").unwrap();
        let named = tmp.path().join(".cache/awman-release/blobs/sha256/asset");
        std::fs::write(&named, "asset").unwrap();
        let host = ssh_host(
            tmp.path(),
            fake_ssh(tmp.path()),
            &staging::TransferPool::new(1),
        );
        launch(&host, &job, &w).unwrap();
        assert!(receives(tmp.path()).contains(&job.asset_sha256));
        assert_eq!(sha256_file(&cached).unwrap(), job.asset_sha256);
        let quarantined = tmp.path().join(format!(
            ".cache/awman-release/blobs/tmp/corrupt.{}.0",
            job.asset_sha256
        ));
        assert_eq!(std::fs::read_to_string(quarantined).unwrap(), "tampered");
        assert!(host.blobs(&job).iter().all(|b| !b.reused));
        poll_until_finished(&host, &job, &w).unwrap().unwrap();
    }

    /// A response lost after the host verified and stored the upload is
    /// reconciled by asking for the blob, never by uploading it again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_upload_response_does_not_upload_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "ssh", "pass");
        std::fs::write(tmp.path().join("lose-receive"), "").unwrap();
        let host = ssh_host(
            tmp.path(),
            fake_ssh(tmp.path()),
            &staging::TransferPool::new(1),
        );
        launch(&host, &job, &w).unwrap();
        assert_eq!(
            receives(tmp.path()).len(),
            2,
            "kit (lost response) and asset"
        );
        assert!(!tmp.path().join("lose-receive").exists());
        poll_until_finished(&host, &job, &w).unwrap().unwrap();
    }

    /// Interrupting a stalled upload stops the worker within its bound and
    /// keeps the intent; the partial upload never becomes a cache entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_upload_leaves_its_intent_and_no_cache_entry() {
        let sandbox =
            awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
                "release::native::a_cancelled_upload_leaves_its_intent_and_no_cache_entry",
            ));
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "ssh", "pass");
        std::fs::write(tmp.path().join("stall-receive"), "").unwrap();
        let host = ssh_host(
            tmp.path(),
            fake_ssh(tmp.path()),
            &staging::TransferPool::new(1),
        );
        assert!(matches!(host.start(&job, &w).unwrap(), Launch::Pending(..)));
        awman_test_support::wait::wait_for("the upload to stall", Duration::from_secs(30), || {
            (!receives(tmp.path()).is_empty()).then_some(())
        });
        // The collector is never blocked: start/poll return at once.
        let began = std::time::Instant::now();
        assert!(matches!(
            host.start(&job, &w).unwrap(),
            Launch::Pending(CheckStage::Staging, _)
        ));
        assert!(host.poll(&job, &w).unwrap().is_none());
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(
            host.drain(Duration::from_secs(10)),
            "worker stopped within its bound"
        );
        assert!(intent_path(&job).exists() && !lease_path(&job).exists());
        assert!(!blob(tmp.path(), &job.kit_tar_sha256).exists());

        // The supervisor itself refuses a truncated upload.
        let alloc: Intent = read_json(&intent_path(&job)).unwrap();
        let partial = tmp.path().join("partial");
        std::fs::write(&partial, "par").unwrap();
        let out = sandbox
            .command("sh")
            .args([
                "-c",
                SUPERVISOR,
                "sup",
                "blob-receive",
                &job.asset_sha256,
                &alloc.allocation,
            ])
            .env("HOME", tmp.path())
            .stdin(awman_test_support::Stdin::Bytes(b"par".to_vec()))
            .deadline(Duration::from_secs(5))
            .run();
        assert_eq!(out.exit, awman_test_support::Exit::Code(3));
        assert!(!blob(tmp.path(), &job.asset_sha256).exists());
        assert_eq!(
            std::fs::read_dir(tmp.path().join(".cache/awman-release/blobs/tmp"))
                .unwrap()
                .count(),
            0,
            "no temp file is left behind"
        );

        // Resume: the same allocation is staged again, then runs.
        std::fs::remove_file(tmp.path().join("stall-receive")).unwrap();
        launch(&host, &job, &w).unwrap();
        let lease: Lease = read_json(&lease_path(&job)).unwrap();
        assert_eq!(lease.allocation, alloc.allocation);
        poll_until_finished(&host, &job, &w).unwrap().unwrap();
    }

    /// Eviction removes only unused old blobs; a live marker protects one.
    #[cfg(target_os = "linux")]
    #[test]
    fn eviction_skips_blobs_with_a_live_user() {
        let sandbox =
            awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
                "release::native::eviction_skips_blobs_with_a_live_user",
            ));
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(".cache/awman-release/blobs");
        let (used, unused) = ("1".repeat(64), "2".repeat(64));
        let acquiring = "3".repeat(64);
        std::fs::create_dir_all(base.join("sha256")).unwrap();
        std::fs::create_dir_all(base.join("locks")).unwrap();
        // A second controller is about to create a user marker. Its lock
        // protects the entry even before the marker exists.
        let held = std::fs::File::create(base.join("locks").join(&acquiring)).unwrap();
        held.lock().unwrap();
        std::fs::create_dir_all(base.join(format!("users/{used}"))).unwrap();
        for s in [&used, &unused, &acquiring] {
            std::fs::write(base.join("sha256").join(s), "x").unwrap();
            let old = std::time::SystemTime::now() - Duration::from_secs(30 * 86400);
            std::fs::File::options()
                .write(true)
                .open(base.join("sha256").join(s))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        // A marker whose allocation root still exists protects the blob.
        let owner = random_id().unwrap();
        let live = PathBuf::from(format!("/tmp/awr-{}", &owner[..12]));
        std::fs::create_dir(&live).unwrap();
        std::fs::write(base.join(format!("users/{used}/{owner}")), "").unwrap();
        let out = sandbox
            .command("sh")
            .args(["-c", SUPERVISOR, "sup", "blob-evict", "7"])
            .env("HOME", tmp.path())
            .deadline(Duration::from_secs(5))
            .run();
        assert!(
            out.exit.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "evicted=1");
        assert!(base.join("sha256").join(&used).exists());
        assert!(base.join("sha256").join(&acquiring).exists());
        assert!(!base.join("sha256").join(&unused).exists());
        std::fs::remove_dir(&live).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_fixture_fetches_share_verified_bytes_and_private_copies() {
        let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "release::native::fixture_cache_concurrency",
        ));
        let input = s.root().join("input");
        std::fs::write(&input, b"reviewed fixture").unwrap();
        let sha = sha256_file(&input).unwrap();
        let bin = s.root().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let curl = bin.join("curl");
        std::fs::write(
            &curl,
            "#!/bin/sh\necho \"$5\" >> \"$HOME/fetches\"\ncp \"$HOME/input\" \"$5\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o700)).unwrap();
        let roots = [s.root().join("one"), s.root().join("two")];
        let commands: Vec<_> = roots
            .iter()
            .map(|root| {
                s.command("sh")
                    .args([
                        "-c",
                        SUPERVISOR,
                        "sup",
                        "fixture",
                        root.to_str().unwrap(),
                        "test-fixture",
                        &sha,
                        "https://fixtures.invalid/test",
                        "test/input",
                    ])
                    .env("HOME", s.root())
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                    .deadline(Duration::from_secs(5))
            })
            .collect();
        std::thread::scope(|scope| {
            let handles: Vec<_> = commands
                .into_iter()
                .map(|c| scope.spawn(move || c.run()))
                .collect();
            for h in handles {
                h.join().unwrap().assert_success();
            }
        });
        let fetches = std::fs::read_to_string(s.root().join("fetches")).unwrap();
        assert_eq!(fetches.lines().count(), 1);
        assert!(fetches.trim().contains(&format!("{sha}.part.")));
        for root in roots {
            assert_eq!(sha256_file(&root.join("fixtures/test/input")).unwrap(), sha);
        }
        s.finish();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_reaps_a_remote_launch_held_before_its_handshake() {
        let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "release::native::pre_handshake_owner",
        ));
        let root = tempfile::Builder::new()
            .prefix("awr-")
            .tempdir_in("/tmp")
            .unwrap();
        let owner = random_id().unwrap();
        std::fs::write(root.path().join("owner"), &owner).unwrap();
        std::fs::create_dir(root.path().join("kit")).unwrap();
        let tar = s.root().join("bin/tar");
        std::fs::write(&tar, "#!/bin/sh\nprintf 'extracting\\n'\nexec sleep 300\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tar, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = SshLink {
            destination: "build@host".into(),
            control_dir: s.root().into(),
            program: "ssh".into(),
        };
        let command = link
            .command(
                &[
                    "start",
                    root.path().to_str().unwrap(),
                    &"a".repeat(64),
                    &owner,
                ],
                false,
            )
            .unwrap();
        // Execute the actual constant remote payload through the test owner.
        let remote = command.get_args().last().unwrap();
        let mut child = s
            .command("sh")
            .arg("-c")
            .arg(remote)
            .env("HOME", s.root())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", s.root().join("bin").display()),
            )
            .deadline(Duration::from_secs(10))
            .spawn();
        child.wait_for_stdout("extracting", Duration::from_secs(5));
        assert!(root.path().join("launch").is_dir());
        assert!(!root.path().join("started").exists());
        s.command("sh")
            .args([
                "-c",
                SUPERVISOR,
                "sup",
                "cleanup",
                root.path().to_str().unwrap(),
                &owner,
            ])
            .env("HOME", s.root())
            .deadline(Duration::from_secs(5))
            .run()
            .assert_success();
        assert!(!child.wait(Duration::from_secs(2)).success());
        assert!(!root.path().exists());
        s.finish();
    }

    fn local_host(tmp: &Path) -> LocalHost {
        let parent = tmp.join("alloc");
        private_dir(&parent).unwrap();
        LocalHost {
            tmp_parent: parent,
            children: Default::default(),
        }
    }

    fn allocations(host: &LocalHost) -> Vec<String> {
        std::fs::read_dir(&host.tmp_parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_controller_killed_before_its_lease_is_adopted_not_restarted() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "local", "hang");
        let first = local_host(tmp.path());
        first.start(&job, &w).unwrap();
        let lease: Lease = read_json(&lease_path(&job)).unwrap();
        // The state a controller killed between spawn and lease leaves.
        std::fs::remove_file(lease_path(&job)).unwrap();
        let intent = Intent {
            allocation: lease.allocation.clone(),
            host: "local".into(),
            root: lease.root.clone(),
            boot_id: lease.boot_id.clone(),
        };
        write_json(&intent_path(&job), &intent).unwrap();

        let resumed = LocalHost {
            tmp_parent: first.tmp_parent.clone(),
            children: Default::default(),
        };
        resumed.start(&job, &w).unwrap();
        let adopted: Lease = read_json(&lease_path(&job)).unwrap();
        assert_eq!(
            (&adopted.allocation, adopted.pid, &adopted.start),
            (&lease.allocation, lease.pid, &lease.start)
        );
        assert_eq!(allocations(&resumed).len(), 1);
        let root = PathBuf::from(&lease.root);
        assert_eq!(
            std::fs::read_to_string(root.join("starts")).unwrap(),
            "started\n"
        );
        assert!(resumed.poll(&job, &w).unwrap().is_none());

        w.clock.sleep(job.deadline_seconds + 1);
        assert_eq!(resumed.poll(&job, &w).unwrap_err().code, "timeout");
        assert!(allocations(&resumed).is_empty());
        awman_test_support::wait::wait_for(
            "the timed-out run to stop",
            Duration::from_secs(10),
            || (!running(lease.pid)).then_some(()),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_allocation_without_a_handshake_is_cleaned_and_started_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "local", "pass");
        let host = local_host(tmp.path());
        // Killed after allocating, before the wrapper's handshake.
        let intent = load_intent(&job, "local", local_boot_id(), |a| {
            host.allocation_root(a).to_string_lossy().into()
        })
        .unwrap();
        std::fs::create_dir(&intent.root).unwrap();
        std::fs::write(Path::new(&intent.root).join("owner"), &intent.allocation).unwrap();

        host.start(&job, &w).unwrap();
        let lease: Lease = read_json(&lease_path(&job)).unwrap();
        assert_eq!(lease.allocation, intent.allocation);
        assert_eq!(allocations(&host).len(), 1, "{:?}", allocations(&host));
        let (result, exit) = poll_until_finished(&host, &job, &w).unwrap().unwrap();
        assert_eq!(exit, 0);
        assert!(result.starts_with(&job.out_dir));
        assert!(allocations(&host).is_empty());
        assert!(!lease_path(&job).exists() && !intent_path(&job).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_at_an_intent_root_keeps_ownership_and_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "local", "pass");
        let host = local_host(tmp.path());
        let intent = load_intent(&job, "local", local_boot_id(), |a| {
            host.allocation_root(a).to_string_lossy().into()
        })
        .unwrap();
        // An unverifiable object occupies the allocation root: a link whose
        // target is missing is not proof that the allocation is gone.
        std::os::unix::fs::symlink(tmp.path().join("missing"), &intent.root).unwrap();
        assert!(path_present(Path::new(&intent.root)).unwrap());

        let err = host.start(&job, &w).unwrap_err();
        assert_eq!(err.code, "mac-host", "{err}");
        assert!(err.to_string().contains("is not ours"), "{err}");
        let err = host.cancel(&job, &w).unwrap_err();
        assert!(err.to_string().contains("is not ours"), "{err}");
        assert!(intent_path(&job).exists(), "ownership intent was discarded");
        assert!(std::fs::symlink_metadata(&intent.root).is_ok());
        assert!(!lease_path(&job).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_owned_process_outliving_a_passing_run_voids_the_result() {
        let tmp = tempfile::tempdir().unwrap();
        let (w, plan) = seeded(&tmp.path().join("world"));
        let job = job(tmp.path(), &plan, "local", "leak");
        let host = local_host(tmp.path());
        host.start(&job, &w).unwrap();
        let err = poll_until_finished(&host, &job, &w).unwrap_err();
        assert_eq!(err.code, "native-result-invalid", "{err}");
        let leaked: u32 = std::fs::read_to_string(job.out_dir.join("leaked"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        awman_test_support::wait::wait_for(
            "the leaked child to be stopped",
            Duration::from_secs(10),
            || (!running(leaked)).then_some(()),
        );
        assert!(allocations(&host).is_empty());
        // The verdict is durable: a resumed controller does not accept it.
        let resumed = local_host(tmp.path());
        resumed.start(&job, &w).unwrap();
        assert_eq!(
            resumed.poll(&job, &w).unwrap_err().code,
            "native-result-invalid"
        );
    }
}
