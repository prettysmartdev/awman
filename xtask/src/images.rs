//! `cargo xtask images`: awman's default agent images (issue #204).
//!
//!   check                                  the list, the templates and the base pin agree
//!   plan                                   JSON for the image workflows
//!   build --image N --out DIR [--base DIR] [--version V] [--commit C] [--created T]
//!                                          build, test and export one image for this architecture
//!
//! Building never pushes. See `ci/agent-images.toml` for what is published.
pub mod build;
pub mod list;
pub mod oci;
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
        "check" => {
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
        other => bail!("unknown images command {other}"),
    }
}
