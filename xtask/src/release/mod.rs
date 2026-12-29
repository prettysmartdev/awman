//! `cargo xtask release <subcommand>`: one command starts or resumes a
//! release (design 3.1); everything else is read-only, cleanup, rehearsal,
//! or a step of `.github/workflows/release.yml`. This file only parses
//! arguments and assembles the production or fault-injection world.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

mod abandon;
mod abi;
pub mod error;
pub mod evidence;
pub mod forge;
pub mod forge_dir;
mod gh;
pub mod journal;
mod legacy;
pub mod native;
mod phases;
pub mod plan;
mod preflight;
mod produce;
mod progress;
mod registry;
mod rehearse;
pub mod run;
mod status;
pub mod timing;
#[path = "timing/report.rs"]
mod timing_report;
pub mod util;
mod workflows;
pub mod world;

/// The only repository production releases are published from.
pub const CANONICAL_REPO: &str = "prettysmartdev/awman";

const USAGE: &str = "\
usage: cargo xtask release <subcommand> [args]

  run [--version vX.Y.Z] [--linux-host user@host] [--yes] [--supersede]
      [--takeover OWNER] [--rehearse]
      [--decided-at RFC3339] [--rehearsal-repo OWNER/REPO]
      [--without-images NAME,NAME]
                                           start or resume a release (make release);
                                           --linux-host overrides the saved KVM/Docker host;
                                           the hour target counts from --decided-at;
                                           --rehearsal-repo: complete rehearsal in an
                                           allowlisted disposable repository;
                                           --without-images: go on without images that
                                           failed in this attempt's image run
  image --version vX.Y.Z --image NAME      build and tag an image that a published release
                                           left out (make release-image)
  doctor [--version vX.Y.Z] [--linux-host user@host] [--rehearse]
      [--exercise]              default: read-only inspection, operations NOT EXERCISED;
                                          --exercise: bounded owned operations and verified cleanup;
                                          no dispatch, push or publication (make release-doctor)
  decide --version vX.Y.Z [--decided-at RFC3339]
                                           record decision before preparing versions/notes/docs
  status [--version vX.Y.Z]                phase table, first error, recovery (make release-status)
  timings --ledger PATH [--ledger PATH ...] [--json]
                                           read-only timing report (make release-timings)
  abandon --version vX.Y.Z                 delete this attempt's draft, claim and state
  rehearse [--repeat N] [--scenario NAME] [--out DIR] [--keep] [--list]
                                           fault-injected rehearsal, no network (make release-rehearse)
  check-workflows [--root DIR]             permission closure and release.yml contract
  produce | kit-pack | smoke | build-record  steps of release.yml (hosted runners)

Test seam: --world DIR runs run/image/doctor/status/abandon against the
directory-backed fault world (forge_dir.rs) instead of GitHub and real hosts;
`world-seed --world DIR` creates one. --state DIR overrides the private state
root (also AWMAN_RELEASE_STATE).
";

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn value(&mut self, name: &str) -> anyhow::Result<Option<String>> {
        match self.rest.iter().position(|a| a == name) {
            Some(i) => {
                anyhow::ensure!(i + 1 < self.rest.len(), "{name} needs a value");
                let v = self.rest.remove(i + 1);
                self.rest.remove(i);
                Ok(Some(v))
            }
            None => Ok(None),
        }
    }
    fn flag(&mut self, name: &str) -> bool {
        match self.rest.iter().position(|a| a == name) {
            Some(i) => {
                self.rest.remove(i);
                true
            }
            None => false,
        }
    }
    fn done(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.rest.is_empty(),
            "unexpected arguments: {}",
            self.rest.join(" ")
        );
        Ok(())
    }
}

fn toplevel() -> anyhow::Result<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    anyhow::ensure!(out.status.success(), "not inside a Git checkout");
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// `$AWMAN_RELEASE_STATE` or `$(git rev-parse --git-common-dir)/awman-release`.
fn default_state_root() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("AWMAN_RELEASE_STATE") {
        return Ok(PathBuf::from(p));
    }
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    anyhow::ensure!(out.status.success(), "not inside a Git checkout");
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("awman-release"))
}

fn production_world(yes: bool, interrupted: Arc<AtomicBool>) -> anyhow::Result<world::World> {
    let root = toplevel()?;
    let source = world::GitSource { root: root.clone() };
    let repo = world::Source::origin_repo(&source).map_err(|s| anyhow::anyhow!("{s}"))?;
    Ok(world::World {
        forge: Box::new(gh::GhForge::new(repo, root, interrupted.clone())),
        source: Box::new(source),
        tools: Box::new(world::LocalTools),
        clock: Box::new(world::SystemClock),
        prompt: Box::new(world::TtyPrompt { yes }),
        hosts: Box::new(native::RealHosts::new()?),
        interrupted,
        poll_seconds: 30,
        production: true,
    })
}

fn interrupt_flag() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        let _ = signal_hook::flag::register(sig, flag.clone());
    }
    flag
}

fn report(result: error::Step) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => stop.report(),
    }
}

/// CLI presence wins over the environment, including an explicitly empty value.
fn explicit_linux_host(argument: Option<String>, environment: Option<String>) -> Option<String> {
    argument
        .or(environment)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub fn run(args: &[String]) -> anyhow::Result<ExitCode> {
    if args
        .iter()
        .any(|a| a == "--repair" || a.starts_with("--repair="))
        || std::env::var("REPAIR").as_deref() == Ok("1")
    {
        return Ok(error::Stop::new(
            "usage",
            "REPAIR=1 and --repair were removed with the SBX kit builder",
        )
        .report());
    }
    let Some((subcommand, rest)) = args.split_first() else {
        eprint!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let mut a = Args {
        rest: rest.to_vec(),
    };
    match subcommand.as_str() {
        "timings" => timing_report::run(rest),
        "decide" => {
            let state = a
                .value("--state")?
                .map(PathBuf::from)
                .map(Ok)
                .unwrap_or_else(default_state_root)?;
            timing::decision::run_cmd(&a.rest, &state)
        }
        "doctor" => {
            if rest
                .iter()
                .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
            {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            let opts = preflight::doctor::DoctorOptions {
                version: a.value("--version")?,
                linux_host: explicit_linux_host(
                    a.value("--linux-host")?,
                    std::env::var("LINUX_HOST").ok(),
                ),
                rehearse: a.flag("--rehearse"),
                exercise: a.flag("--exercise"),
                canonical_repo: None,
            };
            // Validate all doctor flags before constructing a world or touching state.
            let world_dir = a.value("--world")?;
            let state = a.value("--state")?;
            if let Err(e) = a.done() {
                return Ok(error::Stop::new("usage", e.to_string()).report());
            }
            let flag = interrupt_flag();
            let (w, root, canonical_repo) = match &world_dir {
                Some(dir) => {
                    let mut w = forge_dir::world(Path::new(dir), flag);
                    w.hosts =
                        Box::new(preflight::fake::ScriptedHosts::new(w.hosts, Path::new(dir)));
                    (
                        w,
                        state
                            .map(PathBuf::from)
                            .unwrap_or_else(|| Path::new(dir).join("state")),
                        None,
                    )
                }
                None => (
                    production_world(false, flag)?,
                    state
                        .map(PathBuf::from)
                        .map(Ok)
                        .unwrap_or_else(default_state_root)?,
                    Some(CANONICAL_REPO.into()),
                ),
            };
            let opts = preflight::doctor::DoctorOptions {
                canonical_repo,
                ..opts
            };
            Ok(report(
                journal::StateRoot::new(root)
                    .and_then(|root| preflight::doctor::run(&w, &root, &opts)),
            ))
        }
        "run" => {
            let decided_at_raw = a.value("--decided-at")?;
            let without_images = a.value("--without-images")?.unwrap_or_default();
            let opts = run::Options {
                version: a.value("--version")?,
                linux_host: explicit_linux_host(
                    a.value("--linux-host")?,
                    std::env::var("LINUX_HOST").ok(),
                ),
                rehearse: a.flag("--rehearse"),
                supersede: a.flag("--supersede"),
                takeover: a.value("--takeover")?,
                canonical_repo: None,
                rehearsal_repo: a.value("--rehearsal-repo")?,
                decided_at_raw: decided_at_raw.clone(),
                decided_at: decided_at_raw
                    .map(|t| {
                        awman_time::DateTime::parse_from_rfc3339(&t)
                            .map(|t| t.with_timezone(&awman_time::Utc))
                            .map_err(|e| anyhow::anyhow!("--decided-at {t}: {e}"))
                    })
                    .transpose()?,
                without_images: without_images
                    .split(',')
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty())
                    .collect(),
            };
            let yes = a.flag("--yes");
            let world_dir = a.value("--world")?;
            let state = a.value("--state")?;
            a.done()?;
            let interrupted = interrupt_flag();
            // Signal acknowledgement must not mistake an internal worker drain
            // (which also sets World.interrupted) for a user Ctrl-C.
            let operator_signal = interrupt_flag();
            let (w, opts, root) = match &world_dir {
                Some(dir) => {
                    let root = state
                        .map(PathBuf::from)
                        .unwrap_or_else(|| Path::new(dir).join("state"));
                    {
                        let mut w = forge_dir::world(Path::new(dir), interrupted);
                        w.hosts =
                            Box::new(preflight::fake::ScriptedHosts::new(w.hosts, Path::new(dir)));
                        (w, opts, root)
                    }
                }
                None => {
                    let root = state
                        .map(PathBuf::from)
                        .map(Ok)
                        .unwrap_or_else(default_state_root)?;
                    // A disposable rehearsal is pinned to its own allowlisted
                    // repository instead, and refused for the canonical one.
                    let opts = run::Options {
                        canonical_repo: opts
                            .rehearsal_repo
                            .is_none()
                            .then(|| CANONICAL_REPO.into()),
                        ..opts
                    };
                    (production_world(yes, interrupted)?, opts, root)
                }
            };
            let _watch = progress::InterruptWatch::start(operator_signal, root.clone());
            Ok(report(
                journal::StateRoot::new(root).and_then(|r| run::run(&w, &r, &opts)),
            ))
        }
        "image" => {
            let (version, image) = (a.value("--version")?, a.value("--image")?);
            let world_dir = a.value("--world")?;
            let state = a.value("--state")?.map(PathBuf::from);
            a.done()?;
            let (Some(version), Some(image)) = (
                version.filter(|v| !v.is_empty()),
                image.filter(|i| !i.is_empty()),
            ) else {
                anyhow::bail!("image needs --version vX.Y.Z and --image NAME");
            };
            let (w, root) = match &world_dir {
                Some(d) => (
                    forge_dir::world(Path::new(d), interrupt_flag()),
                    state.unwrap_or_else(|| Path::new(d).join("state")),
                ),
                None => (
                    production_world(false, interrupt_flag())?,
                    state.map(Ok).unwrap_or_else(default_state_root)?,
                ),
            };
            let request = phases::late::Request {
                version: &version,
                image: &image,
                canonical_repo: world_dir.is_none().then_some(CANONICAL_REPO),
                state_root: &root,
            };
            Ok(report(
                journal::StateRoot::new(root.clone()).and_then(|_| phases::late::run(&w, &request)),
            ))
        }
        "status" | "abandon" => {
            let version = a
                .value("--version")?
                .or_else(|| a.rest.first().cloned().filter(|v| !v.starts_with('-')));
            if let Some(v) = &version {
                a.rest.retain(|x| x != v);
            }
            let world_dir = a.value("--world")?;
            let state = a.value("--state")?;
            let rehearsal = a.flag("--rehearse");
            let disposable = a.value("--rehearsal-repo")?.is_some();
            a.done()?;
            let root = match (&state, &world_dir) {
                (Some(s), _) => PathBuf::from(s),
                (None, Some(w)) => Path::new(w).join("state"),
                (None, None) => default_state_root()?,
            };
            let Some(version) = version.filter(|v| !v.is_empty()) else {
                anyhow::bail!("{subcommand} needs --version vX.Y.Z (or VERSION=… for make)");
            };
            let mode = match (rehearsal, disposable) {
                (true, _) => "rehearsal",
                (false, true) => "disposable",
                _ => "production",
            };
            if !util::valid_version(&version) {
                return Ok(error::Stop::new("usage", "VERSION must be vX.Y.Z").report());
            }
            let dir = root.join(run::state_dir_name(&version, mode));
            let w = match &world_dir {
                Some(d) => Some(forge_dir::world(Path::new(d), interrupt_flag())),
                None => production_world(false, interrupt_flag()).ok(),
            };
            if subcommand == "status" {
                return status::show(&dir, w.as_ref(), &version, mode);
            }
            let w = w.ok_or_else(|| anyhow::anyhow!("abandon needs GitHub access"))?;
            Ok(report(abandon::abandon(&w, &dir, &version, mode)))
        }
        "rehearse" => rehearse::run(rest),
        "world-seed" => {
            let dir = a
                .value("--world")?
                .ok_or_else(|| anyhow::anyhow!("world-seed needs --world DIR"))?;
            let version = a
                .value("--version")?
                .unwrap_or_else(|| rehearse::VERSION.into());
            a.done()?;
            let plan: serde_json::Value = serde_json::from_str(include_str!(
                "../../tests/release_contract/fixtures/release-plan.json"
            ))?;
            std::fs::create_dir_all(&dir)?;
            forge_dir::seed(Path::new(&dir), &version, plan);
            Ok(ExitCode::SUCCESS)
        }
        "check-workflows" => workflows::run(rest),
        "produce" | "produce-native" | "kit-pack" | "smoke" | "build-record" => {
            produce::run_cmd(subcommand, rest)
        }
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => {
            eprintln!("xtask release: unknown subcommand `{other}`\n\n{USAGE}");
            Ok(ExitCode::from(2))
        }
    }
}

#[cfg(test)]
mod explicit_host_tests {
    use super::explicit_linux_host;
    #[test]
    fn flag_then_environment_trimmed_and_empty_is_absent() {
        for (arg, env, want) in [
            (Some(" cli@host "), Some("env@host"), Some("cli@host")),
            (None, Some(" env@host "), Some("env@host")),
            (Some("  "), Some("env@host"), None),
            (None, Some("  "), None),
            (None, None, None),
        ] {
            assert_eq!(
                explicit_linux_host(arg.map(str::to_owned), env.map(str::to_owned)).as_deref(),
                want
            );
        }
    }
}
