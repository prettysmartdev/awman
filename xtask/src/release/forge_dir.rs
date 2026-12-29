//! The fault-injection world (design 6.1 layer 1): `DirForge`, `FakeHost`,
//! `FakeSource`, `FakeTools`, a virtual clock and a scripted prompt, all
//! backed by one directory so a second process can resume after the first
//! is killed. The production driver (`run.rs` and every phase) runs
//! unchanged against it: `cargo xtask release run --world DIR`.
//!
//! `DIR/world.json` holds refs, commits, runs, artifacts, attestations,
//! releases, tags, claims and rules with the semantics of the GitHub calls
//! the release uses; file bodies live in `DIR/blobs/<sha256>`. Hosted runs
//! follow scripted timelines on the virtual clock, so waits cost nothing.
//!
//! Faults: `world.json` `faults` is a list of
//! `{"op": "upload_asset", "nth": 2, "effect": "error-after-commit"}`.
//! Effects: `error` (transient failure before the operation), `error-after-
//! commit` (the operation happens, the response is lost), `crash` / `crash-
//! after-commit` (the driver stops as if SIGKILLed: exit 137, no further
//! writes), `stub` (an incomplete upload stub is left), `mismatch` (a
//! download returns different bytes). `op` is a `Forge` method name, a
//! driver checkpoint (`checkpoint:<name>`), or `native_run:<id>`.

use super::error::{Step, Stop};
use super::forge::*;
use super::journal::Attestation;
use super::native::{NativeHost, NativeJob};
use super::plan::NativePlan;
use super::util::{read_json, sha256, sha256_file, write_json};
use super::world::{Clock, Head, Hosts, Prompt, Source, Tools, World};
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Fault {
    pub op: String,
    #[serde(default = "one")]
    pub nth: u32,
    pub effect: String,
}
fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Commit {
    pub tree: String,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceState {
    pub origin: String,
    pub head: String,
    pub branch: String,
    pub clean: bool,
    pub commits: BTreeMap<String, Commit>,
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Commits that exist on origin but not yet in the local object
    /// database: `checkout` fails until a `fetch` of their branch.
    #[serde(default)]
    pub remote_only: std::collections::BTreeSet<String>,
}

/// How a scripted run behaves: per attempt failure kinds (`infra`,
/// `product`, `startup`), timings in seconds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunScript {
    #[serde(default)]
    pub queue_s: u64,
    #[serde(default)]
    pub run_s: u64,
    /// attempt number (1-based) → failure kind.
    #[serde(default)]
    pub fail: BTreeMap<u32, String>,
    /// Omit build.json / a smoke test from the artifact.
    #[serde(default)]
    pub missing: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativeScript {
    /// `passed`, `failed` or `blocked`.
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub reason_code: Option<String>,
    /// Drop one expected test from the result.
    #[serde(default)]
    pub omit_test: bool,
    #[serde(default)]
    pub run_s: u64,
    /// Virtual seconds the check spends in `Staging` before it starts.
    #[serde(default)]
    pub stage_s: u64,
    /// Stay in `Staging` until `<world>/<upload_release_marker(id)>` exists.
    #[serde(default)]
    pub hold_upload: bool,
}

/// World-relative marker a test creates to release a held upload.
pub fn upload_release_marker(native_id: &str) -> String {
    format!("release-upload.{native_id}")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Script {
    #[serde(default)]
    pub ci: RunScript,
    #[serde(default)]
    pub builds: BTreeMap<String, RunScript>,
    #[serde(default)]
    pub native: BTreeMap<String, NativeScript>,
    /// SSH destinations that are unreachable.
    #[serde(default)]
    pub unreachable: Vec<String>,
    #[serde(default)]
    pub mac_unavailable: Option<String>,
    #[serde(default = "yes")]
    pub confirm: bool,
    /// The `images.yml` run. `missing` damages one image's evidence:
    /// `record`, `attestation`, `commit` or `digest`.
    #[serde(default)]
    pub images: RunScript,
    /// `images-tag.yml`; `fail` is keyed by the number of the dispatch, and
    /// `partial` writes one missing tag before the job fails.
    #[serde(default)]
    pub images_tag: RunScript,
    /// The dry runs of `images-tag.yml`, numbered on their own.
    #[serde(default)]
    pub images_tag_check: RunScript,
    /// A workflow whose dispatch GitHub refuses for its inputs.
    #[serde(default)]
    pub reject_dispatch: Option<String>,
    #[serde(default)]
    pub merge_conflict: bool,
    /// A publication-policy change that lands on main concurrently with the
    /// release's server-side merge: the merge commit carries this policy.
    #[serde(default)]
    pub merge_policy: Option<String>,
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Run {
    pub info: RunInfo,
    pub inputs: BTreeMap<String, String>,
    pub attempt_started: DateTime<Utc>,
    pub queue_s: u64,
    pub run_s: u64,
    /// Failure kind of the current attempt, if any.
    pub fail: Option<String>,
    #[serde(default)]
    pub materialized: bool,
    #[serde(default)]
    pub artifacts: Vec<u64>,
    /// Immutable previous attempt evidence survives failed-job reruns/resume.
    #[serde(default)]
    pub timing_history: BTreeMap<u32, Vec<JobTiming>>,
}

/// Fault operation and script name of the dry run of `images-tag.yml`.
const IMAGES_TAG_DRY_RUN: &str = "images-tag.yml:dry-run";

fn is_images(workflow: &str) -> bool {
    matches!(workflow, "images.yml" | "images-tag.yml")
}

const IMAGES_YML: &str = include_str!("../../../.github/workflows/images.yml");

/// Where each scripted failure of `images.yml` starts: job ID, conclusion and
/// failed step, by the names the committed workflow uses.
const IMAGE_FAILURES: &[(&str, &str, &str, Option<&str>)] = &[
    ("infra", "agent", "failure", None),
    ("cancelled", "agent", "cancelled", None),
    ("timed_out", "agent", "timed_out", None),
    (
        "product",
        "agent",
        "failure",
        Some("Build, test in the image and export"),
    ),
    (
        "accept",
        "accept",
        "failure",
        Some("Run awman's image checks on each archive"),
    ),
    ("transport", "publish", "failure", Some("Push by digest")),
    (
        "sbom-attestation",
        "publish",
        "failure",
        Some("Attest the amd64 SBOM"),
    ),
    (
        "publish",
        "publish",
        "failure",
        Some("Check the accepted archives, join the platforms and write the record"),
    ),
];

struct ImageJob {
    name: String,
    conclusion: &'static str,
    failed_step: Option<String>,
}

/// The jobs of a release run of `images.yml`, read from the committed
/// workflow, one per matrix. After a failure, a job that needs the failed one
/// is skipped unless its condition runs it anyway, and then its first script
/// fails for want of what the failed job should have left.
fn image_jobs(fail: Option<&str>) -> Vec<ImageJob> {
    let doc: serde_yaml::Value = serde_yaml::from_str(IMAGES_YML).expect("images.yml");
    let jobs = doc["jobs"].as_mapping().expect("images.yml has jobs");
    let root = fail.map(|kind| {
        IMAGE_FAILURES
            .iter()
            .find(|f| f.0 == kind)
            .unwrap_or_else(|| panic!("images.yml has no modelled failure `{kind}`"))
    });
    let named = |step: &serde_yaml::Value| step["name"].as_str().map(str::to_string);
    let mut broken: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for (id, job) in jobs {
        let id = id.as_str().expect("job ID");
        let condition = job["if"].as_str().unwrap_or_default();
        if condition.contains("== 'nightly'") || condition.contains("== 'schedule'") {
            continue;
        }
        let steps = job["steps"].as_sequence().cloned().unwrap_or_default();
        let needs = match &job["needs"] {
            serde_yaml::Value::String(one) => vec![one.as_str()],
            many => (many.as_sequence().into_iter().flatten())
                .filter_map(|n| n.as_str())
                .collect(),
        };
        let (conclusion, failed_step) = match root.filter(|r| r.1 == id) {
            Some((_, _, conclusion, step)) => {
                let step = step.map(str::to_string);
                assert!(
                    step.is_none() || steps.iter().any(|s| named(s) == step),
                    "job `{id}` of images.yml has no step {step:?}"
                );
                (*conclusion, step)
            }
            None if !needs.iter().any(|n| broken.contains(n)) => ("success", None),
            None if condition.contains("always()") || condition.contains("!cancelled()") => {
                // Archives that awman refused exist; they have no hash.
                let refused = id == "publish" && root.is_some_and(|r| r.1 == "accept");
                let script = steps
                    .iter()
                    .find(|s| !s["run"].is_null() && (!refused || s["id"] == "record"))
                    .and_then(named);
                ("failure", script)
            }
            None => ("skipped", None),
        };
        if conclusion != "success" {
            broken.push(id);
        }
        out.push(ImageJob {
            name: (job["name"].as_str().unwrap_or(id))
                .replace("${{ matrix.image }}", "awman-codex")
                .replace("${{ matrix.platform.arch }}", "amd64"),
            conclusion,
            failed_step,
        });
    }
    if let Some(root) = root {
        assert!(!broken.is_empty(), "images.yml has no job `{}`", root.1);
    }
    out
}

/// Two late builds of one image share their key and differ in their bytes.
fn run_seed(run: &Run) -> String {
    if run.inputs.contains_key("image") {
        run.info.id.to_string()
    } else {
        String::new()
    }
}

/// Whether a run is the dry run of `images-tag.yml`.
fn is_dry_run(inputs: &BTreeMap<String, String>) -> bool {
    inputs.get("dry_run").map(String::as_str) == Some("true")
}

/// The commit a branch or a Git tag name resolves to, as a dispatch does.
fn resolve_ref(s: &Store, git_ref: &str) -> Option<String> {
    (s.refs.get(&format!("heads/{git_ref}")).cloned())
        .or_else(|| s.tags.get(git_ref).map(|t| t.commit.clone()))
}

/// The run script for a dispatch, by workflow and asset.
fn run_script(s: &Script, workflow: &str, asset: &str) -> RunScript {
    match workflow {
        "ci.yml" => s.ci.clone(),
        "images.yml" => s.images.clone(),
        "images-tag.yml" => s.images_tag.clone(),
        IMAGES_TAG_DRY_RUN => s.images_tag_check.clone(),
        _ => s.builds.get(asset).cloned().unwrap_or_default(),
    }
}

fn modelled_job_id(run_id: u64, attempt: u32, index: usize) -> u64 {
    run_id * 10 + u64::from(attempt.saturating_sub(1)) * 1_000_000_000 + index as u64
}

fn modelled_jobs(run: &Run) -> Vec<JobTiming> {
    if run.fail.as_deref() == Some("startup") {
        return vec![];
    }
    if run.fail.as_deref() == Some("unacquired") {
        return vec![JobTiming {
            id: modelled_job_id(run.info.id, run.info.attempt, 0),
            run_id: run.info.id,
            run_attempt: run.info.attempt,
            name: "Produce (runner never acquired)".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            created_at: Some(run.attempt_started),
            started_at: None,
            completed_at: Some(run.info.updated),
            runner_id: None,
            runner_name: None,
            labels: vec![],
            runner_group_name: None,
            steps: vec![],
            annotations: vec!["Hosted runner capacity: runner never acquired".into()],
        }];
    }
    if is_images(&run.info.workflow) {
        return vec![]; // The release never imports image job timings.
    }
    let ci = run.info.workflow == "ci.yml";
    let asset = run.inputs.get("asset").map(String::as_str).unwrap_or("");
    let runner = match asset {
        "awman-macos-arm64" => "macos-15",
        "awman-windows-amd64.exe" => "windows-2025",
        "awman-linux-arm64" => "ubuntu-24.04-arm",
        _ => "ubuntu-22.04",
    };
    let doc: serde_yaml::Value =
        serde_yaml::from_str(include_str!("../../../.github/workflows/release.yml"))
            .expect("generated release workflow");
    let start = run.attempt_started + awman_time::Duration::seconds(run.queue_s as i64);
    let total_ms = run.run_s as i64 * 1000;
    let mut jobs = Vec::new();
    for (i, role) in ["produce", "validate"].iter().enumerate() {
        // Scripted failures occur in validate (or the CI gate). Rerun only
        // failed jobs, preserving the original produce/test job in history.
        // The attempt inventory still lists it, carried over with its own
        // (earlier) attempt number and no new execution.
        if run.info.attempt > 1 && i == 0 {
            let original = run.timing_history.get(&1).and_then(|h| h.first().cloned());
            jobs.push(original.unwrap_or_else(|| JobTiming {
                id: modelled_job_id(run.info.id, 1, 0),
                run_id: run.info.id,
                run_attempt: 1,
                name: if ci {
                    "test (linux-x64-default)".into()
                } else {
                    format!("Produce {asset}")
                },
                status: "completed".into(),
                conclusion: Some("success".into()),
                created_at: None,
                started_at: None,
                completed_at: Some(run.attempt_started),
                runner_id: None,
                runner_name: None,
                labels: vec![runner.into()],
                runner_group_name: None,
                steps: vec![],

                annotations: Vec::new(),
            }));
            continue;
        }
        let begin = start
            + awman_time::Duration::milliseconds(if i == 0 || run.info.attempt > 1 {
                0
            } else {
                total_ms * 65 / 100
            });
        let finish = start
            + awman_time::Duration::milliseconds(if i == 0 {
                total_ms * 60 / 100
            } else {
                total_ms
            });
        let failed = i == 1 && run.fail.is_some();
        let steps: Vec<(String, bool)> = if ci {
            vec![
                ("Set up job".into(), false),
                (
                    if i == 0 { "Run tests" } else { "Verify gate" }.into(),
                    false,
                ),
                ("Complete job".into(), false),
            ]
        } else {
            let mut rows = vec![("Set up job".into(), false)];
            for step in doc["jobs"][*role]["steps"]
                .as_sequence()
                .into_iter()
                .flatten()
            {
                let name = step["name"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("Run {}", step["uses"].as_str().unwrap_or("unknown"))
                    });
                let condition = step["if"].as_str().unwrap_or("");
                let mut skipped = false;
                for selected in ["awman-macos-arm64", "awman-linux-amd64"] {
                    if condition.contains(selected) && selected != asset {
                        skipped = true;
                    }
                }
                if (name.contains("native kit")
                    || name.starts_with("Native ")
                    || name.starts_with("Test-runner install for")
                    || name.starts_with("Pack native kit"))
                    && !matches!(asset, "awman-macos-arm64" | "awman-linux-amd64")
                {
                    skipped = true;
                }
                rows.push((name, skipped));
            }
            rows.push(("Complete job".into(), false));
            rows
        };
        let count = steps.iter().filter(|(_, skipped)| !skipped).count().max(1) as i64;
        let mut index = 0;
        let steps = steps
            .into_iter()
            .enumerate()
            .map(|(n, (name, skipped))| {
                let from = begin
                    + awman_time::Duration::milliseconds(
                        (finish - begin).num_milliseconds() * index / count,
                    );
                if !skipped {
                    index += 1;
                }
                let to = begin
                    + awman_time::Duration::milliseconds(
                        (finish - begin).num_milliseconds() * index / count,
                    );
                let failure_step = if ci {
                    name == "Verify gate"
                } else if run.fail.as_deref() == Some("transport") {
                    name == "Validated release asset"
                } else {
                    name == "Exact-asset smoke, entrypoints and access-reduction suites"
                };
                StepTiming {
                    number: n as u32 + 1,
                    name,
                    status: "completed".into(),
                    conclusion: Some(
                        if skipped {
                            "skipped"
                        } else if failed && failure_step {
                            "failure"
                        } else {
                            "success"
                        }
                        .into(),
                    ),
                    started_at: (!skipped).then_some(from),
                    completed_at: (!skipped).then_some(to),
                }
            })
            .collect();
        jobs.push(JobTiming {
            id: modelled_job_id(run.info.id, run.info.attempt, i),
            run_id: run.info.id,
            run_attempt: run.info.attempt,
            name: if ci {
                if i == 0 {
                    "test (linux-x64-default)"
                } else {
                    "gate"
                }
                .into()
            } else {
                format!("{} {asset}", if i == 0 { "Produce" } else { "Validate" })
            },
            status: "completed".into(),
            conclusion: Some(if failed { "failure" } else { "success" }.into()),
            created_at: Some(if i == 1 && run.info.attempt == 1 {
                start + awman_time::Duration::milliseconds(total_ms * 60 / 100)
            } else {
                run.attempt_started
            }),
            started_at: Some(begin),
            completed_at: Some(finish),
            runner_id: Some(100 + i as u64),
            runner_name: Some(format!("Hosted Agent {i}")),
            labels: vec![runner.into()],
            runner_group_name: Some("GitHub Actions".into()),
            steps,

            annotations: Vec::new(),
        });
    }
    if ci {
        // A successful real CI run reports unselected matrix cells and
        // disabled jobs as skipped, with no steps and unordered clocks.
        jobs.push(JobTiming {
            id: modelled_job_id(run.info.id, run.info.attempt, 2),
            run_id: run.info.id,
            run_attempt: run.info.attempt,
            name: "lint".into(),
            status: "completed".into(),
            conclusion: Some("skipped".into()),
            created_at: Some(run.attempt_started),
            started_at: Some(run.attempt_started + awman_time::Duration::seconds(1)),
            completed_at: Some(run.attempt_started),
            runner_id: None,
            runner_name: None,
            labels: vec![],
            runner_group_name: None,
            steps: vec![],

            annotations: Vec::new(),
        });
    }
    jobs
}

impl Default for RunInfo {
    fn default() -> Self {
        RunInfo {
            id: 0,
            workflow: String::new(),
            title: String::new(),
            head_sha: String::new(),
            event: String::new(),
            status: String::new(),
            conclusion: None,
            attempt: 1,
            created: DateTime::default(),
            updated: DateTime::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Artifact {
    pub name: String,
    pub run_id: u64,
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub expired: bool,
}

/// One container package in the modelled registry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Package {
    pub public: bool,
    /// Pushed index digests, tagged or not.
    #[serde(default)]
    pub digests: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Store {
    pub repo: String,
    pub repo_id: u64,
    pub default_branch: String,
    pub clock: DateTime<Utc>,
    pub next_id: u64,
    pub source: SourceState,
    /// Release plan JSON per commit (missing → `default`).
    pub plans: BTreeMap<String, Value>,
    pub refs: BTreeMap<String, String>,
    pub workflows: BTreeMap<String, bool>,
    pub runs: Vec<Run>,
    pub artifacts: BTreeMap<u64, Artifact>,
    pub attestations: BTreeMap<String, Attestation>,
    pub releases: Vec<ReleaseInfo>,
    /// asset id → blob sha
    pub asset_blobs: BTreeMap<u64, String>,
    pub tags: BTreeMap<String, TagInfo>,
    pub claims: BTreeMap<String, (String, BTreeMap<String, String>)>,
    pub rules: Vec<String>,
    /// Public URLs outside releases (fixtures, previous release).
    pub public: BTreeMap<String, String>,
    /// Full repository name -> package.
    #[serde(default)]
    pub packages: BTreeMap<String, Package>,
    pub script: Script,
    pub faults: Vec<Fault>,
    pub counters: BTreeMap<String, u32>,
    pub calls: Vec<String>,
}

#[derive(Clone)]
pub struct Dir {
    pub path: PathBuf,
}

impl Dir {
    pub fn load(&self) -> Store {
        read_json(&self.path.join("world.json")).expect("world.json")
    }
    pub fn save(&self, s: &Store) {
        // Atomic (rename) but not fsynced: the fault world models GitHub, it
        // is not durable state; the private journal keeps its fsync.
        let tmp = self.path.join(".world.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(s).expect("world serializes")).expect("world.json");
        std::fs::rename(&tmp, self.path.join("world.json")).expect("world.json");
    }
    pub fn with<T>(&self, f: impl FnOnce(&mut Store) -> T) -> T {
        let mut s = self.load();
        let out = f(&mut s);
        self.save(&s);
        out
    }
    pub fn put_blob(&self, bytes: &[u8]) -> String {
        let sha = sha256(bytes);
        let p = self.path.join("blobs").join(&sha);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
        sha
    }
    pub fn blob(&self, sha: &str) -> Vec<u8> {
        std::fs::read(self.path.join("blobs").join(sha)).unwrap_or_default()
    }

    /// Count this operation; return the effect of a matching fault, if any.
    pub fn fault(&self, op: &str) -> Option<String> {
        // Counting only matters for operations with a scripted fault; others
        // stay read-only (status must not change the world).
        if !self.load().faults.iter().any(|f| f.op == op) {
            return None;
        }
        self.with(|s| {
            let n = s.counters.entry(op.to_string()).or_insert(0);
            *n += 1;
            let n = *n;
            s.faults.iter().find(|f| f.op == op && f.nth == n).map(|f| {
                s.calls.push(format!("fault {op} #{n} {}", f.effect));
                f.effect.clone()
            })
        })
    }

    pub fn call(&self, text: String) {
        self.with(|s| s.calls.push(text));
    }
}

/// The modelled transfer deadline; mirrors the existing `gh.rs` transfer
/// policy (900 s), which fault worlds do not import.
const MODELLED_TRANSFER_SECONDS: u64 = 900;

fn transient(op: &str) -> Stop {
    Stop::new("network", format!("{op}: injected transient failure"))
}
fn killed(op: &str) -> Stop {
    Stop::new("killed", format!("driver killed at {op}"))
}

/// Apply a fault around an operation.
fn around<T>(dir: &Dir, op: &str, body: impl FnOnce() -> Step<T>) -> Step<T> {
    match dir.fault(op).as_deref() {
        Some("error") => Err(transient(op)),
        Some("crash") => Err(killed(op)),
        Some("error-after-commit") => {
            body()?;
            Err(transient(op))
        }
        Some("crash-after-commit") => {
            body()?;
            Err(killed(op))
        }
        _ => body(),
    }
}

fn is_ancestor(s: &Store, a: &str, b: &str) -> bool {
    let mut stack = vec![b.to_string()];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(c) = stack.pop() {
        if c == a {
            return true;
        }
        if seen.insert(c.clone()) {
            if let Some(commit) = s.source.commits.get(&c) {
                stack.extend(commit.parents.iter().cloned());
            }
        }
    }
    false
}

/// The `images.yml` jobs of a run as the Jobs API lists them.
fn image_job_infos(r: &Run) -> Vec<JobInfo> {
    let done = r.info.status == "completed";
    image_jobs(r.fail.as_deref().filter(|_| done))
        .into_iter()
        .enumerate()
        .map(|(i, job)| JobInfo {
            id: modelled_job_id(r.info.id, r.info.attempt, i),
            name: job.name,
            status: r.info.status.clone(),
            conclusion: done.then(|| job.conclusion.into()),
            attempt: r.info.attempt,
            created_at: Some(r.attempt_started),
            // Only a job that ran can exceed its time limit.
            started_at: (job.conclusion == "timed_out").then_some(r.attempt_started),
            runner_id: (job.conclusion == "timed_out").then_some(1),
            failed_steps: job.failed_step.into_iter().collect(),
            active_step: None,
        })
        .collect()
}

/// What a dry run of `images-tag.yml` checks before the Git tag exists: the
/// named state branch holds the named seal, it is for this release, and every
/// pushed image is served and attested.
fn dry_run_passes(s: &Store, run: &Run) -> bool {
    let input = |k: &str| run.inputs.get(k).map(String::as_str).unwrap_or_default();
    let claim = input("state_branch").strip_prefix("awman-release-state/");
    let Some(seal) = claim
        .and_then(|c| s.claims.get(c))
        .and_then(|(_, files)| files.get("seal.json"))
    else {
        return false;
    };
    let digest_matches = sha256(seal.as_bytes()) == input("seal_sha256");
    let seal: super::evidence::Seal = serde_json::from_str(seal).expect("sealed bytes");
    digest_matches
        && run.info.head_sha == input("commit")
        && seal.version == input("version")
        && seal.commit == input("commit")
        && seal.images.iter().filter(|i| i.pushed).all(|i| {
            let served = s.packages.get(&i.repository);
            served.is_some_and(|p| p.digests.contains(&i.index))
                && s.attestations
                    .contains_key(&format!("{}@{}", i.repository, i.index))
        })
}

pub struct DirForge {
    pub dir: Dir,
}

impl DirForge {
    /// Bring a run's state up to the virtual clock and materialize its
    /// outputs once it completes.
    fn refresh(&self, s: &mut Store, id: u64) {
        let now = s.clock;
        let Some(i) = s.runs.iter().position(|r| r.info.id == id) else {
            return;
        };
        let r = s.runs[i].clone();
        let started = r.attempt_started + awman_time::Duration::seconds(r.queue_s as i64);
        let done = started + awman_time::Duration::seconds(r.run_s as i64);
        let mut run = r.clone();
        if r.fail.as_deref() == Some("startup") {
            run.info.status = "completed".into();
            run.info.conclusion = Some("startup_failure".into());
        } else if now < started {
            run.info.status = "queued".into();
            run.info.conclusion = None;
        } else if now < done {
            run.info.status = "in_progress".into();
            run.info.conclusion = None;
        } else {
            run.info.status = "completed".into();
            let refused = is_dry_run(&r.inputs) && !dry_run_passes(s, &r);
            run.info.conclusion = Some(
                match r.fail.as_deref() {
                    Some(kind @ ("cancelled" | "timed_out")) => kind,
                    Some(_) => "failure",
                    None if refused => "failure",
                    None => "success",
                }
                .into(),
            );
            run.info.updated = done;
            let images_failed = r.info.workflow == "images.yml"
                && r.fail.is_some()
                && r.artifacts.is_empty()
                && IMAGE_FAILURES
                    .iter()
                    .any(|f| Some(f.0) == r.fail.as_deref());
            if images_failed {
                self.materialize_images(s, &mut run);
            }
            if (r.fail.is_none() || r.fail.as_deref() == Some("partial")) && !r.materialized {
                self.materialize(s, &mut run);
                run.materialized = true;
            }
        }
        s.runs[i] = run;
    }

    /// `images.yml`: push by digest (release mode only) and write one
    /// attested record per image. A scripted failure is one of awman-codex;
    /// the others are published all the same.
    fn materialize_images(&self, s: &mut Store, run: &mut Run) {
        let commit = run.info.head_sha.clone();
        let input = |k: &str| run.inputs.get(k).cloned().unwrap_or_default();
        let pushed = input("mode") == "release";
        let digest = |what: String| format!("sha256:{}", sha256(what.as_bytes()));
        let attested = |subject: &str| Attestation {
            subject_sha256: subject.into(),
            signer_workflow: format!("{}/.github/workflows/images.yml", s.repo),
            source_digest: commit.clone(),
            hosted: true,
        };
        let damage = s.script.images.missing.clone().unwrap_or_default();
        let mut attestations = Vec::new();
        let mut records = Vec::new();
        let mut pushes = Vec::new();
        let plan = plan_for(s, &commit);
        for i in plan["images"].as_array().cloned().unwrap_or_default() {
            let name = i["name"].as_str().unwrap_or_default().to_string();
            let one = input("image");
            if (!one.is_empty() && one != name) || (run.fail.is_some() && name == "awman-codex") {
                continue;
            }
            let repository = i["repository"].as_str().unwrap_or_default().to_string();
            let damaged = |kind: &str| name == "awman-codex" && damage == kind;
            let seed = format!("{name} {} {}", input("key"), run_seed(run));
            let index = digest(format!("index {seed}"));
            let platforms: BTreeMap<String, String> = i["platforms"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|p| (p.to_string(), digest(format!("{p} {seed}"))))
                .collect();
            if pushed && !damaged("digest") {
                pushes.push((repository.clone(), index.clone()));
                attestations.push((format!("{repository}@{index}"), attested(&index)));
            }
            let record = json!({"schema": 1, "mode": input("mode"), "name": name,
                "repository": repository, "version": input("version"),
                "commit": if damaged("commit") { "3".repeat(40) } else { commit.clone() },
                "agent": i["agent"],
                "agent_version": i["agent"].as_str().map(|_| "1.2.3"),
                "index": index, "platforms": platforms,
                "created": s.clock.to_rfc3339(), "pushed": pushed});
            let blob = self.dir.put_blob(record.to_string().as_bytes());
            if !damaged("attestation") {
                attestations.push((blob.clone(), attested(&blob)));
            }
            if !damaged("record") {
                records.push((name.clone(), blob));
            }
        }
        for (repository, index) in pushes {
            s.calls.push(format!("push-image {repository}@{index}"));
            s.packages
                .entry(repository)
                .or_default()
                .digests
                .insert(index);
        }
        s.attestations.extend(attestations);
        for (name, blob) in records {
            s.next_id += 1;
            s.artifacts.insert(
                s.next_id,
                Artifact {
                    name: format!("image-record-{name}"),
                    run_id: run.info.id,
                    files: BTreeMap::from([("image.json".into(), blob)]),
                    expired: false,
                },
            );
            run.artifacts.push(s.next_id);
        }
    }

    /// `images-tag.yml`: read the seal from the claim branch, hold it
    /// against the Git tag, and write the missing version tags.
    fn materialize_image_tags(&self, s: &mut Store, run: &Run) {
        if is_dry_run(&run.inputs) {
            return;
        }
        let version = run.inputs.get("version").cloned().unwrap_or_default();
        let Some(seal) = s
            .claims
            .get(&version)
            .and_then(|(_, files)| files.get("seal.json").cloned())
        else {
            return;
        };
        let expected = s
            .tags
            .get(&version)
            .and_then(|t| super::evidence::tag_seal(&t.message));
        if expected.as_deref() != Some(sha256(seal.as_bytes()).as_str()) {
            return;
        }
        let seal: super::evidence::Seal = serde_json::from_str(&seal).expect("sealed bytes");
        let late = run.inputs.get("late_image").filter(|n| !n.is_empty());
        let wanted: Vec<(String, String)> = match late {
            None => (seal.images.into_iter())
                .map(|i| (i.repository, i.index))
                .collect(),
            // The state branch names the digest, the seal allows the name.
            Some(name) => {
                let file = s.claims[&version]
                    .1
                    .get(&super::evidence::late_image_file(name));
                let late: Option<super::evidence::LateImage> =
                    file.map(|f| serde_json::from_str(f).expect("late image"));
                (late.into_iter())
                    .filter(|l| seal.images_left_out.iter().any(|o| o.name == l.name))
                    .map(|l| (l.repository, l.index))
                    .collect()
            }
        };
        for (repository, index) in wanted {
            let package = s.packages.entry(repository.clone()).or_default();
            if package.tags.contains_key(&version) || !package.digests.contains(&index) {
                continue;
            }
            package.tags.insert(version.clone(), index);
            s.calls.push(format!("tag-image {repository}:{version}"));
            if run.fail.as_deref() == Some("partial") {
                return;
            }
        }
    }

    fn materialize(&self, s: &mut Store, run: &mut Run) {
        match run.info.workflow.as_str() {
            "images.yml" => return self.materialize_images(s, run),
            "images-tag.yml" => return self.materialize_image_tags(s, run),
            _ => {}
        }
        let commit = run.info.head_sha.clone();
        let tree = s
            .source
            .commits
            .get(&commit)
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        let mut add = |s: &mut Store, name: String, files: BTreeMap<String, String>| {
            s.next_id += 1;
            let id = s.next_id;
            s.artifacts.insert(
                id,
                Artifact {
                    name,
                    run_id: run.info.id,
                    files,
                    expired: false,
                },
            );
            run.artifacts.push(id);
        };
        if run.info.workflow == "ci.yml" {
            let body = self.dir.put_blob(
                json!({"schema": 1, "gate": "release", "commit": commit})
                    .to_string()
                    .as_bytes(),
            );
            add(
                s,
                format!("gate-evidence-release-{commit}"),
                BTreeMap::from([("gate-evidence.json".into(), body)]),
            );
            return;
        }
        let asset = run.inputs.get("asset").cloned().unwrap_or_default();
        let missing = s.script.builds.get(&asset).and_then(|b| b.missing.clone());
        let bytes = format!(
            "binary {asset} {commit} {}",
            run.inputs.get("key").cloned().unwrap_or_default()
        );
        let asset_sha = self.dir.put_blob(bytes.as_bytes());
        let tests = [
            "artifact smoke::starts",
            "artifact entrypoints::help",
            "artifact switches::only_reduce",
        ];
        let mut smoke: Vec<Value> = tests
            .iter()
            .map(|t| json!({"test": t, "outcome": "passed"}))
            .collect();
        if missing.as_deref() == Some("smoke-test") {
            smoke.pop();
        }
        let build = json!({"schema": 1, "asset": asset, "sha256": asset_sha, "size": bytes.len(),
            "commit": commit, "tree": tree, "triple": "fake", "toolchain": "1.94.0", "runner_image": "fake-1",
            "smoke": {"expected": tests, "results": smoke}, "abi": {"ok": true}});
        let mut files = BTreeMap::from([(asset.clone(), asset_sha.clone())]);
        if missing.as_deref() != Some("build.json") {
            files.insert(
                "build.json".into(),
                self.dir
                    .put_blob(serde_json::to_vec(&build).unwrap().as_slice()),
            );
        }
        let signer = format!("{}/.github/workflows/release.yml", s.repo);
        s.attestations.insert(
            asset_sha.clone(),
            Attestation {
                subject_sha256: asset_sha,
                signer_workflow: signer.clone(),
                source_digest: commit.clone(),
                hosted: true,
            },
        );
        add(s, format!("release-asset-{asset}"), files);
        let plan = plan_for(s, &commit);
        let native = plan["native"].as_array().cloned().unwrap_or_default();
        for n in native.iter().filter(|n| n["asset"] == asset.as_str()) {
            let id = n["id"].as_str().unwrap_or("").to_string();
            let kit = fake_kit(n, &plan, &commit, &tree);
            let kit_sha = self.dir.put_blob(&kit);
            s.attestations.insert(
                kit_sha.clone(),
                Attestation {
                    subject_sha256: kit_sha.clone(),
                    signer_workflow: signer.clone(),
                    source_digest: commit.clone(),
                    hosted: true,
                },
            );
            add(
                s,
                format!("native-kit-{id}"),
                BTreeMap::from([(format!("native-kit-{id}.tar"), kit_sha)]),
            );
        }
    }
}

pub fn plan_for(s: &Store, commit: &str) -> Value {
    s.plans
        .get(commit)
        .or_else(|| s.plans.get("default"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// A kit with the same metadata/raw-inventory contract as the real producer.
pub fn fake_kit(native: &Value, plan: &Value, commit: &str, tree: &str) -> Vec<u8> {
    let exe = b"#!/bin/sh\nexit 2\n".to_vec();
    let expected =
        serde_json::to_vec(&fake_inventory(native["tests"].as_array().unwrap())).unwrap();
    let capabilities = serde_json::to_vec(&json!({"schema":1,"grants":crate::manifest::release_policy::native_grants(native["id"].as_str().unwrap()).unwrap()})).unwrap();
    let mut files = BTreeMap::from([
        ("bin/xtask", exe),
        ("expected.json", expected),
        ("capabilities.json", capabilities),
    ]);
    let mut digests: BTreeMap<_, _> = files.iter().map(|(p, b)| (*p, sha256(b))).collect();
    let fixtures = native["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            json!({
                "id":f["id"],"file":f["file"],"arch":f["arch"],"sha256":f["sha256"]
            })
        })
        .collect::<Vec<_>>();
    let previous = if native["previous_release"].is_null() {
        Value::Null
    } else {
        json!({
            "triple":native["triple"],"asset":native["previous_release"]["asset"],"sha256":native["previous_release"]["sha256"]
        })
    };
    let kit = serde_json::to_vec(
        &json!({"schema":1,"native_id":native["id"],"commit":commit,"tree":tree,
        "tests":native["tests"],"triple":native["triple"],"files":digests,
        "fixtures":fixtures,"previous_release":previous,"manifest_sha256":plan["manifest_sha256"],
        "plan_sha256":sha256(&plan_bytes(plan)),"policy_sha256":plan["policy_sha256"]}),
    )
    .unwrap();
    digests.insert("kit.json", sha256(&kit));
    files.insert("kit.json", kit);
    files.insert("digests.json", serde_json::to_vec(&digests).unwrap());
    let mut b = tar::Builder::new(Vec::new());
    for (name, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(if name.starts_with("bin/") {
            0o755
        } else {
            0o644
        });
        h.set_mtime(0);
        h.set_cksum();
        b.append_data(&mut h, name, body.as_slice()).unwrap();
    }
    b.into_inner().unwrap()
}

fn plan_bytes(plan: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(plan).unwrap();
    bytes.push(b'\n');
    bytes
}

fn fake_inventory(tests: &[Value]) -> Value {
    let mut suites = serde_json::Map::new();
    for test in tests {
        let (binary, name) = test.as_str().unwrap().split_once(' ').unwrap();
        let suite = suites
            .entry(binary)
            .or_insert_with(|| json!({"binary-id":binary,"testcases":{}}));
        suite["testcases"][name] = json!({"ignored":false,"filter-match":{"status":"matches"}});
    }
    json!({"rust-suites":suites})
}

impl Forge for DirForge {
    fn repo(&self) -> Step<RepoInfo> {
        around(&self.dir, "repo", || {
            let s = self.dir.load();
            Ok(RepoInfo {
                id: s.repo_id,
                full_name: s.repo,
                default_branch: s.default_branch,
                can_push: true,
            })
        })
    }

    fn get_ref(&self, name: &str) -> Step<Option<String>> {
        around(&self.dir, "get_ref", || {
            Ok(self.dir.load().refs.get(name).cloned())
        })
    }

    fn compare(&self, base: &str, head: &str) -> Step<Ancestry> {
        around(&self.dir, "compare", || {
            let s = self.dir.load();
            Ok(if base == head {
                Ancestry::Identical
            } else if is_ancestor(&s, base, head) {
                Ancestry::Ahead
            } else if is_ancestor(&s, head, base) {
                Ancestry::Behind
            } else {
                Ancestry::Diverged
            })
        })
    }

    fn push(&self, commit: &str, branch_ref: &str) -> Step<RefWrite> {
        around(&self.dir, "push", || {
            self.dir.with(|s| {
                s.calls.push(format!("push {branch_ref} {commit}"));
                match s.refs.get(branch_ref).cloned() {
                    Some(cur) if cur != commit && !is_ancestor(s, &cur, commit) => {
                        Ok(RefWrite::Rejected(Some(cur)))
                    }
                    _ => {
                        s.refs.insert(branch_ref.into(), commit.into());
                        Ok(RefWrite::Done(commit.into()))
                    }
                }
            })
        })
    }

    fn fast_forward(&self, branch_ref: &str, commit: &str) -> Step<RefWrite> {
        around(&self.dir, "fast_forward", || {
            self.dir.with(|s| {
                let cur = s.refs.get(branch_ref).cloned();
                match cur {
                    Some(c) if c == commit || is_ancestor(s, &c, commit) => {
                        s.calls.push(format!("fast-forward {branch_ref} {commit}"));
                        s.refs.insert(branch_ref.into(), commit.into());
                        Ok(RefWrite::Done(commit.into()))
                    }
                    other => Ok(RefWrite::Rejected(other)),
                }
            })
        })
    }

    fn delete_branch(&self, branch_ref: &str) -> Step {
        around(&self.dir, "delete_branch", || {
            self.dir.with(|s| {
                s.calls.push(format!("delete-branch {branch_ref}"));
                s.refs.remove(branch_ref);
            });
            Ok(())
        })
    }

    fn merge(&self, branch: &str, head: &str, message: &str) -> Step<Merge> {
        around(&self.dir, "merge", || {
            self.dir.with(|s| {
                let key = format!("heads/{branch}");
                let tip = s.refs.get(&key).cloned().unwrap_or_default();
                if tip == head || is_ancestor(s, head, &tip) {
                    return Ok(Merge::UpToDate);
                }
                if s.script.merge_conflict {
                    return Ok(Merge::Conflict);
                }
                let oid =
                    sha256(format!("merge {tip} {head} {message}").as_bytes())[..40].to_string();
                s.source.commits.insert(
                    oid.clone(),
                    Commit {
                        tree: format!("merged-{oid}"),
                        parents: vec![tip, head.into()],
                        files: BTreeMap::new(),
                    },
                );
                if let Some(policy) = s.script.merge_policy.clone() {
                    let mut p = plan_for(s, "default");
                    p["policy_sha256"] = policy.into();
                    s.plans.insert(oid.clone(), p);
                }
                s.refs.insert(key, oid.clone());
                s.calls.push(format!("merge {branch} {head}"));
                Ok(Merge::Merged(oid))
            })
        })
    }

    fn read_claim(&self, version: &str) -> Step<Option<Claim>> {
        around(&self.dir, "read_claim", || {
            let s = self.dir.load();
            Ok(s.claims.get(version).map(|(oid, files)| Claim {
                oid: oid.clone(),
                files: files
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into_bytes()))
                    .collect(),
            }))
        })
    }

    fn write_claim(
        &self,
        version: &str,
        parent: Option<&str>,
        files: &BTreeMap<String, Vec<u8>>,
        _m: &str,
    ) -> Step<RefWrite> {
        around(&self.dir, "write_claim", || {
            self.dir.with(|s| {
                let cur = s.claims.get(version).map(|(o, _)| o.clone());
                if cur.as_deref() != parent {
                    return Ok(RefWrite::Rejected(cur));
                }
                let text: BTreeMap<String, String> = files
                    .iter()
                    .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v).into_owned()))
                    .collect();
                let oid = sha256(format!("{parent:?}{text:?}").as_bytes())[..40].to_string();
                s.claims.insert(version.into(), (oid.clone(), text));
                s.calls.push(format!(
                    "claim {version} {}",
                    if parent.is_some() { "update" } else { "create" }
                ));
                Ok(RefWrite::Done(oid))
            })
        })
    }

    fn delete_claim(&self, version: &str) -> Step {
        around(&self.dir, "delete_claim", || {
            self.dir.with(|s| s.claims.remove(version));
            Ok(())
        })
    }

    fn workflow_revision(&self, workflow: &str, git_ref: &str) -> Step<Option<String>> {
        around(&self.dir, "workflow_revision", || {
            let s = self.dir.load();
            let known =
                resolve_ref(&s, git_ref).is_some() || s.source.commits.contains_key(git_ref);
            Ok((known && s.workflows.contains_key(workflow)).then(|| sha256(workflow.as_bytes())))
        })
    }

    fn workflow_active(&self, workflow: &str) -> Step<bool> {
        around(&self.dir, "workflow_active", || {
            Ok(self
                .dir
                .load()
                .workflows
                .get(workflow)
                .copied()
                .unwrap_or(false))
        })
    }

    fn dispatch(&self, workflow: &str, git_ref: &str, inputs: &BTreeMap<String, String>) -> Step {
        let dry_run = is_dry_run(inputs);
        let modelled = if dry_run {
            IMAGES_TAG_DRY_RUN
        } else {
            workflow
        };
        around(&self.dir, &format!("dispatch:{modelled}"), || {
            self.dir.with(|s| {
                if s.script.reject_dispatch.as_deref() == Some(modelled) {
                    return Err(Stop::new(
                        "workflow-rejected",
                        format!("{workflow}: Unexpected inputs provided (HTTP 422)"),
                    ));
                }
                let Some(head) = resolve_ref(s, git_ref) else {
                    return Err(Stop::new(
                        "workflow-missing",
                        format!("no ref {git_ref} for {workflow}"),
                    ));
                };
                s.next_id += 1;
                let id = s.next_id;
                let input = |k: &str| inputs.get(k).cloned().unwrap_or_default();
                let (asset, version, k) = (input("asset"), input("version"), input("key"));
                let script = run_script(&s.script, modelled, &asset);
                let title = match workflow {
                    "ci.yml" => format!("CI {} {k}", input("gate")),
                    "images.yml" => format!("images {} {version} {k}", input("mode")),
                    "images-tag.yml" => format!("images-tag {version} {k}"),
                    _ => format!("release {version} {asset} {k}"),
                };
                // Each tagging dispatch is a new run; everything else has
                // one run with numbered attempts.
                let nth = if workflow == "images-tag.yml" {
                    let earlier =
                        |r: &&Run| r.info.workflow == workflow && is_dry_run(&r.inputs) == dry_run;
                    s.runs.iter().filter(earlier).count() as u32 + 1
                } else {
                    1
                };
                let verb = if dry_run { "dry-run" } else { "dispatch" };
                s.calls.push(format!("{verb} {workflow} {title}"));
                let now = s.clock;
                s.runs.push(Run {
                    info: RunInfo {
                        id,
                        workflow: workflow.into(),
                        title,
                        head_sha: head,
                        event: "workflow_dispatch".into(),
                        status: "queued".into(),
                        conclusion: None,
                        attempt: 1,
                        created: now,
                        updated: now,
                    },
                    inputs: inputs.clone(),
                    attempt_started: now,
                    queue_s: script.queue_s,
                    run_s: script.run_s,
                    fail: script.fail.get(&nth).cloned(),
                    materialized: false,
                    artifacts: vec![],
                    timing_history: BTreeMap::new(),
                });
                Ok(())
            })
        })
    }

    fn runs(&self, workflow: &str, head_sha: &str) -> Step<Vec<RunInfo>> {
        around(&self.dir, "runs", || {
            self.dir.with(|s| {
                let ids: Vec<u64> = s
                    .runs
                    .iter()
                    .filter(|r| r.info.workflow == workflow && r.info.head_sha == head_sha)
                    .map(|r| r.info.id)
                    .collect();
                ids.iter().for_each(|id| self.refresh(s, *id));
                Ok(s.runs
                    .iter()
                    .filter(|r| ids.contains(&r.info.id))
                    .map(|r| r.info.clone())
                    .collect())
            })
        })
    }

    fn run(&self, id: u64) -> Step<RunInfo> {
        around(&self.dir, "run", || {
            self.dir.with(|s| {
                self.refresh(s, id);
                s.runs
                    .iter()
                    .find(|r| r.info.id == id)
                    .map(|r| r.info.clone())
                    .ok_or_else(|| Stop::new("ci-unavailable", format!("run {id} not found")))
            })
        })
    }

    fn progress_snapshot(&self, id: u64) -> Option<(RunInfo, Vec<JobInfo>)> {
        let store = self.dir.load();
        let run = store.runs.iter().find(|r| r.info.id == id)?;
        let jobs: Vec<String> = if run.info.workflow == "ci.yml" {
            vec!["test (linux-x64-default)".into(), "gate".into()]
        } else if run.info.workflow == "images.yml" {
            image_jobs(None).into_iter().map(|j| j.name).collect()
        } else {
            vec!["produce".into(), "validate".into()]
        };
        let jobs = jobs
            .into_iter()
            .enumerate()
            .map(|(i, name)| JobInfo {
                id: modelled_job_id(id, run.info.attempt, i),
                name,
                status: run.info.status.clone(),
                conclusion: run.info.conclusion.clone(),
                attempt: run.info.attempt,
                created_at: Some(run.attempt_started),
                started_at: (run.info.status == "in_progress").then_some(
                    run.attempt_started + awman_time::Duration::seconds(run.queue_s as i64),
                ),
                runner_id: (run.info.status == "in_progress").then_some(1),
                failed_steps: vec![],
                active_step: (run.info.status == "in_progress").then(|| {
                    if i == 0 {
                        "Build asset"
                    } else {
                        "Validate asset"
                    }
                    .into()
                }),
            })
            .collect();
        Some((run.info.clone(), jobs))
    }

    fn jobs(&self, run_id: u64) -> Step<Vec<JobInfo>> {
        around(&self.dir, "jobs", || {
            self.dir.with(|s| {
                self.refresh(s, run_id);
                let r = s
                    .runs
                    .iter()
                    .find(|r| r.info.id == run_id)
                    .cloned()
                    .unwrap_or_default();
                if r.info.workflow == "images.yml" {
                    return Ok(image_job_infos(&r));
                }
                let names: &[&str] = if r.info.workflow == "ci.yml" {
                    &["test (linux-x64-default)", "gate"]
                } else {
                    &["produce", "validate"]
                };
                Ok(names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| {
                        let failed_here = r.info.status == "completed"
                            && r.fail.is_some()
                            && i == names.len() - 1;
                        JobInfo {
                            id: modelled_job_id(run_id, r.info.attempt, i),
                            name: n.to_string(),
                            status: r.info.status.clone(),
                            conclusion: if r.info.status != "completed" {
                                None
                            } else if failed_here {
                                Some("failure".into())
                            } else {
                                Some("success".into())
                            },
                            attempt: r.info.attempt,
                            created_at: Some(r.attempt_started),
                            started_at: (r.info.status == "in_progress").then_some(
                                r.attempt_started + awman_time::Duration::seconds(r.queue_s as i64),
                            ),
                            runner_id: (r.info.status == "in_progress").then_some(1),
                            failed_steps: match (failed_here, r.fail.as_deref()) {
                                (true, Some("product")) => vec!["Run tests".into()],
                                // An artifact upload that failed after the
                                // job's own work succeeded.
                                (true, Some("transport")) => {
                                    vec!["Validated release asset".into()]
                                }
                                _ => vec![],
                            },
                            active_step: (r.info.status == "in_progress").then(|| {
                                if i == 0 {
                                    "Build asset"
                                } else {
                                    "Validate asset"
                                }
                                .into()
                            }),
                        }
                    })
                    .collect())
            })
        })
    }

    fn job_timings(&self, run_id: u64, run_attempt: u32) -> anyhow::Result<Vec<JobTiming>> {
        // Read-only telemetry is outside fault/call accounting, just like
        // progress_snapshot. It never advances the scripted release world.
        let state = self.dir.load();
        let run = state
            .runs
            .iter()
            .find(|r| r.info.id == run_id)
            .ok_or_else(|| anyhow::anyhow!("run timing unavailable"))?;
        if run_attempt == run.info.attempt {
            anyhow::ensure!(run.info.completed(), "run timing not terminal");
            Ok(modelled_jobs(run))
        } else {
            run.timing_history
                .get(&run_attempt)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("prior attempt timing unavailable"))
        }
    }

    fn rerun_failed(&self, run_id: u64) -> Step {
        around(&self.dir, "rerun_failed", || {
            self.dir.with(|s| {
                let now = s.clock;
                let script = s.script.clone();
                if let Some(r) = s.runs.iter_mut().find(|r| r.info.id == run_id) {
                    r.timing_history.insert(r.info.attempt, modelled_jobs(r));
                    r.info.attempt += 1;
                    r.attempt_started = now;
                    let asset = r.inputs.get("asset").map(String::as_str).unwrap_or("");
                    let sc = run_script(&script, &r.info.workflow, asset);
                    r.fail = sc.fail.get(&r.info.attempt).cloned();
                    r.queue_s = sc.queue_s;
                    r.run_s = sc.run_s;
                    s.calls
                        .push(format!("rerun {run_id} attempt {}", r.info.attempt));
                }
                Ok(())
            })
        })
    }

    fn cancel(&self, run_id: u64) -> Step {
        around(&self.dir, "cancel", || {
            self.dir.call(format!("cancel {run_id}"));
            Ok(())
        })
    }

    fn artifacts(&self, run_id: u64) -> Step<Vec<ArtifactInfo>> {
        around(&self.dir, "artifacts", || {
            self.dir.with(|s| {
                self.refresh(s, run_id);
                Ok(s.artifacts
                    .iter()
                    .filter(|(_, a)| a.run_id == run_id)
                    .map(|(id, a)| ArtifactInfo {
                        id: *id,
                        name: a.name.clone(),
                        digest: Some(sha256(format!("{:?}", a.files).as_bytes())),
                        expired: a.expired,
                        size: 1,
                    })
                    .collect())
            })
        })
    }

    fn download_artifact(&self, _run_id: u64, artifact: &ArtifactInfo, dest: &Path) -> Step {
        around(&self.dir, "download_artifact", || {
            let s = self.dir.load();
            let a = s.artifacts.get(&artifact.id).ok_or_else(|| {
                Stop::new(
                    "retained-bytes-missing",
                    format!("artifact {} is gone", artifact.name),
                )
            })?;
            if a.expired {
                return Err(Stop::new(
                    "retained-bytes-missing",
                    format!("artifact {} expired", artifact.name),
                ));
            }
            std::fs::create_dir_all(dest).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
            for (name, blob) in &a.files {
                std::fs::write(dest.join(name), self.dir.blob(blob))
                    .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
            }
            Ok(())
        })
    }

    fn verify_attestation(
        &self,
        file: &Path,
        signer_workflow: &str,
        source_digest: &str,
    ) -> Step<Attestation> {
        around(&self.dir, "verify_attestation", || {
            let s = self.dir.load();
            let sha = sha256_file(file)?;
            match s.attestations.get(&sha) {
                Some(a)
                    if a.source_digest == source_digest
                        && a.signer_workflow.ends_with(&format!("/{signer_workflow}"))
                        && a.hosted =>
                {
                    Ok(a.clone())
                }
                _ => Err(Stop::new(
                    "attestation-invalid",
                    format!("{}: no matching hosted attestation", file.display()),
                )),
            }
        })
    }

    fn image_package(&self, repository: &str) -> Step<bool> {
        around(&self.dir, "image_package", || {
            let s = self.dir.load();
            Ok(s.packages
                .get(repository)
                .is_some_and(|p| p.public && !p.tags.is_empty()))
        })
    }

    fn image_digest(&self, repository: &str, reference: &str) -> Step<Option<String>> {
        around(&self.dir, "image_digest", || {
            // A finished tagging run has written its tags whether or not
            // anyone asked for its state.
            let s = self.dir.with(|s| {
                let runs = s.runs.iter();
                let tagging: Vec<u64> = runs
                    .filter(|r| r.info.workflow == "images-tag.yml" && !r.info.completed())
                    .map(|r| r.info.id)
                    .collect();
                for id in tagging {
                    self.refresh(s, id);
                }
                s.clone()
            });
            let Some(p) = s.packages.get(repository).filter(|p| p.public) else {
                return Ok(None);
            };
            Ok(if reference.starts_with("sha256:") {
                p.digests.get(reference).cloned()
            } else {
                p.tags.get(reference).cloned()
            })
        })
    }

    fn verify_image_attestation(
        &self,
        repository: &str,
        index: &str,
        signer_workflow: &str,
        source_digest: &str,
    ) -> Step {
        around(&self.dir, "verify_image_attestation", || {
            let subject = format!("{repository}@{index}");
            match self.dir.load().attestations.get(&subject) {
                Some(a)
                    if a.source_digest == source_digest
                        && a.signer_workflow.ends_with(&format!("/{signer_workflow}")) =>
                {
                    Ok(())
                }
                _ => Err(Stop::new(
                    "attestation-invalid",
                    format!("{subject}: no matching hosted attestation"),
                )),
            }
        })
    }

    fn releases(&self) -> Step<Vec<ReleaseInfo>> {
        around(&self.dir, "releases", || Ok(self.dir.load().releases))
    }

    fn create_draft(&self, tag: &str, name: &str, target: &str, body: &str) -> Step<ReleaseInfo> {
        around(&self.dir, "create_draft", || {
            self.dir.with(|s| {
                s.next_id += 1;
                let r = ReleaseInfo {
                    id: s.next_id,
                    tag: tag.into(),
                    name: name.into(),
                    draft: true,
                    target: target.into(),
                    body: body.into(),
                    assets: vec![],
                };
                s.releases.push(r.clone());
                s.calls.push(format!("create-draft {name}"));
                Ok(r)
            })
        })
    }

    fn upload_asset(&self, release_id: u64, name: &str, file: &Path) -> Step<AssetInfo> {
        let effect = self.dir.fault("upload_asset");
        if effect.as_deref() == Some("error") {
            return Err(transient("upload_asset"));
        }
        let bytes = std::fs::read(file).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        // A bounded transfer stopped at its deadline (`GhForge` transfer
        // policy): the modelled clock pays the whole deadline and the remote
        // outcome is unknown. `timeout` committed nothing; `timeout-stub`
        // left an owned incomplete asset on the draft.
        if let Some(timeout) = effect.as_deref().filter(|e| e.starts_with("timeout")) {
            let deadline = MODELLED_TRANSFER_SECONDS;
            self.dir.with(|s| {
                s.clock += awman_time::Duration::seconds(deadline as i64);
                s.calls.push(format!("upload-timeout {name}"));
            });
            if timeout == "timeout-stub" {
                self.dir.with(|s| {
                    s.next_id += 1;
                    let id = s.next_id;
                    if let Some(r) = s.releases.iter_mut().find(|r| r.id == release_id) {
                        r.assets.push(AssetInfo {
                            id,
                            name: name.into(),
                            size: bytes.len() as u64,
                            state: "starter".into(),
                            digest: None,
                            url: String::new(),
                        });
                    }
                });
            }
            return Err(Stop::new(
                "network",
                format!(
                    "{name}: upload of {} bytes stopped at the {deadline} s transfer deadline after {deadline}.0 s; remote outcome unknown, read back before any retry",
                    bytes.len()
                ),
            ));
        }
        let blob = self.dir.put_blob(&bytes);
        let stub = effect.as_deref() == Some("stub");
        let info = self.dir.with(|s| {
            s.next_id += 1;
            let tag = s
                .releases
                .iter()
                .find(|r| r.id == release_id)
                .map(|r| r.tag.clone())
                .unwrap_or_default();
            let a = AssetInfo {
                id: s.next_id,
                name: name.into(),
                size: bytes.len() as u64,
                state: if stub {
                    "starter".into()
                } else {
                    "uploaded".into()
                },
                digest: (!stub).then(|| sha256(&bytes)),
                url: format!(
                    "https://github.com/{}/releases/download/{tag}/{name}",
                    s.repo
                ),
            };
            s.asset_blobs.insert(a.id, blob);
            if let Some(r) = s.releases.iter_mut().find(|r| r.id == release_id) {
                r.assets.push(a.clone());
            }
            s.calls.push(format!("upload {name}"));
            a
        });
        match effect.as_deref() {
            Some("error-after-commit") | Some("stub") => Err(transient("upload_asset")),
            Some("crash-after-commit") => Err(killed("upload_asset")),
            _ => Ok(info),
        }
    }

    fn delete_asset(&self, asset_id: u64) -> Step {
        around(&self.dir, "delete_asset", || {
            self.dir.with(|s| {
                for r in &mut s.releases {
                    r.assets.retain(|a| a.id != asset_id);
                }
                s.calls.push(format!("delete-asset {asset_id}"));
            });
            Ok(())
        })
    }

    fn download_asset(&self, asset_id: u64, dest: &Path) -> Step {
        let effect = self.dir.fault("download_asset");
        if effect.as_deref() == Some("error") {
            return Err(transient("download_asset"));
        }
        let s = self.dir.load();
        let mut bytes = s
            .asset_blobs
            .get(&asset_id)
            .map(|b| self.dir.blob(b))
            .unwrap_or_default();
        if effect.as_deref() == Some("mismatch") {
            bytes.extend_from_slice(b"tampered");
        }
        std::fs::write(dest, bytes).map_err(|e| Stop::new("state-corrupt", e.to_string()))
    }

    fn publish(&self, release_id: u64) -> Step {
        around(&self.dir, "publish", || {
            self.dir.with(|s| {
                if let Some(r) = s.releases.iter_mut().find(|r| r.id == release_id) {
                    r.draft = false;
                }
                s.calls.push(format!("publish {release_id}"));
            });
            Ok(())
        })
        .map_err(|e| {
            if e.code == "network" {
                Stop::new("publish-failed", e.message)
            } else {
                e
            }
        })
    }

    fn delete_release(&self, release_id: u64) -> Step {
        around(&self.dir, "delete_release", || {
            self.dir.with(|s| {
                s.releases.retain(|r| r.id != release_id);
                s.calls.push(format!("delete-release {release_id}"));
            });
            Ok(())
        })
    }

    fn tag(&self, name: &str) -> Step<Option<TagInfo>> {
        around(&self.dir, "tag", || {
            Ok(self.dir.load().tags.get(name).cloned())
        })
    }

    fn create_tag(&self, name: &str, commit: &str, message: &str) -> Step<RefWrite> {
        around(&self.dir, "create_tag", || {
            self.dir.with(|s| {
                if s.tags.contains_key(name) {
                    return Ok(RefWrite::Rejected(
                        s.tags.get(name).map(|t| t.commit.clone()),
                    ));
                }
                s.tags.insert(
                    name.into(),
                    TagInfo {
                        commit: commit.into(),
                        annotated: true,
                        message: message.into(),
                    },
                );
                s.calls.push(format!("tag {name} {commit}"));
                Ok(RefWrite::Done(commit.into()))
            })
        })
    }

    fn download_public(&self, url: &str, dest: &Path) -> Step {
        let effect = self.dir.fault("download_public");
        if effect.as_deref() == Some("error") {
            return Err(Stop::new(
                "verify-unavailable",
                format!("{url}: injected transient failure"),
            ));
        }
        let s = self.dir.load();
        let blob = s.public.get(url).cloned().or_else(|| {
            s.releases
                .iter()
                .filter(|r| !r.draft)
                .flat_map(|r| r.assets.iter())
                .find(|a| a.url == url)
                .and_then(|a| s.asset_blobs.get(&a.id).cloned())
        });
        let Some(blob) = blob else {
            return Err(Stop::new(
                "verify-unavailable",
                format!("{url} is not publicly available"),
            ));
        };
        let mut bytes = self.dir.blob(&blob);
        if effect.as_deref() == Some("mismatch") {
            bytes.extend_from_slice(b"tampered");
        }
        self.dir.call(format!("download-public {url}"));
        std::fs::write(dest, bytes).map_err(|e| Stop::new("state-corrupt", e.to_string()))
    }

    fn blocking_rules(&self, _branch: &str, _tag: &str) -> Step<Vec<String>> {
        around(&self.dir, "blocking_rules", || Ok(self.dir.load().rules))
    }

    fn latest_run(&self, workflow: &str, _branch: &str) -> Step<Option<RunInfo>> {
        around(&self.dir, "latest_run", || {
            Ok(self
                .dir
                .load()
                .runs
                .iter()
                .filter(|r| r.info.workflow == workflow)
                .max_by_key(|r| r.info.id)
                .map(|r| r.info.clone()))
        })
    }

    fn checkpoint(&self, op: &str) -> Step {
        around(&self.dir, &format!("checkpoint:{op}"), || Ok(()))
    }
}

// ── source, tools, clock, prompt ─────────────────────────────────────────────

pub struct FakeSource {
    pub dir: Dir,
}

impl Source for FakeSource {
    fn origin_repo(&self) -> Step<String> {
        Ok(self.dir.load().source.origin)
    }
    fn head(&self) -> Step<Head> {
        let s = self.dir.load().source;
        Ok(Head {
            commit: s.head,
            branch: s.branch,
            clean: s.clean,
        })
    }
    fn tree(&self, commit: &str) -> Step<String> {
        self.dir
            .load()
            .source
            .commits
            .get(commit)
            .map(|c| c.tree.clone())
            .ok_or_else(|| Stop::new("state-corrupt", format!("unknown commit {commit}")))
    }
    fn file_at(&self, commit: &str, path: &str) -> Step<Option<Vec<u8>>> {
        Ok(self
            .dir
            .load()
            .source
            .commits
            .get(commit)
            .and_then(|c| c.files.get(path))
            .map(|t| t.clone().into_bytes()))
    }
    fn fetch(&self, branch: &str) -> Step<String> {
        around(&self.dir, "fetch", || {
            self.dir.with(|s| {
                let tip = s
                    .refs
                    .get(&format!("heads/{branch}"))
                    .cloned()
                    .ok_or_else(|| Stop::new("network", format!("origin has no {branch}")))?;
                s.source.remote_only.remove(&tip);
                Ok(tip)
            })
        })
    }
    fn is_ancestor(&self, ancestor: &str, commit: &str) -> Step<bool> {
        Ok(is_ancestor(&self.dir.load(), ancestor, commit))
    }
    fn checkout(&self, commit: &str, dir: &Path) -> Step<PathBuf> {
        if self.dir.load().source.remote_only.contains(commit) {
            return Err(Stop::new(
                "state-corrupt",
                format!("git worktree add {commit}: not a local object (not fetched)"),
            ));
        }
        std::fs::create_dir_all(dir).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        std::fs::write(dir.join(".commit"), commit)
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        Ok(dir.to_path_buf())
    }
    fn remove_checkout(&self, dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }
    fn config_get(&self, key: &str) -> Option<String> {
        self.dir.load().source.config.get(key).cloned()
    }
    fn config_set(&self, key: &str, value: &str) {
        self.dir
            .with(|s| s.source.config.insert(key.into(), value.into()));
    }
}

pub struct FakeTools {
    pub dir: Dir,
}

impl Tools for FakeTools {
    fn release_plan(&self, root: &Path) -> Step<Vec<u8>> {
        let commit = std::fs::read_to_string(root.join(".commit")).unwrap_or_default();
        let plan = plan_for(&self.dir.load(), &commit);
        if plan.is_null() {
            return Err(Stop::new("manifest-stale", "no release plan in the world"));
        }
        Ok(plan_bytes(&plan))
    }

    fn verify_ci(
        &self,
        _root: &Path,
        plan: &Path,
        _repo: &str,
        run_id: u64,
        out: &Path,
    ) -> Step<(i32, Vec<u8>)> {
        // A controller-side defect (missing or broken in-process verifier
        // dependency): the hosted evidence is untouched, so a controller-only
        // repair resumes on the same exact-commit run.
        if self.dir.fault("verify_ci").as_deref() == Some("tool-missing") {
            self.dir.call(format!("verify-ci-failed {run_id}"));
            return Err(Stop::new(
                "tool-missing",
                "controller verifier dependency is missing (injected controller defect)",
            ));
        }
        self.dir.call(format!("verify-ci {run_id}"));
        let s = self.dir.load();
        let r = s
            .runs
            .iter()
            .find(|r| r.info.id == run_id)
            .cloned()
            .unwrap_or_default();
        let plan_bytes = std::fs::read(plan).unwrap_or_default();
        let p: Value = serde_json::from_slice(&plan_bytes).unwrap_or(Value::Null);
        let tree = s
            .source
            .commits
            .get(&r.info.head_sha)
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        let ok = r.info.conclusion.as_deref() == Some("success");
        let v = json!({"schema": 1, "outcome": if ok { "passed" } else { "failed" },
            "reason_code": if ok { Value::Null } else { "ci-failed".into() },
            "repository_id": s.repo_id, "run_id": run_id, "run_attempt": r.info.attempt,
            "commit": r.info.head_sha, "tree": tree, "manifest_sha256": p["manifest_sha256"],
            "plan_sha256": sha256(&plan_bytes), "policy_sha256": p["policy_sha256"],
            "workflow": {"path": ".github/workflows/ci.yml", "revision": sha256(b"ci.yml")},
            "cells": [{"suite": "unit-awman", "build": "linux-x64-default", "tests": ["t"], "job_id": run_id * 10, "attempt": r.info.attempt}],
            "artifacts": [{"id": r.artifacts.first().copied().unwrap_or(0)}]});
        let bytes = serde_json::to_vec_pretty(&v).unwrap();
        std::fs::write(out, &bytes).map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        Ok((if ok { 0 } else { 1 }, bytes))
    }
}

pub struct VirtualClock {
    pub dir: Dir,
}

impl Clock for VirtualClock {
    fn now(&self) -> DateTime<Utc> {
        self.dir.load().clock
    }
    fn sleep(&self, seconds: u64) {
        std::thread::yield_now();
        self.dir
            .with(|s| s.clock += awman_time::Duration::seconds(seconds as i64));
    }
}

pub struct ScriptPrompt {
    pub dir: Dir,
}

impl Prompt for ScriptPrompt {
    fn mode(&self) -> &'static str {
        "scripted"
    }
    fn confirm(&self, summary: &str) -> bool {
        std::fs::write(self.dir.path.join("last-summary.txt"), summary).ok();
        self.dir.with(|s| {
            s.calls.push("confirm".into());
            s.script.confirm
        })
    }
}

// ── native hosts ─────────────────────────────────────────────────────────────

pub struct FakeHosts {
    pub dir: Dir,
    /// Identifies this controller invocation; a lease with another token
    /// is an orphan of a killed driver.
    pub token: String,
}

#[allow(private_interfaces)]
impl Hosts for FakeHosts {
    fn host(&self, plan: &NativePlan, linux_host: Option<&str>) -> Step<Box<dyn NativeHost>> {
        let destination = if plan.host == "ssh" {
            linux_host.map(str::to_string).ok_or_else(|| {
                Stop::new(
                    "linux-host-missing",
                    format!("{} needs LINUX_HOST", plan.id),
                )
            })?
        } else {
            "local".into()
        };
        Ok(Box::new(FakeHost {
            dir: self.dir.clone(),
            destination,
            token: self.token.clone(),
        }))
    }
}

pub struct FakeHost {
    pub dir: Dir,
    pub destination: String,
    pub token: String,
}

impl NativeHost for FakeHost {
    fn cancel(&self, job: &NativeJob, _world: &World) -> Step {
        self.dir.call(format!("native-cancel {}", job.plan.id));
        for name in ["lease.json", "intent.json"] {
            let _ = std::fs::remove_file(job.out_dir.join(name));
        }
        Ok(())
    }
    fn describe(&self) -> String {
        self.destination.clone()
    }

    fn probe(&self, plan: &NativePlan) -> Step {
        let s = self.dir.load();
        if self.destination == "local" {
            if let Some(why) = s.script.mac_unavailable {
                return Err(Stop::new("mac-host", why));
            }
            return Ok(());
        }
        if s.script.unreachable.contains(&self.destination) {
            return Err(Stop::new(
                "linux-host-unreachable",
                format!("ssh {} timed out after 8 s", self.destination),
            ));
        }
        self.dir
            .call(format!("probe {} {}", self.destination, plan.id));
        Ok(())
    }

    fn start(&self, job: &NativeJob, world: &World) -> Step<super::native::Launch> {
        use super::native::{CheckStage, Launch};
        let id = &job.plan.id;
        if super::native::durable(job).is_some() {
            return Ok(Launch::Started);
        }
        let lease = job.out_dir.join("lease.json");
        if let Ok(l) = read_json::<Value>(&lease) {
            if l["token"] == self.token.as_str() {
                return Ok(Launch::Started);
            }
        }
        if lease.exists() {
            // A previous driver died mid-run: its orphan is owned (recorded
            // identity), so it is stopped and only this check reruns.
            self.dir.call(format!("native-orphan-stopped {id}"));
            let _ = std::fs::remove_file(&lease);
        }
        let s = self.dir.load();
        if self.destination != "local" && s.script.unreachable.contains(&self.destination) {
            return Err(Stop::new(
                "linux-host-unreachable",
                format!("ssh {} timed out after 8 s", self.destination),
            ));
        }
        let script = s.script.native.get(id).cloned().unwrap_or_default();
        // Modelled staging (WI 0140 §2.6): `stage_s` virtual seconds, and a
        // held upload stays in Staging until the test creates the release
        // marker. The collector must keep working meanwhile.
        if script.stage_s > 0 || script.hold_upload {
            let staging = job.out_dir.join("fake-staging.json");
            let until = match read_json::<Value>(&staging) {
                Ok(v) => v["until"]
                    .as_str()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&Utc))
                    .unwrap_or_default(),
                Err(_) => {
                    let until =
                        world.clock.now() + awman_time::Duration::seconds(script.stage_s as i64);
                    write_json(&staging, &json!({"until": until.to_rfc3339()}))?;
                    self.dir
                        .call(format!("native-stage {id} on {}", self.destination));
                    until
                }
            };
            let held =
                script.hold_upload && !self.dir.path.join(upload_release_marker(id)).exists();
            if held || world.clock.now() < until {
                return Ok(Launch::Pending(
                    CheckStage::Staging,
                    if held {
                        "upload held"
                    } else {
                        "modelled upload"
                    }
                    .into(),
                ));
            }
            let _ = std::fs::remove_file(&staging);
        }
        let run_s = script.run_s;
        let done = world.clock.now() + awman_time::Duration::seconds(run_s as i64);
        std::fs::write(
            &lease,
            json!({"allocation": "fake", "token": self.token, "done": done.to_rfc3339()})
                .to_string(),
        )
        .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        self.dir
            .call(format!("native-run {id} on {}", self.destination));
        Ok(Launch::Started)
    }

    fn stage(&self, job: &NativeJob) -> Option<(super::native::CheckStage, String)> {
        use super::native::CheckStage;
        if job.out_dir.join("fake-staging.json").exists() {
            Some((CheckStage::Staging, "modelled upload".into()))
        } else if job.out_dir.join("lease.json").exists() {
            Some((
                CheckStage::Running,
                format!("running on {}", self.destination),
            ))
        } else {
            None
        }
    }

    fn poll(&self, job: &NativeJob, world: &World) -> Step<Option<(PathBuf, i32)>> {
        let id = &job.plan.id;
        if let Some(done) = super::native::durable(job) {
            return Ok(Some(done));
        }
        let lease = job.out_dir.join("lease.json");
        let l: Value = read_json(&lease)
            .map_err(|_| Stop::new("native-blocked", format!("{id} has no running check")))?;
        let done = l["done"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_default();
        if world.clock.now() < done {
            return Ok(None);
        }
        match self.dir.fault(&format!("native_run:{id}")).as_deref() {
            Some("crash") => return Err(Stop::new("killed", format!("driver killed during {id}"))),
            Some("error") => {
                let _ = std::fs::remove_file(&lease);
                return Err(Stop::new(
                    "linux-host-unreachable",
                    format!("connection to {} lost during {id}", self.destination),
                ));
            }
            _ => {}
        }
        let script = self
            .dir
            .load()
            .script
            .native
            .get(id)
            .cloned()
            .unwrap_or_default();
        let outcome = script.outcome.unwrap_or_else(|| "passed".into());
        let mut tests: Vec<Value> = job.plan.tests.iter().map(|t| json!({"id": t, "outcome": if outcome == "failed" { "failed" } else { "passed" }, "duration_ms": 1})).collect();
        if script.omit_test {
            tests.pop();
        }
        let exit = match outcome.as_str() {
            "passed" => 0,
            "failed" => 1,
            _ => 2,
        };
        let kit: Value = read_json(&job.kit_dir.join("kit.json"))?;
        let expected = fake_inventory(&job.plan.tests.iter().map(|t| json!(t)).collect::<Vec<_>>());
        write_json(&job.out_dir.join("expected.json"), &expected)?;
        let mut xml = String::from("<testsuites><testsuite>");
        for t in &tests {
            let (class, name) = t["id"].as_str().unwrap().split_once(' ').unwrap();
            xml.push_str(&format!(
                "<testcase classname=\"{class}\" name=\"{name}\" time=\"0.001\"/>"
            ));
        }
        xml.push_str("</testsuite></testsuites>");
        std::fs::write(job.out_dir.join("junit.xml"), xml).map_err(anyhow::Error::from)?;
        std::fs::write(job.out_dir.join("runner.log"), "fake native execution\n")
            .map_err(anyhow::Error::from)?;
        let mut body = json!({"schema": 1, "native_id": id, "commit": job.commit, "tree": job.tree,
            "artifact_sha256": job.asset_sha256, "kit_sha256": job.kit_sha256, "outcome": outcome,
            "reason": script.reason_code.as_ref().map(|c| format!("injected {c}")), "reason_code": script.reason_code,
            "tests": tests, "host": {"os": if job.plan.host == "local" {"macos"} else {"linux"}, "os_build": "fake-1", "arch": if job.plan.host == "local" {"aarch64"} else {"x86_64"}},
            "manifest_sha256":job.manifest_sha256,"plan_sha256":job.plan_sha256,"policy_sha256":job.policy_sha256,
            "fixtures":kit["fixtures"],"previous_release":kit["previous_release"],"command_exit":exit,
            "env_contract_sha256":sha256_file(&job.kit_dir.join("capabilities.json"))?,
            "expected_inventory_sha256":sha256_file(&job.out_dir.join("expected.json"))?,
            "junit_sha256":sha256_file(&job.out_dir.join("junit.xml"))?,
            "runner_log_sha256":sha256_file(&job.out_dir.join("runner.log"))?,
            "started": world.clock.now().to_rfc3339(), "finished": world.clock.now().to_rfc3339()});
        if [
            crate::manifest::release_policy::APPLE_NATIVE,
            crate::manifest::release_policy::DOCKER_NATIVE,
        ]
        .contains(&id.as_str())
        {
            super::native::fake::native(job, &mut body)?;
        }
        let result = job.out_dir.join("result.json");
        super::native::telemetry::modelled_native(job, world.clock.now(), outcome == "passed");
        std::fs::write(&result, serde_json::to_vec_pretty(&body).unwrap())
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        std::fs::write(job.out_dir.join("exit"), exit.to_string())
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?;
        let _ = std::fs::remove_file(&lease);
        Ok(Some((result, exit)))
    }
}

/// Assemble a `World` over a world directory.
pub fn world(path: &Path, interrupted: std::sync::Arc<std::sync::atomic::AtomicBool>) -> World {
    let dir = Dir {
        path: path.to_path_buf(),
    };
    World {
        forge: Box::new(DirForge { dir: dir.clone() }),
        source: Box::new(FakeSource { dir: dir.clone() }),
        tools: Box::new(FakeTools { dir: dir.clone() }),
        clock: Box::new(VirtualClock { dir: dir.clone() }),
        prompt: Box::new(ScriptPrompt { dir: dir.clone() }),
        hosts: Box::new(FakeHosts {
            dir,
            token: super::util::random_id().unwrap_or_default(),
        }),
        interrupted,
        poll_seconds: 30,
        production: false,
    }
}

/// A complete, valid starting world: canonical repo, `main` at M, a
/// prepared `release/<version>` source commit R on top of it, the plan,
/// active workflows and public pinned inputs.
pub fn seed(path: &Path, version: &str, plan: Value) -> Store {
    let dir = Dir {
        path: path.to_path_buf(),
    };
    std::fs::create_dir_all(path.join("blobs")).unwrap();
    let m = "1".repeat(40);
    let r = "2".repeat(40);
    let semver = version.trim_start_matches('v');
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            format!("[workspace.package]\nversion = \"{semver}\"\n"),
        ),
        (
            "Cargo.lock".to_string(),
            format!("[[package]]\nname = \"awman\"\nversion = \"{semver}\"\n"),
        ),
        (
            format!("docs/releases/{version}.md"),
            format!("# awman {version}\n\n- Changes.\n"),
        ),
        // The committed file, so that its push step keeps its role.
        (
            ".github/workflows/images.yml".to_string(),
            IMAGES_YML.to_string(),
        ),
    ]);
    let mut s = Store {
        repo: "example/awman".into(),
        repo_id: 42,
        default_branch: "main".into(),
        clock: DateTime::parse_from_rfc3339("2026-11-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        next_id: 1000,
        source: SourceState {
            origin: "example/awman".into(),
            head: r.clone(),
            branch: format!("release/{version}"),
            clean: true,
            remote_only: Default::default(),
            commits: BTreeMap::from([
                (
                    m.clone(),
                    Commit {
                        tree: "a".repeat(40),
                        parents: vec![],
                        files: BTreeMap::new(),
                    },
                ),
                (
                    r.clone(),
                    Commit {
                        tree: "b".repeat(40),
                        parents: vec![m.clone()],
                        files,
                    },
                ),
            ]),
            config: BTreeMap::new(),
        },
        plans: BTreeMap::from([("default".to_string(), plan.clone())]),
        refs: BTreeMap::from([("heads/main".to_string(), m)]),
        workflows: BTreeMap::from([
            ("ci.yml".to_string(), true),
            ("release.yml".to_string(), true),
            ("images.yml".to_string(), true),
            ("images-tag.yml".to_string(), true),
        ]),
        script: Script {
            confirm: true,
            ci: RunScript {
                queue_s: 10,
                run_s: 720,
                ..Default::default()
            },
            images: RunScript {
                queue_s: 15,
                run_s: 960,
                ..Default::default()
            },
            images_tag: RunScript {
                queue_s: 5,
                run_s: 40,
                ..Default::default()
            },
            images_tag_check: RunScript {
                queue_s: 5,
                run_s: 40,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    for (asset, secs) in [
        ("awman-linux-amd64", 600),
        ("awman-linux-arm64", 540),
        ("awman-macos-arm64", 1080),
        ("awman-windows-amd64.exe", 900),
    ] {
        s.script.builds.insert(
            asset.into(),
            RunScript {
                queue_s: 15,
                run_s: secs,
                ..Default::default()
            },
        );
    }
    for n in plan["native"].as_array().cloned().unwrap_or_default() {
        for f in n["fixtures"].as_array().cloned().unwrap_or_default() {
            let body = format!("fixture {}", f["id"].as_str().unwrap_or(""));
            let blob = dir.put_blob(body.as_bytes());
            s.public
                .insert(f["url"].as_str().unwrap_or("").into(), blob);
        }
        if let Some(p) = n["previous_release"].as_object() {
            let blob = dir.put_blob(b"previous release");
            s.public
                .insert(p["url"].as_str().unwrap_or("").into(), blob);
        }
    }
    for i in plan["images"].as_array().into_iter().flatten() {
        let nightly = format!("sha256:{}", "9".repeat(64));
        s.packages.insert(
            i["repository"].as_str().unwrap_or("").into(),
            Package {
                public: true,
                digests: [nightly.clone()].into(),
                tags: BTreeMap::from([("nightly".into(), nightly)]),
            },
        );
    }
    // Fixture pins in the plan must match the public bytes above.
    let mut plan = plan;
    if let Some(natives) = plan["native"].as_array_mut() {
        for n in natives {
            if let Some(fx) = n["fixtures"].as_array_mut() {
                for f in fx {
                    f["sha256"] =
                        sha256(format!("fixture {}", f["id"].as_str().unwrap_or("")).as_bytes())
                            .into();
                }
            }
            if n["previous_release"].is_object() {
                n["previous_release"]["sha256"] = sha256(b"previous release").into();
            }
        }
    }
    s.plans.insert("default".into(), plan);
    s.native_defaults();
    dir.save(&s);
    s
}

impl Store {
    fn native_defaults(&mut self) {
        let natives = self.plans["default"]["native"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for n in natives {
            self.script
                .native
                .entry(n["id"].as_str().unwrap_or("").into())
                .or_insert(NativeScript {
                    run_s: 240,
                    ..Default::default()
                });
        }
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    #[test]
    fn fake_jobs_include_real_step_names_for_both_kits_and_keep_reruns_distinct() {
        let start: DateTime<Utc> = "2026-11-28T12:00:00Z".parse().unwrap();
        let mut run = Run {
            info: RunInfo {
                id: 9,
                attempt: 1,
                workflow: "release.yml".into(),
                status: "completed".into(),
                conclusion: Some("failure".into()),
                ..Default::default()
            },
            inputs: BTreeMap::from([("asset".into(), "awman-linux-amd64".into())]),
            attempt_started: start,
            queue_s: 10,
            run_s: 200,
            fail: Some("transport".into()),
            ..Default::default()
        };
        let previous = modelled_jobs(&run);
        assert_eq!(previous.len(), 2);
        let names = previous[0]
            .steps
            .iter()
            .filter(|s| s.conclusion.as_deref() != Some("skipped"))
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>();
        for required in [
            "Native kit payload fetch",
            "Native kit payload verify",
            "Native kit test-runner install",
            "Native test kit (selected artifact target only)",
            "Attest the native kit",
            "Checkpoint the native kit",
            "Test-runner install for native.linux-x64-docker",
            "Native test kit native.linux-x64-docker",
            "Attest native kit native.linux-x64-docker",
            "Checkpoint native kit native.linux-x64-docker",
        ] {
            assert!(names.contains(&required), "missing {required}");
        }
        assert!(!names.contains(&"Native test kit native.macos-arm64-apple"));
        assert!(previous[0].completed_at <= previous[1].started_at);
        assert!(previous
            .iter()
            .flat_map(|j| &j.steps)
            .all(|s| s.started_at <= s.completed_at));
        run.timing_history.insert(1, previous.clone());
        run.info.attempt = 2;
        run.attempt_started = start + awman_time::Duration::seconds(300);
        run.fail = None;
        let retry = modelled_jobs(&run);
        // Validate re-ran; produce is listed but carried over from attempt 1.
        assert_eq!(retry.len(), 2);
        assert_eq!(retry[0], previous[0]);
        assert_eq!(retry[1].run_attempt, 2);
        assert_ne!(retry[1].id, previous[1].id);
        assert_eq!(run.timing_history[&1], previous);
        assert_eq!(retry[1].conclusion.as_deref(), Some("success"));
        run.info.attempt = 1;
        run.inputs
            .insert("asset".into(), "awman-macos-arm64".into());
        assert!(modelled_jobs(&run)[0]
            .steps
            .iter()
            .any(|s| s.name == "Native test kit native.macos-arm64-apple"
                && s.conclusion.as_deref() == Some("success")));
    }
}
