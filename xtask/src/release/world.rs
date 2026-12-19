//! The seams the production driver runs through, besides `Forge` and
//! `NativeHost`: the local source clone, the gates-owned JSON tools, time and
//! the operator prompt. Production implementations live here; the
//! fault-injection world implements the same traits in `forge_dir.rs`.

use super::error::{Step, Stop};
use super::forge::Forge;
use super::native::NativeHost;
use super::plan::NativePlan;
use awman_time::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    pub commit: String,
    pub branch: String,
    pub clean: bool,
}

pub trait Source {
    /// `owner/name` of `origin`.
    fn origin_repo(&self) -> Step<String>;
    fn head(&self) -> Step<Head>;
    fn tree(&self, commit: &str) -> Step<String>;
    fn file_at(&self, commit: &str, path: &str) -> Step<Option<Vec<u8>>>;
    /// Fetch `origin/<branch>` and return its commit.
    fn fetch(&self, branch: &str) -> Step<String>;
    fn is_ancestor(&self, ancestor: &str, commit: &str) -> Step<bool>;
    /// A detached, read-only checkout of `commit` at `dir` (reused if valid).
    fn checkout(&self, commit: &str, dir: &Path) -> Step<PathBuf>;
    fn remove_checkout(&self, dir: &Path);
    fn config_get(&self, key: &str) -> Option<String>;
    fn config_set(&self, key: &str, value: &str);
}

/// Verified CI evidence, `gates verify-release-evidence` schema 1 (design 7.2).
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct VerifiedCi {
    pub schema: u32,
    pub outcome: String,
    #[serde(default)]
    pub reason_code: Option<String>,
    pub repository_id: u64,
    pub run_id: u64,
    pub run_attempt: u32,
    pub commit: String,
    pub tree: String,
    pub manifest_sha256: String,
    pub plan_sha256: String,
    pub policy_sha256: String,
    pub workflow: serde_json::Value,
    pub cells: Vec<serde_json::Value>,
    pub artifacts: Vec<serde_json::Value>,
}

pub trait Tools {
    /// `gates release-plan --root <root>` stdout.
    fn release_plan(&self, root: &Path) -> Step<Vec<u8>>;
    /// `gates verify-release-evidence …`; returns the exit class and output.
    fn verify_ci(
        &self,
        root: &Path,
        plan: &Path,
        repo: &str,
        run_id: u64,
        out: &Path,
    ) -> Step<(i32, Vec<u8>)>;
}

pub trait Clock {
    fn now(&self) -> DateTime<Utc>;
    fn sleep(&self, seconds: u64);
}

pub trait Prompt {
    /// Show the summary and ask for publication confirmation.
    fn confirm(&self, summary: &str) -> bool;
    /// How the answer is obtained, recorded with the confirmation timing
    /// (`interactive`, `yes-flag`, `scripted`). Unknown unless stated.
    fn mode(&self) -> &'static str {
        "unknown"
    }
}

/// Creates the host for one native check. Production chooses `LocalHost`
/// for `host = "local"` and `SshHost` for `host = "ssh"`.
#[allow(private_interfaces)]
pub trait Hosts {
    fn exercise(&self) -> Option<&dyn ExerciseOps> {
        None
    }

    /// Fault worlds override this with scripted prerequisite outcomes. Production
    /// dispatches through World so modelled evidence can never admit a real run.
    fn sbx_smoke_admit(
        &self,
        target: &super::runtime_smoke::sbx::Target,
        _admission_dir: &Path,
        _interrupted: &AtomicBool,
    ) -> Step<super::runtime_smoke::sbx::Admission> {
        Ok(super::runtime_smoke::sbx::Admission::modelled(target))
    }
    fn sbx_smoke_reconcile(&self, job: &super::runtime_smoke::sbx::SbxSmokeJob) -> Step {
        super::runtime_smoke::sbx::reconcile(job)
            .map(|_| ())
            .map_err(|e| Stop::new("sbx-smoke-failed", format!("owned cleanup: {e}")))
    }
    fn sbx_smoke_probe(
        &self,
        target: &super::runtime_smoke::sbx::Target,
        min: &str,
    ) -> Step<super::runtime_smoke::sbx::CliIdentity> {
        super::runtime_smoke::sbx::probe(target, min, std::path::Path::new("ssh")).map_err(
            |(code, message)| {
                Stop::new(
                    if super::error::lookup(&code)
                        .is_some_and(|(kind, _)| kind == super::error::Kind::Blocked)
                    {
                        &code
                    } else {
                        "sbx-smoke-blocked"
                    },
                    format!("{code}: {message}"),
                )
            },
        )
    }
    fn sbx_smoke_identity(
        &self,
        target: &super::runtime_smoke::sbx::Target,
    ) -> Step<super::runtime_smoke::sbx::CliIdentity> {
        super::runtime_smoke::sbx::cli_identity(target, std::path::Path::new("ssh"))
            .map_err(|(code, message)| Stop::new("sbx-smoke-blocked", format!("{code}: {message}")))
    }
    fn sbx_smoke_start(
        &self,
        job: super::runtime_smoke::sbx::SbxSmokeJob,
    ) -> Step<std::thread::JoinHandle<Step<super::runtime_smoke::sbx::SbxSmokeRecord>>> {
        Ok(std::thread::spawn(move || {
            super::runtime_smoke::sbx::run(&job).map_err(|e| {
                Stop::new(
                    if job.interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                        "interrupted"
                    } else {
                        "sbx-smoke-invalid"
                    },
                    e.to_string(),
                )
            })?;
            super::runtime_smoke::sbx::verify_report(&job)
                .map_err(|e| Stop::new("sbx-smoke-invalid", e.to_string()))
        }))
    }
    fn sbx_smoke_verify(
        &self,
        job: &super::runtime_smoke::sbx::SbxSmokeJob,
    ) -> Step<super::runtime_smoke::sbx::SbxSmokeRecord> {
        super::runtime_smoke::sbx::verify_report(job)
            .map_err(|e| Stop::new("sbx-smoke-invalid", e.to_string()))
    }
    fn sbx_qualification(&self) -> Step<super::sbx::Qualification>;
    fn host(&self, plan: &NativePlan, linux_host: Option<&str>) -> Step<Box<dyn NativeHost>>;
}

/// One owned operation and its independent cleanup budget.
#[allow(private_interfaces)]
pub struct ExerciseReq<'a> {
    pub dir: &'a Path,
    pub deadline: std::time::Duration,
    pub cleanup_deadline: std::time::Duration,
    pub interrupted: &'a AtomicBool,
}
#[allow(private_interfaces)]
pub struct ExerciseOutcome {
    pub result: Step,
    pub identity: std::collections::BTreeMap<String, String>,
    pub ownership: Option<super::preflight::record::Ownership>,
    pub cleanup: super::preflight::record::Cleanup,
    /// Explicitly unexercised production placeholders must never become proof.
    pub not_exercised: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StorageState {
    Writable,
    ReadOnly,
    IoError,
    Unknown,
}
#[allow(private_interfaces)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BuilderFacts {
    /// A service-supported exclusion of newly starting unrelated builds is held.
    /// A local controller lock or a second idle snapshot cannot establish this.
    #[serde(default)]
    pub coordinated: bool,
    pub target: super::runtime_smoke::sbx::Target,
    pub account: String,
    pub cli_sha256: String,
    pub cli_version: String,
    pub builder: Option<String>,
    pub state: String,
    pub active: Vec<String>,
    pub unknown_rows: usize,
    pub storage: StorageState,
    pub free_mb: Option<u64>,
    pub evidence_sha256: String,
    /// Listed sandboxes that are neither the builder nor owned by this release.
    #[serde(default)]
    pub unrelated: Vec<String>,
}
/// Diagnostic input for the kit-build readiness exercise: the plan's pinned
/// predecessor for the SBX obligation's triple. Never the candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitInput {
    /// Pinned predecessor digest, `None` when the plan pins none.
    pub sha256: Option<String>,
    /// Local verified-cache path (Mac); Linux uses the account's fixture cache.
    pub local: Option<std::path::PathBuf>,
    pub agent: String,
}
#[allow(private_interfaces)]
pub trait ExerciseOps {
    fn apple_lifecycle(&self, image: &Path, req: &ExerciseReq) -> ExerciseOutcome;
    fn linux_access(
        &self,
        destination: &str,
        predecessor_sha256: Option<&str>,
        req: &ExerciseReq,
    ) -> ExerciseOutcome;
    fn sbx_kit_build(
        &self,
        target: &super::runtime_smoke::sbx::Target,
        input: &KitInput,
        req: &ExerciseReq,
    ) -> ExerciseOutcome;
    fn reconcile(
        &self,
        intent: &Path,
        cleanup_deadline: std::time::Duration,
    ) -> super::preflight::record::Cleanup;
    fn sbx_builder_inspect(
        &self,
        _target: &super::runtime_smoke::sbx::Target,
    ) -> Step<BuilderFacts> {
        Err(Stop::new(
            "sbx-builder-busy",
            "builder identity/control not verified; repair refused",
        ))
    }
    fn sbx_builder_restart(
        &self,
        _target: &super::runtime_smoke::sbx::Target,
        _facts: &BuilderFacts,
        _req: &ExerciseReq,
    ) -> Step<BuilderFacts> {
        Err(Stop::new(
            "sbx-builder-busy",
            "builder control not verified; repair refused",
        ))
    }
}

/// The `ssh` program and remote scratch base used for Linux SBX admission.
#[derive(Debug, Clone)]
pub struct SbxTransport {
    pub ssh: std::path::PathBuf,
    pub remote_tmp: String,
}

impl SbxTransport {
    pub fn production() -> SbxTransport {
        SbxTransport {
            ssh: "ssh".into(),
            remote_tmp: super::runtime_smoke::sbx::REMOTE_TMP.into(),
        }
    }
}

impl World {
    pub(crate) fn sbx_smoke_admit(
        &self,
        target: &super::runtime_smoke::sbx::Target,
        dir: &Path,
    ) -> Step<super::runtime_smoke::sbx::Admission> {
        let Some(t) = &self.sbx_transport else {
            return self.hosts.sbx_smoke_admit(target, dir, &self.interrupted);
        };
        super::runtime_smoke::sbx::admit_export(
            target,
            dir,
            &self.interrupted,
            &t.ssh,
            &t.remote_tmp,
        )
        .map_err(|e| {
            let (code, message) = super::runtime_smoke::sbx::admission_error(e);
            Stop::new(&code, message)
        })
    }
}

pub struct World {
    pub forge: Box<dyn Forge>,
    pub source: Box<dyn Source>,
    pub tools: Box<dyn Tools>,
    pub clock: Box<dyn Clock>,
    pub prompt: Box<dyn Prompt>,
    pub hosts: Box<dyn Hosts>,
    pub interrupted: Arc<AtomicBool>,
    /// The real GitHub/hosts (tool checks apply); false in the fault world.
    pub production: bool,
    /// The live Linux SBX transport: always set in production; set in a
    /// test only to drive the production admission and reconciliation
    /// through a fake `ssh`. `None` means the modelled fault-world seam.
    pub sbx_transport: Option<SbxTransport>,
    /// Poll interval for hosted runs.
    pub poll_seconds: u64,
}

impl World {
    pub fn interrupted(&self) -> Step {
        if self.interrupted.load(Ordering::SeqCst) {
            return Err(Stop::new(
                "interrupted",
                "interrupted by the operator; completed work is kept",
            ));
        }
        Ok(())
    }
}

// ── production implementations ───────────────────────────────────────────────

pub struct GitSource {
    pub root: PathBuf,
}

impl GitSource {
    fn git(&self, args: &[&str]) -> Step<String> {
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .output()
            .map_err(|e| Stop::new("tool-missing", format!("git: {e}")))?;
        if !out.status.success() {
            return Err(Stop::new(
                "state-corrupt",
                format!(
                    "git {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// `https://github.com/o/n(.git)`, `git@github.com:o/n(.git)`, `ssh://…/o/n`.
pub fn repo_from_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (o, n) = (parts.next()?, parts.next()?);
    (parts.next().is_none() && !o.is_empty() && !n.is_empty()).then(|| format!("{o}/{n}"))
}

impl Source for GitSource {
    fn origin_repo(&self) -> Step<String> {
        let url = self.git(&["remote", "get-url", "origin"])?;
        repo_from_url(&url).ok_or_else(|| {
            Stop::new(
                "wrong-repo",
                format!("origin {url} is not a GitHub repository"),
            )
        })
    }

    fn head(&self) -> Step<Head> {
        Ok(Head {
            commit: self.git(&["rev-parse", "HEAD"])?,
            branch: self.git(&["branch", "--show-current"])?,
            clean: self
                .git(&["status", "--porcelain", "--untracked-files=no"])?
                .is_empty(),
        })
    }

    fn tree(&self, commit: &str) -> Step<String> {
        self.git(&["rev-parse", &format!("{commit}^{{tree}}")])
    }

    fn file_at(&self, commit: &str, path: &str) -> Step<Option<Vec<u8>>> {
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(["show", &format!("{commit}:{path}")])
            .output()
            .map_err(|e| Stop::new("tool-missing", format!("git: {e}")))?;
        Ok(out.status.success().then_some(out.stdout))
    }

    fn fetch(&self, branch: &str) -> Step<String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .args(["fetch", "--quiet", "origin", branch])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // A network call: bounded like every other external operation.
        let out = super::util::output_bounded(&mut cmd, None, std::time::Duration::from_secs(300))
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut {
                    Stop::new("network", format!("git fetch origin {branch}: {e}"))
                } else {
                    Stop::new("tool-missing", format!("git: {e}"))
                }
            })?;
        if !out.status.success() {
            return Err(Stop::new(
                "network",
                format!(
                    "git fetch origin {branch}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        self.git(&["rev-parse", "FETCH_HEAD"])
    }

    fn is_ancestor(&self, ancestor: &str, commit: &str) -> Step<bool> {
        Ok(Command::new("git")
            .current_dir(&self.root)
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()
            .map_err(|e| Stop::new("tool-missing", format!("git: {e}")))?
            .success())
    }

    fn checkout(&self, commit: &str, dir: &Path) -> Step<PathBuf> {
        if dir.join(".git").exists() {
            let head = Command::new("git")
                .current_dir(dir)
                .args(["rev-parse", "HEAD"])
                .output();
            let clean = Command::new("git")
                .current_dir(dir)
                .args(["status", "--porcelain"])
                .output();
            if let (Ok(h), Ok(c)) = (head, clean) {
                if String::from_utf8_lossy(&h.stdout).trim() == commit && c.stdout.is_empty() {
                    return Ok(dir.to_path_buf());
                }
            }
            self.remove_checkout(dir);
        }
        self.git(&[
            "worktree",
            "add",
            "--force",
            "--detach",
            &dir.to_string_lossy(),
            commit,
        ])?;
        Ok(dir.to_path_buf())
    }

    fn remove_checkout(&self, dir: &Path) {
        let _ = Command::new("git")
            .current_dir(&self.root)
            .args(["worktree", "remove", "--force"])
            .arg(dir)
            .output();
    }

    fn config_get(&self, key: &str) -> Option<String> {
        self.git(&["config", "--local", "--get", key])
            .ok()
            .filter(|v| !v.is_empty())
    }

    fn config_set(&self, key: &str, value: &str) {
        let _ = self.git(&["config", "--local", key, value]);
    }
}

/// Uses the gates-owned planner and verifier in this process. The JSON contract
/// stays the same, without depending on a second executable launch mid-release.
pub struct LocalTools;

impl Tools for LocalTools {
    fn release_plan(&self, root: &Path) -> Step<Vec<u8>> {
        let result =
            crate::manifest::load(root).and_then(|m| crate::gates::release_plan::create(&m));
        let plan = result.map_err(|e| {
            let message = format!("{e:#}");
            let code = if message.contains("pending") || message.contains("pin") {
                "pin-pending"
            } else {
                "manifest-stale"
            };
            Stop::new(code, message)
        })?;
        let mut bytes = serde_json::to_vec_pretty(&plan)
            .map_err(|e| Stop::new("manifest-stale", e.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn verify_ci(
        &self,
        root: &Path,
        plan: &Path,
        repo: &str,
        run_id: u64,
        out: &Path,
    ) -> Step<(i32, Vec<u8>)> {
        let status = crate::gates::release_verify::run(root, plan, repo, run_id, out)
            .map_err(|e| Stop::new("ci-unavailable", format!("CI evidence verifier: {e:#}")))?;
        let code = if status == ExitCode::SUCCESS {
            0
        } else if status == ExitCode::from(1) {
            1
        } else {
            2
        };
        let bytes = std::fs::read(out).unwrap_or_default();
        Ok((code, bytes))
    }
}

#[cfg(test)]
mod local_tools_tests {
    use super::{LocalTools, Tools};

    #[test]
    fn plan_keeps_the_gate_json_contract() {
        let bytes = LocalTools.release_plan(&crate::gates::root()).unwrap();
        assert!(bytes.ends_with(b"\n"));
        let plan: crate::release::plan::Plan = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(plan.schema, 1);
        assert_eq!(plan.gate, "release");
    }

    #[test]
    fn verifier_returns_an_evidence_envelope_without_spawning_xtask() {
        let scratch = tempfile::tempdir().unwrap();
        let out = scratch.path().join("verified.json");
        let (code, bytes) = LocalTools
            .verify_ci(
                &crate::gates::root(),
                &scratch.path().join("missing-plan.json"),
                "prettysmartdev/awman",
                1,
                &out,
            )
            .unwrap();
        assert_eq!(code, 2);
        assert_eq!(bytes, std::fs::read(out).unwrap());
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["reason_code"], "evidence-unavailable");
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn sleep(&self, seconds: u64) {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
    }
}

pub struct TtyPrompt {
    pub yes: bool,
}

impl Prompt for TtyPrompt {
    fn mode(&self) -> &'static str {
        if self.yes {
            "yes-flag"
        } else {
            "interactive"
        }
    }
    fn confirm(&self, summary: &str) -> bool {
        println!("{summary}");
        if self.yes {
            println!("Publication confirmed by YES=1.");
            return true;
        }
        print!("Publish this release? [y/N] ");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_urls_resolve_to_owner_and_name_only() {
        for url in [
            "https://github.com/prettysmartdev/awman.git",
            "git@github.com:prettysmartdev/awman.git",
            "ssh://git@github.com/prettysmartdev/awman",
        ] {
            assert_eq!(repo_from_url(url).as_deref(), Some("prettysmartdev/awman"));
        }
        assert_eq!(repo_from_url("https://example.com/a/b"), None);
        assert_eq!(repo_from_url("https://github.com/a/b/c"), None);
    }
}
