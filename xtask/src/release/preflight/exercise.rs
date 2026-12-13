//! Minimal owned service operations. The artifact runner owns the same reservation protocol.
use super::record::{Cleanup, Ownership};
use crate::release::{
    error::{Step, Stop},
    runtime_smoke::sbx::Target,
    util::{private_dir, read_json, sha256_file, valid_ssh_destination, write_json},
    world::{BuilderFacts, ExerciseOps, ExerciseOutcome, ExerciseReq, KitInput},
};
use crate::test::runtime_owned::{self, Reservation, Service};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub fn unique() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("operating system entropy");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
/// Files avoid pipe-drain deadlocks. Every local child gets an owned process group;
/// interruption/deadline kills and waits before returning to independent cleanup.
pub fn output(
    c: &mut Command,
    deadline: Instant,
    interrupted: &AtomicBool,
    dir: &Path,
) -> Step<Output> {
    private_dir(dir)?;
    if interrupted.load(Ordering::SeqCst) {
        return Err(Stop::new(
            "interrupted",
            "interrupted before starting operation",
        ));
    }
    if Instant::now() >= deadline {
        return Err(Stop::new("timeout", "operation deadline expired"));
    }
    let id = unique();
    write_json(
        &dir.join(format!("{id}.process-intent.json")),
        &serde_json::json!({
            "schema": 1, "started": awman_time::Utc::now(),
            "deadline_ms": deadline.saturating_duration_since(Instant::now()).as_millis(),
            "pid": null
        }),
    )?;
    let capture = |suffix: &str| {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(dir.join(format!("{id}.{suffix}")))
    };
    let mut stdout = capture("stdout").map_err(anyhow::Error::from)?;
    let mut stderr = capture("stderr").map_err(anyhow::Error::from)?;
    c.stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(anyhow::Error::from)?)
        .stderr(stderr.try_clone().map_err(anyhow::Error::from)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = c
        .spawn()
        .map_err(|e| Stop::new("tool-missing", e.to_string()))?;
    // Creation intent is already durable when an operation reaches this point.
    let pid_path = dir.join(format!("{id}.process.json"));
    if let Err(e) = write_json(
        &pid_path,
        &serde_json::json!({"pid":child.id(),"started":awman_time::Utc::now()}),
    ) {
        kill(&mut child);
        return Err(e.into());
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                kill(&mut child);
                break s;
            }
            Ok(None) => {}
            Err(e) => {
                kill(&mut child);
                return Err(Stop::new("state-corrupt", e.to_string()));
            }
        }
        if interrupted.load(Ordering::SeqCst) || Instant::now() >= deadline {
            kill(&mut child);
            return Err(Stop::new(
                if interrupted.load(Ordering::SeqCst) {
                    "interrupted"
                } else {
                    "timeout"
                },
                "owned command stopped and drained",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout.rewind().map_err(anyhow::Error::from)?;
    stderr.rewind().map_err(anyhow::Error::from)?;
    // Bound retained diagnostic memory; raw output stays in the private directory.
    stdout
        .take(1024 * 1024)
        .read_to_end(&mut out)
        .map_err(anyhow::Error::from)?;
    stderr
        .take(1024 * 1024)
        .read_to_end(&mut err)
        .map_err(anyhow::Error::from)?;
    Ok(Output {
        status,
        stdout: out,
        stderr: err,
    })
}
fn kill(child: &mut std::process::Child) {
    #[cfg(unix)]
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
    let _ = child.kill();
    let _ = child.wait();
}
fn successful(out: Output, code: &str) -> Step<Vec<u8>> {
    if !out.status.success() {
        return Err(Stop::new(
            code,
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(out.stdout)
}
pub struct RealOps {
    pub ssh: PathBuf,
    /// Remote scratch base for owned SBX roots (production `/tmp`).
    pub remote_tmp: String,
}
impl Default for RealOps {
    fn default() -> Self {
        Self {
            ssh: "ssh".into(),
            remote_tmp: crate::release::runtime_smoke::sbx::REMOTE_TMP.into(),
        }
    }
}
struct Apple<'a> {
    cli: PathBuf,
    deadline: Instant,
    interrupted: &'a AtomicBool,
    dir: &'a Path,
}
fn locate(name: &str) -> Step<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(name))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| Stop::new("tool-missing", format!("{name} CLI missing")))
}
/// Match RuntimeService's allowlist; no context/config/API override reaches a CLI.
fn service_command(cli: &Path) -> Command {
    let mut c = Command::new(cli);
    c.env_clear();
    for key in [
        "HOME",
        "PATH",
        "XDG_RUNTIME_DIR",
        "TMPDIR",
        "SystemRoot",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
    ] {
        if let Some(v) = std::env::var_os(key) {
            c.env(key, v);
        }
    }
    c
}
impl Service for Apple<'_> {
    fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut c = service_command(&self.cli);
        c.args(args);
        successful(
            output(
                &mut c,
                self.deadline.min(Instant::now() + Duration::from_secs(20)),
                self.interrupted,
                self.dir,
            )?,
            "apple-service-unavailable",
        )
        .map_err(Into::into)
    }
}
#[derive(Serialize, Deserialize)]
struct Intent {
    schema: u32,
    kind: String,
    name: String,
    root: String,
    destination: Option<String>,
    started: awman_time::DateTime<awman_time::Utc>,
}
fn intent(req: &ExerciseReq, kind: &str, destination: Option<&str>) -> Step<Intent> {
    private_dir(req.dir)?;
    let token = unique();
    let i = Intent {
        schema: 1,
        kind: kind.into(),
        name: format!("awman-preflight-{token}"),
        root: format!("/tmp/awp-{token}"),
        destination: destination.map(str::to_owned),
        started: awman_time::Utc::now(),
    };
    write_json(&req.dir.join("intent.json"), &i)?;
    Ok(i)
}
fn finish(
    req: &ExerciseReq,
    result: Step,
    mut cleanup: Cleanup,
    resources: Vec<String>,
    identity: BTreeMap<String, String>,
) -> ExerciseOutcome {
    let ownership = req.dir.join("intent.json").exists().then(|| Ownership {
        intent: "intent.json".into(),
        resources,
        pids: process_pids(req.dir),
    });
    if cleanup == Cleanup::Verified || (cleanup == Cleanup::NotNeeded && ownership.is_some()) {
        if let Err(e) = write_json(
            &req.dir.join("done.json"),
            &serde_json::json!({"cleanup_verified":true}),
        ) {
            cleanup = Cleanup::Unverified {
                detail: format!("cleanup readback passed but done marker could not persist: {e}"),
            };
        }
    }
    ExerciseOutcome {
        result,
        identity,
        ownership,
        cleanup,
        not_exercised: None,
    }
}
pub fn process_pids(dir: &Path) -> Vec<u32> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let p = e.ok()?.path();
            if !p.file_name()?.to_str()?.ends_with(".process.json") {
                return None;
            }
            let v: serde_json::Value = read_json(&p).ok()?;
            v["pid"].as_u64().and_then(|p| u32::try_from(p).ok())
        })
        .collect()
}
impl RealOps {
    pub fn apple_service(&self, req: &ExerciseReq) -> Step<BTreeMap<String, String>> {
        let cli = locate("container")?;
        let service = Apple {
            cli: cli.clone(),
            deadline: Instant::now() + req.deadline,
            interrupted: req.interrupted,
            dir: req.dir,
        };
        let (version, server) = runtime_owned::versions("apple", &service)
            .map_err(|e| Stop::new("apple-service-unavailable", e.to_string()))?;
        Ok(BTreeMap::from([
            ("cli_path".into(), cli.display().to_string()),
            ("cli_sha256".into(), sha256_file(&cli)?),
            ("cli_version".into(), version),
            ("service_version".into(), server),
        ]))
    }
    pub fn docker_engine(&self, dest: &str, req: &ExerciseReq) -> Step<BTreeMap<String, String>> {
        let bytes = self.ssh(
            dest,
            DOCKER_ENGINE,
            &[],
            Instant::now() + req.deadline,
            req.interrupted,
            req.dir,
        )?;
        let mut rows = String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect::<BTreeMap<_, _>>();
        if !rows.contains_key("endpoint") || !rows.contains_key("server_version") {
            return Err(Stop::new(
                "docker-daemon-unavailable",
                "normalized endpoint did not report an Engine API version",
            ));
        }
        rows.insert(
            "normalization".into(),
            "DOCKER_CONTEXT/DOCKER_CONFIG/DOCKER_API_VERSION removed".into(),
        );
        Ok(rows)
    }
    /// Read-only boot and account identity of the Linux host (cache binding).
    pub fn linux_boot(&self, dest: &str, req: &ExerciseReq) -> Step<BTreeMap<String, String>> {
        let bytes = self.ssh(
            dest,
            LINUX_BOOT,
            &[],
            Instant::now() + Duration::from_secs(20).min(req.deadline),
            req.interrupted,
            req.dir,
        )?;
        Ok(String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|l| l.split_once('='))
            .filter(|(k, v)| ["boot_id", "account"].contains(k) && !v.is_empty())
            .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
            .collect())
    }
    fn ssh(
        &self,
        dest: &str,
        script: &str,
        args: &[&str],
        deadline: Instant,
        flag: &AtomicBool,
        dir: &Path,
    ) -> Step<Vec<u8>> {
        if !valid_ssh_destination(dest) {
            return Err(Stop::new("usage", "invalid SSH destination"));
        }
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let payload = std::iter::once("sh -c".to_owned())
            .chain(std::iter::once(quote(script)))
            .chain(std::iter::once("sh".into()))
            .chain(args.iter().map(|s| quote(s)))
            .collect::<Vec<_>>()
            .join(" ");
        let mut c = Command::new(&self.ssh);
        c.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=4",
            dest,
            &payload,
        ]);
        successful(
            output(&mut c, deadline, flag, dir)?,
            "linux-host-prerequisite",
        )
    }
}
impl ExerciseOps for RealOps {
    fn apple_lifecycle(&self, image: &Path, req: &ExerciseReq) -> ExerciseOutcome {
        let mut resources = Vec::new();
        let mut identity = BTreeMap::new();
        let result = (|| {
            if req.interrupted.load(Ordering::SeqCst) {
                return Err(Stop::new("interrupted", "interrupted before allocation"));
            }
            let cli = locate("container")?;
            let i = intent(req, "apple", None)?;
            let owner = i.name.strip_prefix("awman-preflight-").unwrap();
            let mut r = Reservation {
                schema: 1,
                runtime: "apple".into(),
                owner: format!("awr-{owner}"),
                project: format!("awsmoke-{owner}"),
                image_tag: format!("awman-smoke/guest:awr-{owner}"),
                label: format!("awman.release.smoke.owner=awr-{owner}"),
                root: req.dir.canonicalize().map_err(anyhow::Error::from)?,
                deadline: (awman_time::Utc::now()
                    + awman_time::Duration::seconds(req.deadline.as_secs() as i64))
                .to_rfc3339(),
                cli_path: cli.clone(),
                cli_sha256: sha256_file(&cli)?,
                engine: None,
                armed: false,
            };
            r.write(req.dir)?;
            let service = Apple {
                cli,
                deadline: Instant::now() + req.deadline,
                interrupted: req.interrupted,
                dir: req.dir,
            };
            if runtime_owned::inventory(&r, &service)?.len() != 0 {
                return Err(Stop::new(
                    "apple-service-unavailable",
                    "reserved name collision; no resource claimed",
                ));
            }
            r.armed = true;
            r.write(req.dir)?;
            resources.extend([i.name.clone(), r.image_tag.clone()]);
            identity.insert("cli_sha256".into(), r.cli_sha256.clone());
            let archive = req.dir.join("fixture.tar");
            runtime_owned::private_archive(image, &archive, &r.image_tag, false)?;
            service.output(&[
                "image",
                "load",
                "--input",
                archive.to_str().context("fixture path")?,
            ])?;
            // Use the same local-store readback as the exact-artifact fixture:
            // a successful load exit alone must never trigger a registry fallback.
            if !runtime_owned::inventory(&r, &service)?
                .images
                .contains(&r.image_tag)
            {
                return Err(Stop::new("apple-service-unavailable", "pinned fixture did not install its private local tag; no network fallback permitted"));
            }
            service.output(&[
                "create",
                "--name",
                &i.name,
                &r.image_tag,
                "/bin/sh",
                "-c",
                "sleep 90",
            ])?;
            service.output(&["start", &i.name])?;
            service.output(&["exec", &i.name, "/bin/true"])?;
            Ok(())
        })();
        let no_client_started = process_pids(req.dir).is_empty()
            && result.as_ref().is_err_and(|error| {
                matches!(
                    error.code.as_str(),
                    "tool-missing" | "interrupted" | "timeout"
                )
            });
        let cleanup = if no_client_started {
            Cleanup::NotNeeded
        } else if req.dir.join("intent.json").exists() {
            self.reconcile(&req.dir.join("intent.json"), req.cleanup_deadline)
        } else {
            Cleanup::NotNeeded
        };
        finish(req, result, cleanup, resources, identity)
    }
    fn linux_access(
        &self,
        destination: &str,
        predecessor_sha256: Option<&str>,
        req: &ExerciseReq,
    ) -> ExerciseOutcome {
        let mut resources = Vec::new();
        let mut identity = BTreeMap::new();
        let result = (|| {
            if req.interrupted.load(Ordering::SeqCst) {
                return Err(Stop::new("interrupted", "interrupted before allocation"));
            }
            if predecessor_sha256.is_some_and(|s| !crate::release::util::is_sha256(s)) {
                return Err(Stop::new("pin-pending", "invalid predecessor digest"));
            }
            let i = intent(req, "linux", Some(destination))?;
            resources.push(i.root.clone());
            let bytes = self.ssh(
                destination,
                LINUX_ACCESS,
                &[&i.root, &i.name, predecessor_sha256.unwrap_or("")],
                Instant::now() + req.deadline,
                req.interrupted,
                req.dir,
            )?;
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Some((key, value)) = line.split_once('=') {
                    if ["boot_id", "arch", "account", "predecessor"].contains(&key) {
                        identity.insert(key.to_owned(), value.to_owned());
                    }
                }
            }
            Ok(())
        })();
        let no_client_started = process_pids(req.dir).is_empty()
            && result.as_ref().is_err_and(|error| {
                matches!(
                    error.code.as_str(),
                    "tool-missing" | "interrupted" | "timeout"
                )
            });
        let cleanup = if no_client_started {
            Cleanup::NotNeeded
        } else if req.dir.join("intent.json").exists() {
            self.reconcile(&req.dir.join("intent.json"), req.cleanup_deadline)
        } else {
            Cleanup::NotNeeded
        };
        finish(req, result, cleanup, resources, identity)
    }
    fn sbx_kit_build(
        &self,
        target: &Target,
        input: &KitInput,
        req: &ExerciseReq,
    ) -> ExerciseOutcome {
        use crate::sbx_validation::release::kit_build as kb;
        let mut identity = BTreeMap::new();
        let mut resources = Vec::new();
        let not_exercised = |reason: &str| ExerciseOutcome {
            result: Ok(()),
            identity: BTreeMap::new(),
            ownership: None,
            cleanup: Cleanup::NotNeeded,
            not_exercised: Some(reason.into()),
        };
        let Some(sha) = input
            .sha256
            .as_deref()
            .filter(|s| crate::release::util::is_sha256(s))
        else {
            return not_exercised("no verified diagnostic input");
        };
        if matches!(target, Target::Local) && !input.local.as_ref().is_some_and(|p| p.is_file()) {
            return not_exercised("no verified diagnostic input");
        }
        if req.interrupted.load(Ordering::SeqCst) {
            return ExerciseOutcome {
                result: Err(Stop::new("interrupted", "interrupted before allocation")),
                identity,
                ownership: None,
                cleanup: Cleanup::NotNeeded,
                not_exercised: None,
            };
        }
        let destination = match target {
            Target::Ssh { destination } => Some(destination.as_str()),
            Target::Local => None,
        };
        let i = match intent(req, "sbx-kit", destination) {
            Ok(i) => i,
            Err(e) => {
                return ExerciseOutcome {
                    result: Err(e),
                    identity,
                    ownership: None,
                    cleanup: Cleanup::NotNeeded,
                    not_exercised: None,
                }
            }
        };
        resources.push(i.name.clone());
        let built = kb::kit_build(
            target,
            &kb::KitBuildReq {
                dir: req.dir,
                name: &i.name,
                agent: &input.agent,
                input: match (target, &input.local) {
                    (Target::Local, Some(path)) => kb::KitInput::Local { path, sha256: sha },
                    _ => kb::KitInput::Remote { sha256: sha },
                },
                deadline: Instant::now() + req.deadline,
                interrupted: req.interrupted,
                ssh: &self.ssh,
                remote_tmp: &self.remote_tmp,
            },
        );
        let result = match &built {
            Ok(b) if !b.input_present && b.blocked.is_none() => Ok(()),
            Ok(b) => {
                identity.insert("cli_sha256".into(), b.cli_sha256.clone());
                identity.insert("cli_version".into(), b.cli_version.clone());
                identity.insert("predecessor_sha256".into(), sha.into());
                identity.insert("builder".into(), kb::builder::NAME.into());
                identity.insert(
                    "host_cleanup_verified".into(),
                    b.cleanup_verified.to_string(),
                );
                if !b.ready_sandbox.is_empty() {
                    resources.push(b.ready_sandbox.clone());
                }
                if let Some(code) = &b.blocked {
                    Err(Stop::new(
                        match code.as_str() {
                            "sbx-cli-missing" => "sbx-cli-missing",
                            "sbx-not-signed-in" => "sbx-not-signed-in",
                            "sbx-name-occupied" => "sbx-name-occupied",
                            _ => "sbx-smoke-blocked",
                        },
                        format!("kit build prerequisite: {code}"),
                    ))
                } else if b.passed() {
                    Ok(())
                } else if kb::builder_storage_fault(&b.output) {
                    Err(Stop::new(
                        "sbx-builder-storage",
                        format!(
                            "predecessor kit build exited {:?}: {}",
                            b.ready_exit,
                            b.output.trim()
                        ),
                    ))
                } else {
                    // Environment readiness with a diagnostic input, never a product verdict.
                    Err(Stop::new(
                        "sbx-smoke-blocked",
                        format!(
                            "predecessor kit build exited {:?}, ready={}, runtime={:?}: {}",
                            b.ready_exit,
                            b.ready,
                            b.runtime_kind,
                            b.output.trim()
                        ),
                    ))
                }
            }
            Err(e) => Err(Stop::new(kb::error_code(e), format!("{e:#}"))),
        };
        let input_absent = built
            .as_ref()
            .is_ok_and(|b| !b.input_present && b.blocked.is_none());
        // Independent cleanup and readback, also after a pass reported by the host.
        let cleanup = self.reconcile(&req.dir.join("intent.json"), req.cleanup_deadline);
        let mut out = finish(req, result, cleanup, resources, identity);
        if input_absent && out.cleanup == Cleanup::Verified {
            out.not_exercised = Some("no verified diagnostic input".into());
        }
        out
    }
    fn sbx_builder_inspect(&self, target: &Target) -> Step<BuilderFacts> {
        use crate::sbx_validation::release::kit_build as kb;
        let dir = tempfile::tempdir().map_err(anyhow::Error::from)?;
        let ident = crate::release::runtime_smoke::sbx::cli_identity(target, &self.ssh)
            .map_err(|(code, m)| Stop::new("sbx-smoke-blocked", format!("{code}: {m}")))?;
        let raw = kb::builder_listing(target, &self.ssh, &self.remote_tmp, dir.path())
            .map_err(|e| Stop::new("sbx-not-signed-in", format!("{e:#}")))?;
        let f = kb::parse_listing(&raw)
            .map_err(|e| Stop::new("sbx-smoke-blocked", format!("{e:#}")))?;
        Ok(BuilderFacts {
            coordinated: false, // SBX currently exposes no qualified exclusive builder operation.
            target: target.clone(),
            account: match target {
                Target::Ssh { destination } => destination
                    .split_once('@')
                    .map(|(u, _)| u.to_owned())
                    .unwrap_or_default(),
                Target::Local => std::env::var("USER").unwrap_or_else(|_| "local".into()),
            },
            cli_sha256: ident.sha256,
            cli_version: ident.version,
            builder: f.builder.clone(),
            state: if f.builder.is_some() {
                f.builder_state.clone()
            } else {
                "unknown".into()
            },
            active: f.active,
            unknown_rows: f.unknown_rows + f.builder_rows.saturating_sub(1),
            storage: crate::release::world::StorageState::Unknown,
            free_mb: None,
            evidence_sha256: crate::evidence::digest::sha256(&raw),
            unrelated: f.others,
        })
    }
    fn sbx_builder_restart(
        &self,
        target: &Target,
        facts: &BuilderFacts,
        req: &ExerciseReq,
    ) -> Step<BuilderFacts> {
        use crate::sbx_validation::release::kit_build as kb;
        if !facts.coordinated {
            return Err(Stop::new("sbx-builder-storage", "service-supported builder coordination unavailable; operator must stop only the identified kit builder when idle, without deleting cache or volume"));
        }
        if facts.builder.as_deref() != Some(kb::builder::NAME) {
            return Err(Stop::new(
                "sbx-builder-busy",
                "builder not identified; restart refused",
            ));
        }
        private_dir(req.dir)?;
        kb::builder_stop(target, &self.ssh, req.dir, req.interrupted)
            .map_err(|e| Stop::new("sbx-builder-storage", format!("builder stop: {e:#}")))?;
        self.sbx_builder_inspect(target)
    }
    fn reconcile(&self, path: &Path, budget: Duration) -> Cleanup {
        let result: Step = (|| {
            let i: Intent = read_json(path)?;
            let token = i
                .name
                .strip_prefix("awman-preflight-")
                .ok_or_else(|| Stop::new("state-corrupt", "invalid ownership name"))?;
            if i.schema != 1
                || token.len() != 16
                || !token.bytes().all(|b| b.is_ascii_hexdigit())
                || i.root != format!("/tmp/awp-{token}")
            {
                return Err(Stop::new(
                    "state-corrupt",
                    "invalid retained ownership intent",
                ));
            }
            let dir = path.parent().unwrap();
            let flag = AtomicBool::new(false);
            let deadline = Instant::now() + budget;
            match i.kind.as_str() {
                "apple" => {
                    // No service mutation is possible before the reservation is persisted.
                    if !dir.join("runtime-owned.json").exists() {
                        return Ok(());
                    }
                    let r = Reservation::read(dir, dir)?;
                    if sha256_file(&r.cli_path)? != r.cli_sha256 {
                        return Err(Stop::new(
                            "apple-service-unavailable",
                            "reserved CLI bytes changed; cleanup refused",
                        ));
                    }
                    let cli = Apple {
                        cli: r.cli_path.clone(),
                        deadline,
                        interrupted: &flag,
                        dir,
                    };
                    runtime_owned::reconcile(&r, &cli, dir)?;
                }
                "sbx-kit" => {
                    let target = match i.destination.as_deref() {
                        Some(d) => Target::Ssh {
                            destination: d.to_owned(),
                        },
                        None => Target::Local,
                    };
                    crate::sbx_validation::release::kit_build::kit_build_reconcile(
                        &target,
                        dir,
                        &i.name,
                        &self.ssh,
                        &self.remote_tmp,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .map_err(|e| Stop::new("preflight-cleanup-unverified", format!("{e:#}")))?;
                }
                "linux" => {
                    let dest = i
                        .destination
                        .as_deref()
                        .ok_or_else(|| Stop::new("state-corrupt", "missing cleanup host"))?;
                    self.ssh(dest, LINUX_CLEAN, &[&i.root, &i.name], deadline, &flag, dir)?;
                    let out = self.ssh(dest, LINUX_ABSENT, &[&i.root], deadline, &flag, dir)?;
                    if out != b"absent\n" {
                        return Err(Stop::new(
                            "preflight-cleanup-unverified",
                            "independent root readback did not prove absence",
                        ));
                    }
                }
                _ => return Err(Stop::new("state-corrupt", "unknown preflight intent kind")),
            }
            Ok(())
        })();
        match result {
            Ok(()) => Cleanup::Verified,
            Err(e) => Cleanup::Unverified { detail: e.message },
        }
    }
}
// Remote operations have their own deadline even if the SSH response is lost.
// Atomic mkdir plus a separate marker claim prevents cleanup of an occupied path.
const DOCKER_ENGINE: &str = r#"set -eu
unset DOCKER_CONTEXT DOCKER_CONFIG DOCKER_API_VERSION
export DOCKER_HOST="${DOCKER_HOST-unix:///var/run/docker.sock}"
printf 'endpoint=%s\n' "$DOCKER_HOST"
printf 'server_version='
timeout --kill-after=5 20 docker version --format '{{.Server.Version}}'
"#;
const LINUX_BOOT: &str = r#"set -eu
printf 'boot_id=%s\n' "$(cat /proc/sys/kernel/random/boot_id)"
printf 'account=%s\n' "$(id -un)"
"#;
const LINUX_ACCESS: &str = r#"set -eu
root=$1; owner=$2; sha=$3
[ -r /dev/kvm ] && [ -w /dev/kvm ]
printf 'boot_id=%s\n' "$(cat /proc/sys/kernel/random/boot_id)"
printf 'arch=%s\n' "$(uname -m)"
printf 'account=%s\n' "$(id -un)"
umask 077
mkdir -m 700 "$root"
printf '%s\n' "$owner" > "$root/owner"
trap 'printf done > "$root/done"' EXIT
timeout --kill-after=2 40 sh -c '
  root=$1; sha=$2
  dd if=/dev/zero of="$root/probe" bs=1024 count=1024 2>/dev/null
  [ "$(wc -c < "$root/probe")" -eq 1048576 ]
  [ "$(sha256sum "$root/probe" | cut -d" " -f1)" = 30e14955ebf1352266dc2ff8067e68104607e750abb9d3b36582b8af909fcb58 ]
  if [ -n "$sha" ]; then
    exe="$HOME/.cache/awman-release/fixtures/$sha"
    if [ -f "$exe" ]; then
      [ "$(sha256sum "$exe" | cut -d" " -f1)" = "$sha" ] && [ -x "$exe" ]
      "$exe" --version
      printf 'predecessor=executed\n'
    else
      printf 'predecessor=not-cached\n'
    fi
  else
    printf 'predecessor=not-selected\n'
  fi
' sh "$root" "$sha"
"#;
const LINUX_CLEAN: &str = r#"set -eu
root=$1; owner=$2
if [ -e "$root" ] || [ -L "$root" ]; then
  [ ! -L "$root" ] && [ -O "$root" ] && [ -f "$root/owner" ] && [ "$(cat "$root/owner")" = "$owner" ]
  i=0
  while [ ! -f "$root/done" ] && [ $i -lt 45 ]; do sleep 1; i=$((i+1)); done
  [ -f "$root/done" ]
  rm -rf -- "$root"
fi
"#;
const LINUX_ABSENT: &str = r#"set -eu
[ ! -e "$1" ] && [ ! -L "$1" ] && printf 'absent\n'
"#;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    /// hygiene-allow(H2): invokes the production subprocess owner under a private TestSandbox environment to prove its deadline, persisted PID and independent reap; an OwnedCommand would bypass the boundary under test.
    fn owned_subprocess_is_killed_and_reaped_on_deadline_or_interrupt() {
        use awman_test_support::{TestCase, TestSandbox};
        use std::sync::Arc;
        for interrupt in [false, true] {
            let s = TestSandbox::for_test(TestCase::component(
                "release::preflight::exercise::process_drain",
            ));
            let dir = s.root().join("operation");
            let flag = Arc::new(AtomicBool::new(false));
            let sender = interrupt.then(|| {
                let flag = flag.clone();
                let dir = dir.clone();
                std::thread::spawn(move || {
                    awman_test_support::wait_for(
                        "owned child PID persisted",
                        Duration::from_secs(5),
                        || (!process_pids(&dir).is_empty()).then_some(()),
                    );
                    flag.store(true, Ordering::SeqCst);
                })
            });
            let mut c = Command::new("sh");
            c.env_clear()
                .envs(s.env().iter())
                .args(["-c", "exec sleep 300"]);
            let start = Instant::now();
            let budget = if interrupt {
                Duration::from_secs(10)
            } else {
                Duration::from_millis(150)
            };
            let e = output(&mut c, start + budget, &flag, &dir).unwrap_err();
            if let Some(sender) = sender {
                sender.join().unwrap();
            }
            assert_eq!(e.code, if interrupt { "interrupted" } else { "timeout" });
            assert!(start.elapsed() < Duration::from_secs(5));
            let pids = process_pids(&dir);
            assert_eq!(pids.len(), 1);
            assert!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pids[0] as i32), None).is_err(),
                "owned leader was not reaped"
            );
            s.finish();
        }
    }
    #[cfg(unix)]
    #[test]
    fn docker_payload_addresses_the_native_endpoint_with_conflicting_context_on_mac_or_linux() {
        use awman_test_support::{TestCase, TestSandbox};
        use std::os::unix::fs::PermissionsExt;
        let mut s = TestSandbox::for_test(TestCase::component(
            "release::preflight::exercise::docker_endpoint",
        ));
        let docker = s.bin().join("docker");
        fs::write(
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
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        s.register_exe("docker", &docker);
        // The payload executes on Linux in production. Supply its GNU timeout
        // syntax on the Mac; the production process owner bounds fake SSH.
        let timeout = s.bin().join("timeout");
        fs::write(&timeout, "#!/bin/sh\nshift 2\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&timeout, fs::Permissions::from_mode(0o700)).unwrap();
        s.register_exe("timeout", &timeout);
        for endpoint in [None, Some("unix:///tmp/release docker.sock")] {
            let expected = endpoint.unwrap_or("unix:///var/run/docker.sock");
            let ssh = s.bin().join("ssh");
            let host = endpoint
                .map(|h| format!("DOCKER_HOST='{h}' "))
                .unwrap_or_default();
            fs::write(&ssh, format!(
                "#!/bin/sh\nset -eu\nshift 8\n[ \"$1\" = build@host ]\nshift\nexec env -i PATH='{}:/usr/bin:/bin' DOCKER_CONTEXT=unrelated DOCKER_CONFIG=unrelated DOCKER_API_VERSION=1.24 EXPECTED_ENGINE='{expected}' {host}sh -c \"$1\"\n",
                s.bin().display()
            )).unwrap();
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
            let dir = s.work().join(if endpoint.is_some() {
                "explicit"
            } else {
                "default"
            });
            let flag = AtomicBool::new(false);
            let req = ExerciseReq {
                dir: &dir,
                deadline: Duration::from_secs(5),
                cleanup_deadline: Duration::from_secs(5),
                interrupted: &flag,
            };
            let ops = RealOps {
                ssh,
                ..RealOps::default()
            };
            let out = ops.docker_engine("build@host", &req).unwrap();
            assert_eq!(out.get("endpoint").map(String::as_str), Some(expected));
            assert_eq!(
                out.get("server_version").map(String::as_str),
                Some("29.0.0")
            );
        }
        s.finish();
    }
    #[cfg(unix)]
    #[test]
    fn a_lost_ssh_response_reconciles_the_original_allocation_without_recreating_it() {
        use awman_test_support::{TestCase, TestSandbox};
        use std::os::unix::fs::PermissionsExt;
        let s = TestSandbox::for_test(TestCase::component(
            "release::preflight::exercise::lost_ssh",
        ));
        let ssh = s.bin().join("ssh");
        // Simulate allocation followed by a lost response. Cleanup/absence run
        // their actual production payload through this same transport.
        fs::write(
            &ssh,
            r#"#!/bin/sh
set -eu
shift 8
[ "$1" = build@host ]
shift
payload=$1
case "$payload" in
  *'/dev/kvm'*)
    eval "set -- $payload"
    root=$5; owner=$6
    umask 077
    mkdir -m 700 "$root"
    printf '%s\n' "$owner" > "$root/owner"
    printf done > "$root/done"
    exit 255
    ;;
  *) exec sh -c "$payload" ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let ops = RealOps {
            ssh,
            ..RealOps::default()
        };
        let dir = s.work().join("operation");
        let flag = AtomicBool::new(false);
        let req = ExerciseReq {
            dir: &dir,
            deadline: Duration::from_secs(5),
            cleanup_deadline: Duration::from_secs(5),
            interrupted: &flag,
        };
        let out = ops.linux_access("build@host", None, &req);
        assert!(out.result.is_err(), "lost response became readiness proof");
        assert_eq!(out.cleanup, Cleanup::Verified);
        let original: Intent = read_json(&dir.join("intent.json")).unwrap();
        assert!(!Path::new(&original.root).exists());
        let first_name = original.name;
        assert_eq!(
            ops.reconcile(&dir.join("intent.json"), Duration::from_secs(5)),
            Cleanup::Verified
        );
        let retained: Intent = read_json(&dir.join("intent.json")).unwrap();
        assert_eq!(retained.name, first_name);
        assert!(dir.join("done.json").is_file());
        s.finish();
    }
    #[test]
    fn service_command_removes_ambient_runtime_overrides_on_every_controller_os() {
        let c = service_command(Path::new("/example/container"));
        for key in ["DOCKER_CONTEXT", "DOCKER_CONFIG", "DOCKER_API_VERSION"] {
            assert!(!c.get_envs().any(|(name, _)| name == key));
        }
    }
    #[test]
    fn reconciliation_rejects_an_unrecognised_intent_without_calling_a_service() {
        use awman_test_support::{TestCase, TestSandbox};
        let s = TestSandbox::for_test(TestCase::component(
            "release::preflight::exercise::reconciliation",
        ));
        let path = s.root().join("intent.json");
        write_json(
            &path,
            &Intent {
                schema: 1,
                kind: "linux".into(),
                name: "foreign".into(),
                root: "/tmp/unrelated".into(),
                destination: Some("build@host".into()),
                started: awman_time::Utc::now(),
            },
        )
        .unwrap();
        assert!(matches!(
            RealOps::default().reconcile(&path, Duration::from_secs(1)),
            Cleanup::Unverified { .. }
        ));
        s.finish();
    }
}
