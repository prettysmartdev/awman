//! `GhForge`: the `Forge` trait over the operator's `gh` login and the local
//! clone (only `push` uses `git`). Every call is bounded; HTTP statuses are
//! classified once here. No token is read, printed or forwarded.

use super::error::{Step, Stop};
use super::forge::*;
use super::journal::Attestation;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct GhForge {
    pub repo: String,
    /// The clone `push` runs in.
    pub checkout: PathBuf,
    /// The `gh` executable; a component test substitutes a fake at this
    /// subprocess boundary.
    program: PathBuf,
    /// The `curl` executable of the anonymous registry reads.
    curl: PathBuf,
    deadlines: Deadlines,
    /// The operator's interrupt. A transfer runs in its own process group and
    /// never sees the terminal's SIGINT, so the driver stops it explicitly.
    interrupted: Arc<AtomicBool>,
}

/// Wall deadlines of the two kinds of `gh` work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Deadlines {
    /// Metadata API calls (design 7.12).
    api: Duration,
    /// Byte transfers: release-asset uploads and downloads.
    transfer: Duration,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines {
            api: Duration::from_secs(API_SECONDS),
            transfer: Duration::from_secs(TRANSFER_SECONDS),
        }
    }
}

struct ApiError {
    status: Option<u16>,
    text: String,
}

fn status_of(stderr: &str) -> Option<u16> {
    // gh prints "gh: Not Found (HTTP 404)".
    let i = stderr.rfind("(HTTP ")?;
    stderr[i + 6..].get(..3)?.parse().ok()
}

fn classify(what: &str, e: ApiError) -> Stop {
    match e.status {
        Some(401) => Stop::new(
            "gh-auth",
            format!("{what}: GitHub rejected the gh login (401)"),
        ),
        Some(403) => Stop::new(
            "gh-auth",
            format!("{what}: this gh login lacks permission (403): {}", e.text),
        ),
        None => Stop::new("network", format!("{what}: {}", e.text)),
        Some(s) => Stop::new("network", format!("{what}: HTTP {s}: {}", e.text)),
    }
}

/// Wall deadline of one API call (design 7.12); a stalled `gh` is stopped and
/// reported as `network`, so the operator can interrupt or resume.
const API_SECONDS: u64 = 120;
/// Wall deadline of one transfer (push, artifact download, release-asset
/// upload and download). The largest observed release asset is about 130 MB
/// (129,835,392 bytes); 900 s bounds a stall, it is not a timing target.
const TRANSFER_SECONDS: u64 = 900;

fn bounded(
    cmd: &mut Command,
    input: Option<&[u8]>,
    deadline: Duration,
) -> std::io::Result<std::process::Output> {
    super::util::output_bounded(cmd, input, deadline)
}

/// How a bounded transfer ended without a result.
#[derive(Debug)]
enum Cut {
    /// The child could not start.
    Spawn(std::io::Error),
    /// The deadline passed; the process group was stopped.
    Deadline(Duration),
    /// The operator interrupted; the process group was stopped.
    Interrupted(Duration),
}

/// Run one transfer to completion, its deadline or the operator's interrupt.
/// The child leads its own process group, so stopping it also stops any
/// helper it started; it is always reaped before this returns.
fn transfer_bounded(
    cmd: &mut Command,
    deadline: Duration,
    interrupted: &AtomicBool,
) -> Result<(std::process::Output, Duration), Cut> {
    use std::io::Read;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(Cut::Spawn)?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stop = |child: &mut std::process::Child| {
        #[cfg(unix)]
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = child.kill();
        let _ = child.wait();
    };
    // The transfer ends when the leader has exited *and* both pipes have
    // closed. A helper that inherited a pipe can keep it open after the
    // leader exits, so the deadline and interrupt stay active until then,
    // and the joins below never block.
    let mut exited = None;
    let status = loop {
        if exited.is_none() {
            match child.try_wait() {
                Ok(status) => exited = status,
                Err(e) => {
                    stop(&mut child);
                    return Err(Cut::Spawn(e));
                }
            }
        }
        if let Some(status) = exited {
            if out.is_finished() && err.is_finished() {
                break status;
            }
        }
        if interrupted.load(Ordering::SeqCst) {
            stop(&mut child);
            return Err(Cut::Interrupted(started.elapsed()));
        }
        let elapsed = started.elapsed();
        if elapsed >= deadline {
            stop(&mut child);
            return Err(Cut::Deadline(started.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline - elapsed));
    };
    // No helper of the transfer outlives it, even one that closed its
    // output: the group is stopped after the leader exits. The group ID
    // stays reserved while any member lives, so this reaches only them.
    #[cfg(unix)]
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
    let output = std::process::Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    };
    Ok((output, started.elapsed()))
}

/// A duration for operator messages, with one decimal.
fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

/// A child that could not start is a missing tool; one that ran out of time
/// is a network stall (BLOCKED, resumable).
fn spawn_error(what: &str, e: std::io::Error) -> Stop {
    if e.kind() == std::io::ErrorKind::TimedOut {
        Stop::new("network", format!("{what}: {e}"))
    } else {
        Stop::new("tool-missing", format!("{what}: {e}"))
    }
}

impl GhForge {
    pub fn new(repo: String, checkout: PathBuf, interrupted: Arc<AtomicBool>) -> GhForge {
        GhForge {
            repo,
            checkout,
            program: PathBuf::from("gh"),
            curl: PathBuf::from("curl"),
            deadlines: Deadlines::default(),
            interrupted,
        }
    }

    fn registry(&self) -> super::registry::Registry<'_> {
        super::registry::Registry {
            curl: &self.curl,
            deadline: self.deadlines.api,
        }
    }

    /// One `gh` invocation with prompts and colour disabled.
    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.env("GH_PROMPT_DISABLED", "1").env("NO_COLOR", "1");
        c
    }

    fn gh(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, ApiError> {
        let mut c = self.command();
        c.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let out = bounded(&mut c, input, self.deadlines.api).map_err(|e| ApiError {
            status: None,
            text: format!("gh: {e}"),
        })?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(ApiError {
            status: status_of(&text),
            text: text.lines().last().unwrap_or("").to_string(),
        })
    }

    fn api(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
        let path = path.replace("{repo}", &self.repo);
        let mut args = vec!["api", "-X", method, &path];
        let bytes = body.map(|b| b.to_string().into_bytes());
        if bytes.is_some() {
            args.extend(["--input", "-"]);
        }
        let out = self.gh(&args, bytes.as_deref())?;
        if out.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&out).map_err(|e| ApiError {
            status: None,
            text: format!("unparseable GitHub response: {e}"),
        })
    }

    fn get(&self, path: &str) -> Step<Option<Value>> {
        match self.api("GET", path, None) {
            Ok(v) => Ok(Some(v)),
            Err(ApiError {
                status: Some(404), ..
            }) => Ok(None),
            Err(e) => Err(classify(path, e)),
        }
    }

    fn paginate(&self, path: &str, jq: &str) -> Step<Vec<Value>> {
        let path = path.replace("{repo}", &self.repo);
        let out = self
            .gh(&["api", "--paginate", &path, "--jq", jq], None)
            .map_err(|e| classify(&path, e))?;
        String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                serde_json::from_str(l).map_err(|e| Stop::new("network", format!("{path}: {e}")))
            })
            .collect()
    }

    /// One byte transfer under the transfer deadline and the operator's
    /// interrupt. A deadline is a `network` stall whose remote effect is
    /// unknown: the caller reads back before any retry.
    fn transfer(&self, what: &str, cmd: &mut Command) -> Step<(std::process::Output, Duration)> {
        let deadline = self.deadlines.transfer;
        transfer_bounded(cmd, deadline, &self.interrupted).map_err(|cut| match cut {
            Cut::Spawn(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Stop::new("tool-missing", format!("{what}: gh: {e}"))
            }
            Cut::Spawn(e) => Stop::new("network", format!("{what}: gh: {e}")),
            Cut::Deadline(elapsed) => Stop::new(
                "network",
                format!(
                    "{what}: no result within the {} transfer deadline; gh was stopped after {} \
                     and the remote state is read back before any retry",
                    secs(deadline),
                    secs(elapsed)
                ),
            ),
            Cut::Interrupted(elapsed) => Stop::new(
                "interrupted",
                format!(
                    "{what}: interrupted by the operator after {}; gh was stopped and the \
                     remote state is read back before any retry",
                    secs(elapsed)
                ),
            ),
        })
    }

    /// `gh attestation verify` of a file or an `oci://` image; returns the
    /// signer it required.
    fn attestation(
        &self,
        subject: &std::ffi::OsStr,
        signer_workflow: &str,
        source_digest: &str,
    ) -> Step<String> {
        let signer = format!("{}/.github/workflows/{signer_workflow}", self.repo);
        let mut cmd = self.command();
        cmd.args(["attestation", "verify"])
            .arg(subject)
            .args([
                "--repo",
                &self.repo,
                "--signer-workflow",
                &signer,
                "--source-digest",
                source_digest,
            ])
            .args(["--deny-self-hosted-runners", "--format", "json"])
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = bounded(&mut cmd, None, self.deadlines.api)
            .map_err(|e| spawn_error("gh attestation", e))?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // An attestation that could not be looked up is no verdict: the
            // registry did not serve the image (any status, or a refused
            // login), or the trust root could not be fetched.
            let unreachable = [
                "connect",
                "failed to fetch remote image",
                "unexpected status code",
                "token was denied access",
                "no valid Sigstore verifiers could be initialized",
            ];
            if status_of(&text).is_some() || unreachable.iter().any(|t| text.contains(t)) {
                return Err(classify(
                    "attestation",
                    ApiError {
                        status: status_of(&text),
                        text,
                    },
                ));
            }
            return Err(Stop::new(
                "attestation-invalid",
                format!(
                    "{}: {}",
                    subject.to_string_lossy(),
                    text.lines().last().unwrap_or("verification failed")
                ),
            ));
        }
        Ok(signer)
    }

    fn to_file(&self, args: &[&str], dest: &Path) -> Step {
        let tmp = dest.with_extension("partial");
        let file = std::fs::File::create(&tmp)
            .map_err(|e| Stop::new("state-corrupt", format!("{}: {e}", tmp.display())))?;
        let mut cmd = self.command();
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::piped());
        let what = args.last().copied().unwrap_or("download");
        let (out, _) = self.transfer(what, &mut cmd)?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(classify(
                args.last().copied().unwrap_or("download"),
                ApiError {
                    status: status_of(&text),
                    text,
                },
            ));
        }
        std::fs::rename(&tmp, dest).map_err(|e| Stop::new("state-corrupt", e.to_string()))
    }
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn time(v: &Value, k: &str) -> awman_time::DateTime<awman_time::Utc> {
    v[k].as_str()
        .and_then(|t| awman_time::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&awman_time::Utc))
        .unwrap_or_default()
}

/// Whitelist public timing fields; never retain URLs, tokens or logs.
fn optional_time(v: &Value, key: &str) -> Option<awman_time::DateTime<awman_time::Utc>> {
    v[key]
        .as_str()
        .and_then(|s| awman_time::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&awman_time::Utc))
}

fn job_timing(v: &Value, run_id: u64, attempt: u32) -> anyhow::Result<JobTiming> {
    let id = v["id"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("job ID missing"))?;
    anyhow::ensure!(v["run_id"].as_u64() == Some(run_id), "job run ID differs");
    // An attempt inventory may list jobs carried over (not re-run) from an
    // earlier attempt; they keep their own attempt, never a later one.
    let job_attempt = v["run_attempt"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| (1..=attempt).contains(n))
        .ok_or_else(|| anyhow::anyhow!("job attempt differs"))?;
    let steps = v["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| {
            Ok(StepTiming {
                number: step["number"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| anyhow::anyhow!("step number missing"))?,
                name: s(step, "name"),
                status: s(step, "status"),
                conclusion: step["conclusion"].as_str().map(str::to_string),
                started_at: optional_time(step, "started_at"),
                completed_at: optional_time(step, "completed_at"),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(JobTiming {
        id,
        run_id,
        run_attempt: job_attempt,
        name: s(v, "name"),
        status: s(v, "status"),
        conclusion: v["conclusion"].as_str().map(str::to_string),
        created_at: optional_time(v, "created_at"),
        started_at: optional_time(v, "started_at"),
        completed_at: optional_time(v, "completed_at"),
        runner_id: v["runner_id"].as_u64(),
        runner_name: v["runner_name"].as_str().map(str::to_string),
        runner_group_name: v["runner_group_name"].as_str().map(str::to_string),
        labels: v["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        steps,

        annotations: Vec::new(),
    })
}

fn run_info(v: &Value) -> RunInfo {
    let path = s(v, "path");
    RunInfo {
        id: v["id"].as_u64().unwrap_or(0),
        workflow: path
            .split('@')
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string(),
        title: s(v, "display_title"),
        head_sha: s(v, "head_sha"),
        event: s(v, "event"),
        status: s(v, "status"),
        conclusion: v["conclusion"].as_str().map(str::to_string),
        attempt: v["run_attempt"].as_u64().unwrap_or(1) as u32,
        created: time(v, "created_at"),
        updated: time(v, "updated_at"),
    }
}

fn asset_info(v: &Value) -> AssetInfo {
    AssetInfo {
        id: v["id"].as_u64().unwrap_or(0),
        name: s(v, "name"),
        size: v["size"].as_u64().unwrap_or(0),
        state: s(v, "state"),
        digest: v["digest"]
            .as_str()
            .map(|d| d.trim_start_matches("sha256:").to_string()),
        url: s(v, "browser_download_url"),
    }
}

fn release_info(v: &Value) -> ReleaseInfo {
    ReleaseInfo {
        id: v["id"].as_u64().unwrap_or(0),
        tag: s(v, "tag_name"),
        name: s(v, "name"),
        draft: v["draft"].as_bool().unwrap_or(false),
        target: s(v, "target_commitish"),
        body: s(v, "body"),
        assets: v["assets"]
            .as_array()
            .map(|a| a.iter().map(asset_info).collect())
            .unwrap_or_default(),
    }
}

/// Minimal glob for ruleset ref patterns (`*` within a segment, `**` across).
fn ref_matches(pattern: &str, name: &str) -> bool {
    if pattern == "~ALL" {
        return true;
    }
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => {
                let deep = p.get(1) == Some(&b'*');
                let rest = if deep { &p[2..] } else { &p[1..] };
                (0..=n.len())
                    .take_while(|&i| deep || i == 0 || n[i - 1] != b'/')
                    .any(|i| go(rest, &n[i..]))
            }
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

impl Forge for GhForge {
    fn repo(&self) -> Step<RepoInfo> {
        let v = self.get("repos/{repo}")?.ok_or_else(|| {
            Stop::new(
                "wrong-repo",
                format!("{} is not visible to this gh login", self.repo),
            )
        })?;
        Ok(RepoInfo {
            id: v["id"].as_u64().unwrap_or(0),
            full_name: s(&v, "full_name"),
            default_branch: s(&v, "default_branch"),
            can_push: v["permissions"]["push"].as_bool().unwrap_or(false),
        })
    }

    fn get_ref(&self, name: &str) -> Step<Option<String>> {
        Ok(self
            .get(&format!("repos/{{repo}}/git/ref/{name}"))?
            .map(|v| s(&v["object"], "sha")))
    }

    fn compare(&self, base: &str, head: &str) -> Step<Ancestry> {
        let v = self
            .get(&format!("repos/{{repo}}/compare/{base}...{head}"))?
            .ok_or_else(|| Stop::new("network", format!("cannot compare {base}...{head}")))?;
        Ok(match v["status"].as_str() {
            Some("identical") => Ancestry::Identical,
            Some("ahead") => Ancestry::Ahead,
            Some("behind") => Ancestry::Behind,
            _ => Ancestry::Diverged,
        })
    }

    fn push(&self, commit: &str, branch_ref: &str) -> Step<RefWrite> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.checkout)
            .args(["push", "--quiet", "--no-verify", "origin"])
            .arg(format!("{commit}:refs/{branch_ref}"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = bounded(&mut cmd, None, self.deadlines.transfer)
            .map_err(|e| spawn_error("git push", e))?;
        if out.status.success() {
            return Ok(RefWrite::Done(commit.into()));
        }
        let text = String::from_utf8_lossy(&out.stderr);
        if text.contains("rejected") || text.contains("non-fast-forward") {
            return Ok(RefWrite::Rejected(self.get_ref(branch_ref)?));
        }
        Err(Stop::new(
            "network",
            format!("git push {branch_ref}: {}", text.trim()),
        ))
    }

    fn fast_forward(&self, branch_ref: &str, commit: &str) -> Step<RefWrite> {
        match self.api(
            "PATCH",
            &format!("repos/{{repo}}/git/refs/{branch_ref}"),
            Some(json!({"sha": commit, "force": false})),
        ) {
            Ok(_) => Ok(RefWrite::Done(commit.into())),
            Err(ApiError {
                status: Some(422 | 409),
                ..
            }) => Ok(RefWrite::Rejected(self.get_ref(branch_ref)?)),
            Err(e) => Err(classify(branch_ref, e)),
        }
    }

    fn delete_branch(&self, branch_ref: &str) -> Step {
        match self.api(
            "DELETE",
            &format!("repos/{{repo}}/git/refs/{branch_ref}"),
            None,
        ) {
            Ok(_)
            | Err(ApiError {
                status: Some(404 | 422),
                ..
            }) => Ok(()),
            Err(e) => Err(classify(branch_ref, e)),
        }
    }

    fn merge(&self, branch: &str, head: &str, message: &str) -> Step<Merge> {
        match self.api(
            "POST",
            "repos/{repo}/merges",
            Some(json!({"base": branch, "head": head, "commit_message": message})),
        ) {
            Ok(Value::Null) => Ok(Merge::UpToDate),
            Ok(v) => Ok(Merge::Merged(s(&v, "sha"))),
            Err(ApiError {
                status: Some(409), ..
            }) => Ok(Merge::Conflict),
            Err(e) => Err(classify("merge", e)),
        }
    }

    fn read_claim(&self, version: &str) -> Step<Option<Claim>> {
        let Some(oid) = self.get_ref(&format!("{CLAIM_PREFIX}{version}"))? else {
            return Ok(None);
        };
        let commit = self
            .get(&format!("repos/{{repo}}/git/commits/{oid}"))?
            .ok_or_else(|| Stop::new("network", format!("claim commit {oid} vanished")))?;
        let tree = self
            .get(&format!(
                "repos/{{repo}}/git/trees/{}",
                s(&commit["tree"], "sha")
            ))?
            .unwrap_or(Value::Null);
        let mut files = BTreeMap::new();
        for e in tree["tree"].as_array().cloned().unwrap_or_default() {
            let path = format!("repos/{}/contents/{}?ref={oid}", self.repo, s(&e, "path"));
            let bytes = self
                .gh(
                    &["api", "-H", "Accept: application/vnd.github.raw", &path],
                    None,
                )
                .map_err(|e| classify("claim", e))?;
            files.insert(s(&e, "path"), bytes);
        }
        Ok(Some(Claim { oid, files }))
    }

    fn write_claim(
        &self,
        version: &str,
        parent: Option<&str>,
        files: &BTreeMap<String, Vec<u8>>,
        message: &str,
    ) -> Step<RefWrite> {
        let mut entries = Vec::new();
        for (path, bytes) in files {
            let blob = self
                .api(
                    "POST",
                    "repos/{repo}/git/blobs",
                    Some(json!({"content": String::from_utf8_lossy(bytes), "encoding": "utf-8"})),
                )
                .map_err(|e| classify("claim blob", e))?;
            entries.push(
                json!({"path": path, "mode": "100644", "type": "blob", "sha": s(&blob, "sha")}),
            );
        }
        let tree = self
            .api(
                "POST",
                "repos/{repo}/git/trees",
                Some(json!({"tree": entries})),
            )
            .map_err(|e| classify("claim tree", e))?;
        let parents: Vec<&str> = parent.into_iter().collect();
        let commit = self
            .api(
                "POST",
                "repos/{repo}/git/commits",
                Some(json!({"message": message, "tree": s(&tree, "sha"), "parents": parents})),
            )
            .map_err(|e| classify("claim commit", e))?;
        let oid = s(&commit, "sha");
        let name = format!("{CLAIM_PREFIX}{version}");
        match parent {
            None => match self.api(
                "POST",
                "repos/{repo}/git/refs",
                Some(json!({"ref": format!("refs/{name}"), "sha": oid})),
            ) {
                Ok(_) => Ok(RefWrite::Done(oid)),
                Err(ApiError {
                    status: Some(422), ..
                }) => Ok(RefWrite::Rejected(self.get_ref(&name)?)),
                Err(e) => Err(classify("claim", e)),
            },
            Some(_) => self.fast_forward(&name, &oid).map(|w| match w {
                RefWrite::Done(_) => RefWrite::Done(oid.clone()),
                other => other,
            }),
        }
    }

    fn delete_claim(&self, version: &str) -> Step {
        self.delete_branch(&format!("{CLAIM_PREFIX}{version}"))
    }

    fn workflow_revision(&self, workflow: &str, git_ref: &str) -> Step<Option<String>> {
        Ok(self
            .get(&format!(
                "repos/{{repo}}/contents/.github/workflows/{workflow}?ref={git_ref}"
            ))?
            .map(|v| s(&v, "sha")))
    }

    fn workflow_active(&self, workflow: &str) -> Step<bool> {
        Ok(self
            .get(&format!("repos/{{repo}}/actions/workflows/{workflow}"))?
            .is_some_and(|v| v["state"] == "active"))
    }

    fn dispatch(&self, workflow: &str, git_ref: &str, inputs: &BTreeMap<String, String>) -> Step {
        self.api(
            "POST",
            &format!("repos/{{repo}}/actions/workflows/{workflow}/dispatches"),
            Some(json!({"ref": git_ref, "inputs": inputs})),
        )
        .map(|_| ())
        .map_err(|e| match e.status {
            Some(422) => Stop::new(
                "workflow-rejected",
                format!("{workflow} rejected the dispatch: {}", e.text),
            ),
            _ => classify("dispatch", e),
        })
    }

    fn runs(&self, workflow: &str, head_sha: &str) -> Step<Vec<RunInfo>> {
        Ok(self
            .paginate(
                &format!(
                    "repos/{{repo}}/actions/workflows/{workflow}/runs?head_sha={head_sha}&per_page=100"
                ),
                ".workflow_runs[]",
            )?
            .iter()
            .map(run_info)
            .collect())
    }

    fn latest_run(&self, workflow: &str, branch: &str) -> Step<Option<RunInfo>> {
        Ok(self
            .get(&format!(
                "repos/{{repo}}/actions/workflows/{workflow}/runs?branch={branch}&per_page=1"
            ))?
            .and_then(|v| v["workflow_runs"].get(0).map(run_info)))
    }

    fn run(&self, id: u64) -> Step<RunInfo> {
        self.get(&format!("repos/{{repo}}/actions/runs/{id}"))?
            .map(|v| run_info(&v))
            .ok_or_else(|| Stop::new("ci-unavailable", format!("run {id} not found")))
    }

    fn jobs(&self, run_id: u64) -> Step<Vec<JobInfo>> {
        Ok(self
            .paginate(
                &format!("repos/{{repo}}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"),
                ".jobs[]",
            )?
            .iter()
            .map(|v| JobInfo {
                id: v["id"].as_u64().unwrap_or(0),
                name: s(v, "name"),
                status: s(v, "status"),
                conclusion: v["conclusion"].as_str().map(str::to_string),
                attempt: v["run_attempt"].as_u64().unwrap_or(1) as u32,
                created_at: optional_time(v, "created_at"),
                started_at: optional_time(v, "started_at"),
                runner_id: v["runner_id"].as_u64().filter(|id| *id != 0),
                failed_steps: v["steps"]
                    .as_array()
                    .map(|st| {
                        st.iter()
                            .filter(|x| x["conclusion"] == "failure")
                            .map(|x| s(x, "name"))
                            .collect()
                    })
                    .unwrap_or_default(),
                active_step: v["steps"].as_array().and_then(|steps| {
                    steps
                        .iter()
                        .find(|step| step["status"] == "in_progress")
                        .and_then(|step| step["name"].as_str())
                        .map(str::to_string)
                }),
            })
            .collect())
    }

    fn job_timings(&self, run_id: u64, run_attempt: u32) -> anyhow::Result<Vec<JobTiming>> {
        // Paginate this specific attempt, never the mutable latest-jobs view.
        let rows = self
            .paginate(
                &format!(
                    "repos/{{repo}}/actions/runs/{run_id}/attempts/{run_attempt}/jobs?per_page=100"
                ),
                ".jobs[]",
            )
            .map_err(|e| anyhow::anyhow!("job timing unavailable: {}", e.code))?;
        rows.iter()
            .map(|v| {
                let mut job = job_timing(v, run_id, run_attempt)?;
                // GitHub owns these URLs; construct the check endpoint from the validated numeric ID.
                if job.status == "completed" && job.conclusion.as_deref() != Some("success") {
                    if let Some(id) = v["check_run_url"]
                        .as_str()
                        .and_then(|u| u.rsplit('/').next())
                        .and_then(|x| x.parse::<u64>().ok())
                    {
                        if let Ok(Some(notes)) = self.get(&format!(
                            "repos/{{repo}}/check-runs/{id}/annotations?per_page=20"
                        )) {
                            job.annotations = notes
                                .as_array()
                                .into_iter()
                                .flatten()
                                .take(20)
                                .filter_map(|n| n["message"].as_str())
                                .map(crate::release::preflight::record::safe)
                                .collect();
                        }
                    }
                }
                Ok(job)
            })
            .collect()
    }

    fn progress_snapshot(&self, run_id: u64) -> Option<(RunInfo, Vec<JobInfo>)> {
        let run = self.run(run_id).ok()?;
        let jobs = self.jobs(run_id).unwrap_or_default();
        Some((run, jobs))
    }

    fn runner_capacity(&self) -> Step<String> {
        let end = Instant::now() + Duration::from_secs(30);
        let get = |path: &str| -> Step<Option<Value>> {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Stop::new(
                    "timeout",
                    "advisory capacity inventory exceeded 30 s",
                ));
            }
            let bounded = GhForge {
                repo: self.repo.clone(),
                checkout: self.checkout.clone(),
                program: self.program.clone(),
                curl: self.curl.clone(),
                deadlines: Deadlines {
                    api: remaining,
                    transfer: self.deadlines.transfer,
                },
                interrupted: self.interrupted.clone(),
            };
            bounded.get(path)
        };
        let Some(v) = get("repos/{repo}/actions/workflows/release.yml/runs?per_page=20")? else {
            return Ok("recent runner inventory unavailable (does not block)".into());
        };
        let runs = v["workflow_runs"].as_array().cloned().unwrap_or_default();
        let mut unacquired = 0;
        let mut inspected = 0;
        let mut unavailable = 0;
        // Inspect failed attempts only, within one total budget. Successes cannot
        // be unacquired terminal failures; no historical artifact downloads.
        for run in &runs {
            if run["status"] != "completed" || run["conclusion"] == "success" {
                continue;
            }
            let Some(id) = run["id"].as_u64() else {
                continue;
            };
            match get(&format!(
                "repos/{{repo}}/actions/runs/{id}/jobs?filter=latest&per_page=100"
            )) {
                Ok(Some(v)) => {
                    for j in v["jobs"].as_array().into_iter().flatten() {
                        inspected += 1;
                        if j["status"] == "completed"
                            && j["conclusion"] != "skipped"
                            && j["started_at"].is_null()
                            && j["runner_id"].as_u64().unwrap_or(0) == 0
                        {
                            unacquired += 1;
                        }
                    }
                }
                _ => {
                    unavailable += 1;
                    break;
                }
            }
        }
        Ok(format!("{unacquired} unacquired jobs observed in {inspected} failed-job records from the last {} release runs; {unavailable} inventories unavailable; future hosted capacity is unknown (does not block)", runs.len()))
    }
    fn rerun_failed(&self, run_id: u64) -> Step {
        self.api(
            "POST",
            &format!("repos/{{repo}}/actions/runs/{run_id}/rerun-failed-jobs"),
            None,
        )
        .map(|_| ())
        .map_err(|e| classify("rerun", e))
    }

    fn cancel(&self, run_id: u64) -> Step {
        match self.api(
            "POST",
            &format!("repos/{{repo}}/actions/runs/{run_id}/cancel"),
            None,
        ) {
            Ok(_)
            | Err(ApiError {
                status: Some(409), ..
            }) => Ok(()),
            Err(e) => Err(classify("cancel", e)),
        }
    }

    fn artifacts(&self, run_id: u64) -> Step<Vec<ArtifactInfo>> {
        Ok(self
            .paginate(
                &format!("repos/{{repo}}/actions/runs/{run_id}/artifacts?per_page=100"),
                ".artifacts[]",
            )?
            .iter()
            .map(|v| ArtifactInfo {
                id: v["id"].as_u64().unwrap_or(0),
                name: s(v, "name"),
                digest: v["digest"]
                    .as_str()
                    .map(|d| d.trim_start_matches("sha256:").to_string()),
                expired: v["expired"].as_bool().unwrap_or(false),
                size: v["size_in_bytes"].as_u64().unwrap_or(0),
            })
            .collect())
    }

    fn download_artifact(&self, run_id: u64, artifact: &ArtifactInfo, dest: &Path) -> Step {
        let mut cmd = self.command();
        cmd.args([
            "run",
            "download",
            &run_id.to_string(),
            "--repo",
            &self.repo,
            "-n",
            &artifact.name,
            "-D",
        ])
        .arg(dest)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let out = bounded(&mut cmd, None, self.deadlines.transfer)
            .map_err(|e| spawn_error("gh run download", e))?;
        if out.status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(classify(
            &artifact.name,
            ApiError {
                status: status_of(&text),
                text,
            },
        ))
    }

    fn image_package(&self, repository: &str) -> Step<bool> {
        self.registry().readable(repository)
    }

    fn image_digest(&self, repository: &str, reference: &str) -> Step<Option<String>> {
        self.registry().digest(repository, reference)
    }

    fn verify_image_attestation(
        &self,
        repository: &str,
        index: &str,
        signer_workflow: &str,
        source_digest: &str,
    ) -> Step {
        let subject = format!("oci://{repository}@{index}");
        self.attestation(subject.as_ref(), signer_workflow, source_digest)
            .map(|_| ())
    }

    fn verify_attestation(
        &self,
        file: &Path,
        signer_workflow: &str,
        source_digest: &str,
    ) -> Step<Attestation> {
        let signer_workflow = self.attestation(file.as_ref(), signer_workflow, source_digest)?;
        Ok(Attestation {
            subject_sha256: super::util::sha256_file(file)?,
            signer_workflow,
            source_digest: source_digest.into(),
            hosted: true,
        })
    }

    fn releases(&self) -> Step<Vec<ReleaseInfo>> {
        Ok(self
            .paginate("repos/{repo}/releases?per_page=100", ".[]")?
            .iter()
            .map(release_info)
            .collect())
    }

    fn create_draft(&self, tag: &str, name: &str, target: &str, body: &str) -> Step<ReleaseInfo> {
        self.api(
            "POST",
            "repos/{repo}/releases",
            Some(
                json!({"tag_name": tag, "name": name, "target_commitish": target,
                        "body": body, "draft": true, "prerelease": false}),
            ),
        )
        .map(|v| release_info(&v))
        .map_err(|e| classify("create draft", e))
    }

    fn upload_asset(&self, release_id: u64, name: &str, file: &Path) -> Step<AssetInfo> {
        let url = format!(
            "https://uploads.github.com/repos/{}/releases/{release_id}/assets?name={name}",
            self.repo
        );
        let bytes = std::fs::metadata(file)
            .map_err(|e| Stop::new("state-corrupt", format!("{}: {e}", file.display())))?
            .len();
        // A byte transfer, not a metadata call: it gets the transfer deadline.
        // `gh` exposes no byte progress, so none is reported.
        let what = format!("upload {name} ({bytes} bytes)");
        let mut cmd = self.command();
        cmd.args(["api", "-X", "POST", &url])
            .args(["-H", "Content-Type: application/octet-stream", "--input"])
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (out, elapsed) = self.transfer(&what, &mut cmd)?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(classify(
                &format!("{what} after {}", secs(elapsed)),
                ApiError {
                    status: status_of(&text),
                    text: text.lines().last().unwrap_or("").to_string(),
                },
            ));
        }
        // Success without a readable acceptance is a lost response: the
        // service may hold the bytes, so the caller reads back first.
        serde_json::from_slice::<Value>(&out.stdout)
            .ok()
            .filter(|v| v["id"].as_u64().is_some())
            .map(|v| asset_info(&v))
            .ok_or_else(|| {
                Stop::new(
                    "network",
                    format!(
                        "{what}: gh exited after {} without a readable acceptance; the draft \
                         is read back before any retry",
                        secs(elapsed)
                    ),
                )
            })
    }

    fn transfer_deadline(&self) -> Option<Duration> {
        Some(self.deadlines.transfer)
    }

    fn delete_asset(&self, asset_id: u64) -> Step {
        match self.api(
            "DELETE",
            &format!("repos/{{repo}}/releases/assets/{asset_id}"),
            None,
        ) {
            Ok(_)
            | Err(ApiError {
                status: Some(404), ..
            }) => Ok(()),
            Err(e) => Err(classify("delete asset", e)),
        }
    }

    fn download_asset(&self, asset_id: u64, dest: &Path) -> Step {
        let path = format!("repos/{}/releases/assets/{asset_id}", self.repo);
        self.to_file(
            &["api", "-H", "Accept: application/octet-stream", &path],
            dest,
        )
    }

    fn publish(&self, release_id: u64) -> Step {
        self.api(
            "PATCH",
            &format!("repos/{{repo}}/releases/{release_id}"),
            Some(json!({"draft": false, "make_latest": "true"})),
        )
        .map(|_| ())
        .map_err(|e| {
            Stop::new(
                "publish-failed",
                format!("publish release {release_id}: {}", e.text),
            )
        })
    }

    fn delete_release(&self, release_id: u64) -> Step {
        match self.api(
            "DELETE",
            &format!("repos/{{repo}}/releases/{release_id}"),
            None,
        ) {
            Ok(_)
            | Err(ApiError {
                status: Some(404), ..
            }) => Ok(()),
            Err(e) => Err(classify("delete release", e)),
        }
    }

    fn tag(&self, name: &str) -> Step<Option<TagInfo>> {
        let Some(r) = self.get(&format!("repos/{{repo}}/git/ref/tags/{name}"))? else {
            return Ok(None);
        };
        if r["object"]["type"] == "commit" {
            return Ok(Some(TagInfo {
                commit: s(&r["object"], "sha"),
                annotated: false,
                message: String::new(),
            }));
        }
        let t = self
            .get(&format!(
                "repos/{{repo}}/git/tags/{}",
                s(&r["object"], "sha")
            ))?
            .unwrap_or(Value::Null);
        Ok(Some(TagInfo {
            commit: s(&t["object"], "sha"),
            annotated: true,
            message: s(&t, "message"),
        }))
    }

    fn create_tag(&self, name: &str, commit: &str, message: &str) -> Step<RefWrite> {
        let obj = self
            .api(
                "POST",
                "repos/{repo}/git/tags",
                Some(json!({"tag": name, "message": message, "object": commit, "type": "commit"})),
            )
            .map_err(|e| classify("tag object", e))?;
        match self.api(
            "POST",
            "repos/{repo}/git/refs",
            Some(json!({"ref": format!("refs/tags/{name}"), "sha": s(&obj, "sha")})),
        ) {
            Ok(_) => Ok(RefWrite::Done(commit.into())),
            Err(ApiError {
                status: Some(422), ..
            }) => Ok(RefWrite::Rejected(None)),
            Err(e) => Err(classify("tag", e)),
        }
    }

    fn download_public(&self, url: &str, dest: &Path) -> Step {
        let out = Command::new("curl")
            .args(["-fsSL", "--max-time", "600", "--retry", "2", "-o"])
            .arg(dest)
            .arg(url)
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .output()
            .map_err(|e| Stop::new("tool-missing", format!("curl: {e}")))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(Stop::new(
                "verify-unavailable",
                format!(
                    "anonymous download of {url} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ))
        }
    }

    fn blocking_rules(&self, branch: &str, tag: &str) -> Step<Vec<String>> {
        let rules = self.get(&format!("repos/{{repo}}/rules/branches/{branch}"))?;
        let sets = match self.api(
            "GET",
            "repos/{repo}/rulesets?includes_parents=true&targets=tag",
            None,
        ) {
            Ok(v) => Some(v),
            Err(e) if matches!(e.status, Some(403 | 404)) => None,
            Err(e) => return Err(classify("rulesets", e)),
        };
        evaluate_rules(branch, tag, rules, sets, &mut |id| {
            self.get(&format!("repos/{{repo}}/rulesets/{id}"))
        })
    }
}

fn policy_unknown(what: String) -> Stop {
    Stop::new(
        "publication-policy-unknown",
        format!("{what}; publication authority is unknown, so nothing was started"),
    )
}

/// Decide from fetched rule data which rules would stop this login. Only a
/// successful response proves absence: a missing branch-rule response
/// (404/hidden), unreadable tag rulesets, or an active ruleset whose detail
/// cannot be read is unknown policy, never "unrestricted" (design 7.11).
fn evaluate_rules(
    branch: &str,
    tag: &str,
    branch_rules: Option<Value>,
    tag_sets: Option<Value>,
    detail: &mut dyn FnMut(&Value) -> Step<Option<Value>>,
) -> Step<Vec<String>> {
    let mut out = Vec::new();
    let Some(rules) = branch_rules else {
        return Err(policy_unknown(format!(
            "the rules for branch {branch} are not readable by this login"
        )));
    };
    let Some(sets) = tag_sets else {
        return Err(policy_unknown(format!(
            "tag rulesets are not readable by this login, so creating {tag} is unknown"
        )));
    };
    let (Some(rules), Some(sets)) = (rules.as_array(), sets.as_array()) else {
        return Err(policy_unknown(
            "GitHub returned rule data in an unexpected shape".into(),
        ));
    };
    {
        for r in rules {
            let kind = s(r, "type");
            if matches!(
                kind.as_str(),
                "pull_request"
                    | "update"
                    | "required_status_checks"
                    | "required_deployments"
                    | "required_signatures"
            ) {
                out.push(format!(
                    "branch {branch} rule `{kind}` (ruleset {})",
                    r["ruleset_id"]
                ));
            }
        }
        for set in sets {
            if set["enforcement"] != "active" {
                continue;
            }
            let Some(detail) = detail(&set["id"])? else {
                return Err(policy_unknown(format!(
                    "active tag ruleset {} is listed but its rules are not readable",
                    set["id"]
                )));
            };
            if detail["current_user_can_bypass"] == "always" {
                continue;
            }
            let full = format!("refs/tags/{tag}");
            let inc = detail["conditions"]["ref_name"]["include"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let exc = detail["conditions"]["ref_name"]["exclude"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let hit = |list: &[Value]| {
                list.iter()
                    .any(|p| p.as_str().is_some_and(|p| ref_matches(p, &full)))
            };
            if hit(&inc) && !hit(&exc) {
                for r in detail["rules"].as_array().cloned().unwrap_or_default() {
                    if matches!(s(&r, "type").as_str(), "creation" | "required_signatures") {
                        out.push(format!(
                            "tag ruleset `{}` rule `{}`",
                            s(&detail, "name"),
                            s(&r, "type")
                        ));
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_api_missing_clocks_stay_missing_and_identity_is_attempt_specific() {
        let value = json!({"id": 42, "run_id": 9, "run_attempt": 3,
            "name": "Produce awman-macos-arm64", "status": "completed", "conclusion": "success",
            "updated_at": "2026-11-28T12:00:00Z", "labels": ["macos-15"],
            "steps": [{"number": 1, "name": "Build once (cache-free) and sign once", "status": "completed",
                "conclusion": "success", "started_at": "bad-clock"}],
            "check_run_url": "https://private.invalid/credential-must-not-be-retained"});
        let job = job_timing(&value, 9, 3).unwrap();
        assert_eq!(job.created_at, None);
        assert_eq!(job.completed_at, None); // updated_at is never a finish.
        assert_eq!(job.steps[0].started_at, None);
        assert_eq!(job.steps[0].completed_at, None);
        assert_eq!(job.labels, ["macos-15"]);
        assert!(!serde_json::to_string(&job)
            .unwrap()
            .contains("credential-must-not-be-retained"));
        assert!(job_timing(&value, 9, 2).is_err());
        // A job carried over from attempt 3 into attempt 4 keeps attempt 3.
        assert_eq!(job_timing(&value, 9, 4).unwrap().run_attempt, 3);
        assert!(job_timing(&value, 8, 3).is_err());
    }

    /// An absent, non-string or unrecognised asset state never parses as a
    /// known state: the seal treats it as unverifiable, never as incomplete.
    #[test]
    fn asset_state_is_parsed_verbatim_and_never_invented() {
        let base = json!({"id": 5, "name": "a.tar.gz", "size": 3, "browser_download_url": "u"});
        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove("state");
        assert_eq!(asset_info(&missing).state, "");
        let mut numeric = base.clone();
        numeric["state"] = json!(42);
        assert_eq!(asset_info(&numeric).state, "");
        let mut odd = base.clone();
        odd["state"] = json!("processing");
        assert_eq!(asset_info(&odd).state, "processing");
        let mut done = base;
        done["state"] = json!("uploaded");
        assert_eq!(asset_info(&done).state, "uploaded");
    }

    #[test]
    fn http_status_and_ruleset_patterns_are_parsed_conservatively() {
        assert_eq!(status_of("gh: Not Found (HTTP 404)"), Some(404));
        assert_eq!(status_of("dial tcp: timeout"), None);
        assert!(ref_matches("~ALL", "refs/tags/v1.0.0"));
        assert!(ref_matches("refs/tags/v*", "refs/tags/v1.0.0"));
        assert!(!ref_matches("refs/tags/x*", "refs/tags/v1.0.0"));
        assert!(ref_matches("refs/tags/**", "refs/tags/a/b"));
        assert!(!ref_matches("refs/tags/*", "refs/tags/a/b"));
    }

    #[test]
    fn only_readable_rule_data_proves_that_nothing_blocks_publication() {
        let active = json!([{"id": 7, "enforcement": "active"}]);
        let mut no_detail = |_: &Value| -> Step<Option<Value>> { Ok(None) };
        // Verified absence: both lists readable and empty.
        assert_eq!(
            evaluate_rules(
                "main",
                "v1.0.0",
                Some(json!([])),
                Some(json!([])),
                &mut no_detail
            )
            .unwrap(),
            Vec::<String>::new()
        );
        // Branch rules hidden (404) is unknown, not unrestricted.
        let e =
            evaluate_rules("main", "v1.0.0", None, Some(json!([])), &mut no_detail).unwrap_err();
        assert_eq!(e.code, "publication-policy-unknown");
        // Tag rulesets unreadable.
        let e =
            evaluate_rules("main", "v1.0.0", Some(json!([])), None, &mut no_detail).unwrap_err();
        assert_eq!(e.code, "publication-policy-unknown");
        // An active ruleset is listed but its detail is not readable.
        let e = evaluate_rules(
            "main",
            "v1.0.0",
            Some(json!([])),
            Some(active.clone()),
            &mut no_detail,
        )
        .unwrap_err();
        assert_eq!(e.code, "publication-policy-unknown");
        // A readable detail that matches the tag blocks with its name.
        let mut detail = |_: &Value| -> Step<Option<Value>> {
            Ok(Some(
                json!({"name": "tags", "conditions": {"ref_name": {"include": ["refs/tags/v*"]}},
                "rules": [{"type": "creation"}]}),
            ))
        };
        let rules = evaluate_rules(
            "main",
            "v1.0.0",
            Some(json!([{"type": "pull_request", "ruleset_id": 3}])),
            Some(active),
            &mut detail,
        )
        .unwrap();
        assert_eq!(rules.len(), 2, "{rules:?}");
    }
}

#[cfg(all(test, unix))]
#[path = "gh_transfer_tests.rs"]
mod transfer_tests;
