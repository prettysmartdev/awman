//! `cargo xtask images`: awman's default agent images (issue #204).
//!
//!   check                                  the list, the templates, the base pin and the check workflow agree
//!   render-check                           write images-check.yml from images.yml
//!   plan                                   JSON for the image workflows
//!   build --image N --out DIR [--base DIR] [--version V] [--commit C] [--created T]
//!                                          build, test and export one image for this architecture
//!   assemble --image N (--from DIR --sha256 H)… --out DIR --mode M --version V --commit C --created T
//!                                          check the accepted archives again, join the platforms into one
//!                                          index and write image.json; unpacks to <out>/<arch>
//!   push --record FILE --layout DIR        push by digest only, no tag
//!   nightly-decide --record FILE           did anything change since the current nightly?
//!   tag-nightly --record FILE              write nightly-YYYYMMDD and move nightly
//!   check-release-tags --releases DIR      every vX.Y.Z image tag still names its sealed digest
//!   tag-release --version V --seal FILE --repo O/R --commit C [--dry-run]
//!                                          write vX.Y.Z for each sealed and attested digest, once
//!   tag-late --version V --seal FILE --image N --late FILE --repo O/R --commit C
//!                                          the same for one image that the seal left out and that
//!                                          was built later at the release commit
//!   cleanup --image N --owner O [--user] [--dry-run]
//!                                          remove old nightlies, never what a release reaches
//!
//! Building never pushes. See `ci/agent-images.toml` for what is published.
pub mod audit;
pub mod build;
pub mod check_workflow;
pub mod cleanup;
pub mod inspect;
pub mod list;
pub mod oci;
pub mod publish;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::{path::PathBuf, process::ExitCode};

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}
fn need(args: &[String], name: &str) -> Result<String> {
    flag(args, name).with_context(|| format!("{name} is required"))
}
pub fn now_rfc3339() -> String {
    awman_time::Utc::now()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Both variables are for a build on a developer's machine: one changes what
/// is built and switches a check off, the other changes where it is pushed.
fn refuse_overrides(var: &dyn Fn(&str) -> bool) -> Result<()> {
    if var("GITHUB_ACTIONS") {
        for name in [build::EXTRA_ARGS_ENV, list::LOCAL_REGISTRY_ENV] {
            anyhow::ensure!(!var(name), "{name} must not be set on GitHub Actions");
        }
    }
    Ok(())
}

/// Proof that this repository's image workflow built a reference from
/// `commit`, on a hosted runner.
fn attested(repo: &str, commit: &str, reference: &str) -> Result<()> {
    let signer = format!("{repo}/{}", check_workflow::SOURCE);
    let out = std::process::Command::new("gh")
        .args(["attestation", "verify", &format!("oci://{reference}")])
        .args(["--repo", repo, "--signer-workflow", &signer])
        .args(["--source-digest", commit, "--deny-self-hosted-runners"])
        .output()
        .context("gh")?;
    anyhow::ensure!(
        out.status.success(),
        "gh attestation verify: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The versions of a package, all pages.
fn listing(gh: &dyn Fn(&[&str]) -> Result<String>, base: &str) -> Result<Vec<cleanup::Version>> {
    let mut versions = Vec::new();
    for page in 1..=50 {
        let batch = cleanup::parse_versions(&gh(&[&format!("{base}?per_page=100&page={page}")])?)?;
        let last = batch.len() < 100;
        versions.extend(batch);
        if last {
            return Ok(versions);
        }
    }
    bail!("{base}: too many versions to list safely")
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let Some((cmd, rest)) = args.split_first() else {
        eprintln!(
            "usage: cargo xtask images check | plan | build --image N --out DIR [--base DIR]"
        );
        return Ok(ExitCode::from(2));
    };
    refuse_overrides(&|name| std::env::var_os(name).is_some())?;
    let root = crate::gates::root();
    let list = list::load(&root)?;
    match cmd.as_str() {
        "render-check" => {
            let source = std::fs::read_to_string(root.join(check_workflow::SOURCE))?;
            std::fs::write(
                root.join(check_workflow::TARGET),
                check_workflow::render(&source)?,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        "check" => {
            let source = std::fs::read_to_string(root.join(check_workflow::SOURCE))?;
            let committed =
                std::fs::read_to_string(root.join(check_workflow::TARGET)).unwrap_or_default();
            anyhow::ensure!(
                check_workflow::render(&source)? == committed,
                "{} is not the build half of {}: run `cargo xtask images render-check`",
                check_workflow::TARGET,
                check_workflow::SOURCE
            );
            for a in &list.agents {
                match a.held_back() {
                    None => println!("published  awman-{}  ({})", a.name, a.licence),
                    Some(why) => println!("held back  {}: {why}", a.name),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "plan" => {
            let images = list.images();
            let plan = json!({
                "base": images[0].name,
                "agents": images[1..].iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
                "images": images.iter().map(|i| json!({
                    "name": i.name, "repository": i.repository, "agent": i.agent,
                })).collect::<Vec<_>>(),
            });
            println!("{plan}");
            Ok(ExitCode::SUCCESS)
        }
        "build" => {
            let image = list.image(&need(rest, "--image")?)?;
            let out = PathBuf::from(need(rest, "--out")?);
            std::fs::create_dir_all(&out)?;
            let base = flag(rest, "--base").map(PathBuf::from);
            let record = build::build(
                &root,
                &list,
                &build::Request {
                    image: &image,
                    out: &out,
                    base: base.as_deref(),
                    version: &flag(rest, "--version").unwrap_or_else(|| "dev".into()),
                    commit: &flag(rest, "--commit").unwrap_or_else(|| "unknown".into()),
                    created: &flag(rest, "--created").unwrap_or_else(now_rfc3339),
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&record)?);
            Ok(ExitCode::SUCCESS)
        }
        "assemble" => {
            let image = list.image(&need(rest, "--image")?)?;
            let out = PathBuf::from(need(rest, "--out")?);
            // What was accepted goes into a new folder, never beside older files.
            std::fs::create_dir(&out)
                .with_context(|| format!("--out {} must be a new folder", out.display()))?;
            let mut builds = Vec::new();
            let mut args = rest.iter();
            while let Some(a) = args.next() {
                if a == "--from" {
                    let dir = PathBuf::from(args.next().context("--from DIR")?);
                    let sha = match (args.next().map(String::as_str), args.next()) {
                        (Some("--sha256"), Some(sha)) => sha,
                        _ => bail!("--from DIR must be followed by --sha256 HASH"),
                    };
                    let n = builds.len();
                    let unpacked = out.join(format!("platform-{n}"));
                    let (record, layout) = build::accepted(&dir, &image.name, sha, &unpacked)?;
                    builds.push((record, layout));
                }
            }
            let stamp = publish::Stamp {
                mode: &need(rest, "--mode")?,
                version: &need(rest, "--version")?,
                commit: &need(rest, "--commit")?,
                created: &need(rest, "--created")?,
            };
            let layout = out.join(&image.name);
            let record = publish::assemble(&image, &builds, &layout, &stamp, &list.platforms)?;
            // The build jobs checked this too, but they run what the image
            // installs. This job judges the same bytes for itself. The label
            // values are computed here, not taken from their records.
            let labels = build::labels(
                &image,
                record.agent_version.as_deref(),
                &build::inputs(&root, &image, &list)?,
                build::base_digest(&list),
                (stamp.version, stamp.commit, stamp.created),
            );
            let setuid = inspect::setuid_allowed(&root)?;
            for (_, platform) in &builds {
                inspect::check(
                    platform,
                    &inspect::Rules {
                        name: &image.name,
                        is_agent: image.agent.is_some(),
                        labels: &labels,
                        max_compressed_mib: image.max_compressed_mib,
                        setuid: &setuid,
                        build_machine_settings: std::env::var_os(build::EXTRA_ARGS_ENV).is_some(),
                    },
                )?;
                // The SBOM is made from this folder.
                let arch = platform.platform.trim_start_matches("linux/");
                std::fs::rename(&platform.layout, out.join(arch))?;
            }
            crate::release::util::write_json(&out.join("image.json"), &record)?;
            println!("{}", serde_json::to_string_pretty(&record)?);
            Ok(ExitCode::SUCCESS)
        }
        "push" => {
            let path = PathBuf::from(need(rest, "--record")?);
            let mut record = publish::read_record(&path)?;
            publish::push(
                &publish::Skopeo,
                &record,
                &PathBuf::from(need(rest, "--layout")?),
            )?;
            record.pushed = true;
            crate::release::util::write_json(&path, &record)?;
            println!("pushed {}@{}", record.repository, record.index);
            Ok(ExitCode::SUCCESS)
        }
        "nightly-decide" => {
            let record = publish::read_record(&PathBuf::from(need(rest, "--record")?))?;
            let reg = publish::Skopeo;
            // A package that was never pushed has no `nightly`. What the
            // registry answers for such a package to a signed-in reader is
            // not known here (anonymous readers get "denied"), so a refused
            // read counts as "no nightly yet" for this decision only: the
            // push that follows needs real access, and every tag write
            // reads the registry again without this allowance.
            let current = match publish::current_nightly(&reg, &record.repository) {
                Ok(current) => current,
                Err(e) if publish::refused(&format!("{e:#}")) => {
                    eprintln!("{}: no readable nightly ({e:#})", record.name);
                    None
                }
                Err(e) => return Err(e),
            };
            let (publish, reason) = publish::nightly_decision(
                current.as_ref(),
                &record,
                awman_time::Utc::now().date_naive(),
                list.nightly_refresh_days,
            );
            eprintln!("{}: {reason}", record.name);
            println!("publish={publish}");
            Ok(ExitCode::SUCCESS)
        }
        "tag-nightly" => {
            let record = publish::read_record(&PathBuf::from(need(rest, "--record")?))?;
            let (dated, moved) = publish::tag_nightly(&publish::Skopeo, &record)?;
            println!(
                "{}: {} {dated:?}, nightly {moved:?}",
                record.repository, record.version
            );
            Ok(ExitCode::SUCCESS)
        }
        "check-release-tags" => {
            // `published` lists the versions with a release that is not a
            // draft; `tags/<version>` holds each annotated tag object,
            // `seals/<version>` each seal.json that exists and
            // `late/<version>/` the late-image-<name>.json files beside it.
            let dir = PathBuf::from(need(rest, "--releases")?);
            let mut releases: std::collections::BTreeMap<String, audit::Release> =
                Default::default();
            for version in std::fs::read_to_string(dir.join("published"))?.lines() {
                releases.entry(version.trim().into()).or_default().published = true;
            }
            for kind in ["tags", "seals"] {
                for entry in std::fs::read_dir(dir.join(kind)).context(kind)? {
                    let path = entry?.path();
                    let version = path.file_name().unwrap_or_default().to_string_lossy();
                    let release = releases.entry(version.into_owned()).or_default();
                    let bytes = std::fs::read(&path)?;
                    if kind == "tags" {
                        release.tag = Some(String::from_utf8_lossy(&bytes).into_owned());
                    } else {
                        release.seal = Some(bytes);
                    }
                }
            }
            for version in std::fs::read_dir(dir.join("late")).context("late")? {
                let version = version?;
                let release = releases
                    .entry(version.file_name().to_string_lossy().into_owned())
                    .or_default();
                for file in std::fs::read_dir(version.path())? {
                    let file = file?;
                    let name = file.file_name().to_string_lossy().into_owned();
                    release.late.insert(name, std::fs::read(file.path())?);
                }
            }
            let repositories: Vec<String> =
                list.images().into_iter().map(|i| i.repository).collect();
            let report = audit::release_tags(&publish::Skopeo, &repositories, &releases)?;
            for n in &report.notes {
                println!("{n}");
            }
            for p in &report.problems {
                println!("FAIL: {p}");
            }
            println!(
                "{} problem(s) with image release tags",
                report.problems.len()
            );
            Ok(if report.problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        "tag-release" => {
            let version = need(rest, "--version")?;
            let seal: serde_json::Value =
                crate::release::util::read_json(&PathBuf::from(need(rest, "--seal")?))?;
            let (repo, commit) = (need(rest, "--repo")?, need(rest, "--commit")?);
            // The seal says which digest; the attestation says that this
            // repository's image workflow built it from the release commit.
            let (lines, failed) = publish::tag_release(
                &publish::Skopeo,
                &list.images(),
                &seal,
                &version,
                rest.iter().any(|a| a == "--dry-run"),
                &mut |reference| attested(&repo, &commit, reference),
            )?;
            for l in &lines {
                println!("{l}");
            }
            anyhow::ensure!(
                failed == 0,
                "{failed} image tag(s) could not be written; run the release command again"
            );
            Ok(ExitCode::SUCCESS)
        }
        "tag-late" => {
            let seal: serde_json::Value =
                crate::release::util::read_json(&PathBuf::from(need(rest, "--seal")?))?;
            let late: crate::release::evidence::LateImage =
                crate::release::util::read_json(&PathBuf::from(need(rest, "--late")?))?;
            let (repo, commit) = (need(rest, "--repo")?, need(rest, "--commit")?);
            let line = publish::tag_late(
                &publish::Skopeo,
                &list.image(&need(rest, "--image")?)?,
                &seal,
                &late,
                (&need(rest, "--version")?, &commit),
                &mut |reference| attested(&repo, &commit, reference),
            )?;
            println!("{line}");
            Ok(ExitCode::SUCCESS)
        }
        "cleanup" => {
            let image = list.image(&need(rest, "--image")?)?;
            let owner = need(rest, "--owner")?;
            let scope = if rest.iter().any(|a| a == "--user") {
                "users"
            } else {
                "orgs"
            };
            let dry = rest.iter().any(|a| a == "--dry-run");
            let base = format!(
                "/{scope}/{owner}/packages/container/{}/versions",
                image.name
            );
            let gh = |args: &[&str]| -> Result<String> {
                let out = std::process::Command::new("gh")
                    .arg("api")
                    .args(args)
                    .output()
                    .context("gh")?;
                anyhow::ensure!(
                    out.status.success(),
                    "gh api {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            };
            let reg = publish::Skopeo;
            let repository = image.repository.clone();
            let versions = listing(&gh, &base)?;
            let tags = publish::Registry::tags(&reg, &repository)?;
            cleanup::require_complete(&versions, &listing(&gh, &base)?, &tags)
                .with_context(|| image.name.clone())?;
            let plan = cleanup::plan(
                &versions,
                &mut |digest| {
                    let raw = publish::Registry::manifest(&reg, &format!("{repository}@{digest}"))?;
                    raw.map(|raw| {
                        Ok(cleanup::Links {
                            children: oci::children(&raw)?,
                            subject: oci::subject(&raw)?,
                        })
                    })
                    .transpose()
                },
                awman_time::Utc::now(),
                list.nightly_keep_days,
            )?;
            println!(
                "{}: {} versions, {} kept, {} to delete",
                image.name,
                versions.len(),
                plan.kept,
                plan.delete.len()
            );
            for c in &plan.delete {
                println!("  {} {}: {}", c.id, c.digest, c.reason);
            }
            if dry {
                return Ok(ExitCode::SUCCESS);
            }
            let outcome = cleanup::execute(
                &plan,
                &mut |id| {
                    let v = serde_json::from_str(&gh(&[&format!("{base}/{id}")])?)?;
                    Ok(cleanup::version(&v)?.tags)
                },
                &mut |id| gh(&["-X", "DELETE", &format!("{base}/{id}")]).map(|_| ()),
            );
            println!("{} deleted", outcome.deleted);
            for s in &outcome.stayed {
                println!("  stays: {s}");
            }
            Ok(if outcome.failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        other => bail!("unknown images command {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_overrides_are_refused_on_github_actions() {
        for name in [build::EXTRA_ARGS_ENV, list::LOCAL_REGISTRY_ENV] {
            let err = refuse_overrides(&|v| v == name || v == "GITHUB_ACTIONS").unwrap_err();
            assert!(format!("{err:#}").contains(name));
            refuse_overrides(&|v| v == name).unwrap();
        }
        refuse_overrides(&|v| v == "GITHUB_ACTIONS").unwrap();
    }
}
