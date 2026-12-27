//! `cargo xtask images`: awman's default agent images (issue #204).
//!
//!   check                                  the list, the templates, the base pin and the check workflow agree
//!   render-check                           write images-check.yml from images.yml
//!   plan                                   JSON for the image workflows
//!   build --image N --out DIR [--base DIR] [--version V] [--commit C] [--created T]
//!                                          build, test and export one image for this architecture
//!   assemble --image N --from DIR… --out DIR --mode M --version V --commit C
//!                                          join the platforms into one index and write image.json
//!   push --record FILE --layout DIR        push by digest only, no tag
//!   nightly-decide --record FILE           did anything change since the current nightly?
//!   tag-nightly --record FILE              write nightly-YYYYMMDD and move nightly
//!   tag-release --version V --seal FILE    write vX.Y.Z for each sealed digest, once
//!   cleanup --image N --owner O [--user] [--dry-run]
//!                                          remove old nightlies, never what a release reaches
//!
//! Building never pushes. See `ci/agent-images.toml` for what is published.
pub mod build;
pub mod check_workflow;
pub mod cleanup;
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
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let Some((cmd, rest)) = args.split_first() else {
        eprintln!(
            "usage: cargo xtask images check | plan | build --image N --out DIR [--base DIR]"
        );
        return Ok(ExitCode::from(2));
    };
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
            let mut builds = Vec::new();
            let mut args = rest.iter();
            while let Some(a) = args.next() {
                if a == "--from" {
                    let dir = PathBuf::from(args.next().context("--from DIR")?);
                    let record: build::PlatformRecord = crate::release::util::read_json(
                        &dir.join(format!("{}.platform.json", image.name)),
                    )?;
                    builds.push((
                        record,
                        oci::read_platform(&build::layout_dir(&dir.join(&image.name))?)?,
                    ));
                }
            }
            let layout = out.join(&image.name);
            std::fs::create_dir_all(&layout)?;
            let record = publish::assemble(
                &image,
                &builds,
                &layout,
                &publish::Stamp {
                    mode: &need(rest, "--mode")?,
                    version: &need(rest, "--version")?,
                    commit: &need(rest, "--commit")?,
                    created: &flag(rest, "--created").unwrap_or_else(now_rfc3339),
                },
                &list.platforms,
            )?;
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
            let nightly = format!("{}:nightly", record.repository);
            let current = match publish::Registry::manifest(&reg, &nightly)? {
                Some(_) => Some(publish::Registry::labels(&reg, &nightly)?),
                None => None,
            };
            let (publish, reason) = publish::nightly_decision(
                current.as_ref(),
                &record,
                chrono::Utc::now().date_naive(),
                list.nightly_refresh_days,
            );
            eprintln!("{}: {reason}", record.name);
            println!("publish={publish}");
            Ok(ExitCode::SUCCESS)
        }
        "tag-nightly" => {
            let record = publish::read_record(&PathBuf::from(need(rest, "--record")?))?;
            anyhow::ensure!(
                record.mode == "nightly" && record.pushed,
                "{}: not a pushed nightly build",
                record.name
            );
            anyhow::ensure!(
                record.version.starts_with("nightly-"),
                "{}: version {}",
                record.name,
                record.version
            );
            let reg = publish::Skopeo;
            // The dated tag first: if the move fails, `nightly` is where it was.
            let dated = publish::set_tag(
                &reg,
                &record.repository,
                &record.index,
                &record.version,
                false,
            )?;
            let moved = publish::set_tag(&reg, &record.repository, &record.index, "nightly", true)?;
            println!(
                "{}: {} {dated:?}, nightly {moved:?}",
                record.repository, record.version
            );
            Ok(ExitCode::SUCCESS)
        }
        "check-release-tags" => {
            // One `<version>.json` seal per published release, already
            // checked against its Git tag by the caller.
            let dir = PathBuf::from(need(rest, "--seals")?);
            let mut seals = Vec::new();
            for entry in std::fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
                let path = entry?.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let version = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("seal file name")?
                    .to_string();
                seals.push((version, crate::release::util::read_json(&path)?));
            }
            seals.sort_by(|a, b| a.0.cmp(&b.0));
            let problems = publish::release_tags_intact(&publish::Skopeo, &seals)?;
            for p in &problems {
                eprintln!("FAIL: {p}");
            }
            println!(
                "{} release seal(s) checked, {} problem(s)",
                seals.len(),
                problems.len()
            );
            Ok(if problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        "tag-release" => {
            let version = need(rest, "--version")?;
            publish::release_tag(&version)?;
            let seal: serde_json::Value =
                crate::release::util::read_json(&PathBuf::from(need(rest, "--seal")?))?;
            let images = seal["images"]
                .as_array()
                .context("the seal lists no images")?;
            anyhow::ensure!(!images.is_empty(), "the seal lists no images");
            let known = list.images();
            let reg = publish::Skopeo;
            let mut failed = 0;
            for entry in images {
                let name = entry["name"].as_str().context("image name")?;
                let repository = entry["repository"].as_str().context("image repository")?;
                let index = entry["index"].as_str().context("image index")?;
                anyhow::ensure!(
                    entry["pushed"].as_bool() == Some(true),
                    "{name}: the seal does not say this image was pushed"
                );
                // Only this repository's own packages are ever tagged.
                anyhow::ensure!(
                    known
                        .iter()
                        .any(|i| i.name == name && i.repository == repository),
                    "{repository} is not one of awman's image packages"
                );
                match publish::set_tag(&reg, repository, index, &version, false) {
                    Ok(outcome) => println!("{repository}:{version} -> {index} ({outcome:?})"),
                    Err(e) => {
                        eprintln!("{repository}:{version}: {e:#}");
                        failed += 1;
                    }
                }
            }
            anyhow::ensure!(
                failed == 0,
                "{failed} image tag(s) could not be written; run the release command again"
            );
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
            let mut versions = Vec::new();
            for page in 1..=50 {
                let batch =
                    cleanup::parse_versions(&gh(&[&format!("{base}?per_page=100&page={page}")])?)?;
                let last = batch.len() < 100;
                versions.extend(batch);
                if last {
                    break;
                }
                anyhow::ensure!(
                    page < 50,
                    "{}: too many versions to list safely",
                    image.name
                );
            }
            let reg = publish::Skopeo;
            let repository = image.repository.clone();
            let plan = cleanup::plan(
                &versions,
                &mut |digest| {
                    let raw = publish::Registry::manifest(&reg, &format!("{repository}@{digest}"))?
                        .with_context(|| format!("{digest} is listed but cannot be read"))?;
                    oci::children(&raw)
                },
                chrono::Utc::now(),
                list.nightly_keep_days,
            )?;
            println!(
                "{}: {} versions, {} kept, {} to delete",
                image.name,
                versions.len(),
                plan.kept,
                plan.delete.len()
            );
            for (id, reason) in &plan.delete {
                println!(
                    "  {} {id}: {reason}",
                    if dry { "would delete" } else { "delete" }
                );
                if !dry {
                    gh(&["-X", "DELETE", &format!("{base}/{id}")])?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        other => bail!("unknown images command {other}"),
    }
}
