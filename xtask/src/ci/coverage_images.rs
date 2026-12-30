//! Read-only image fixtures from a successful main image run. The authenticated
//! download is scoped to that run; every recipe must still match this checkout.
use super::args::Args;
use crate::images::{build, list};
use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path, process::ExitCode};

#[derive(Deserialize)]
struct Producer {
    id: u64,
    head_sha: String,
    head_branch: String,
    path: String,
    status: String,
    conclusion: String,
    event: String,
    repository: Repository,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

fn producer(value: &Producer, repository: &str) -> Result<()> {
    ensure!(
        value.id > 0
            && value.repository.full_name == repository
            && value.head_branch == "main"
            && value.path == ".github/workflows/images.yml"
            && value.status == "completed"
            && value.conclusion == "success"
            && ["schedule", "workflow_dispatch"].contains(&value.event.as_str()),
        "image fixtures require a successful main image workflow in this repository"
    );
    ensure!(
        [40, 64].contains(&value.head_sha.len())
            && value.head_sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid image producer source"
    );
    Ok(())
}

fn record(
    record: &build::PlatformRecord,
    image: &list::Image,
    list: &list::ImageList,
    inputs: &str,
    source: &str,
) -> Result<()> {
    ensure!(
        record.schema == 1
            && record.name == image.name
            && record.platform == "linux/amd64"
            && record.agent == image.agent
            && record.base_digest == build::base_digest(list)
            && record.inputs == inputs
            && record.labels.get("awman.image.inputs").map(String::as_str) == Some(inputs)
            && record
                .labels
                .get("org.opencontainers.image.revision")
                .map(String::as_str)
                == Some(source)
            && record
                .labels
                .get("org.opencontainers.image.source")
                .map(String::as_str)
                == Some(build::SOURCE),
        "{} image source, architecture or recipe differs from the required fixture",
        image.name
    );
    Ok(())
}

pub fn run(root: &Path, args: &[String]) -> Result<ExitCode> {
    let a = Args::parse(args, &["dir", "producer"], &[])?;
    let dir = Path::new(a.need("dir")?);
    let source: Producer = serde_json::from_slice(&std::fs::read(a.need("producer")?)?)?;
    producer(&source, &std::env::var("GITHUB_REPOSITORY")?)?;
    let list = list::load(root)?;
    let images = list.images();
    let expected: BTreeSet<_> = images
        .iter()
        .map(|image| format!("image-{}-amd64", image.name))
        .collect();
    let actual: BTreeSet<_> = std::fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    ensure!(
        actual == expected,
        "missing or unexpected image fixture artifacts"
    );
    let ready = dir.join("accepted");
    std::fs::create_dir(&ready)?;
    let mut receipts: Vec<Value> = Vec::new();
    for image in images {
        let at = dir.join(format!("image-{}-amd64", image.name));
        ensure!(
            std::fs::symlink_metadata(&at)?.is_dir(),
            "unsafe image directory"
        );
        let archive = at.join(format!("{}.tar", image.name));
        let metadata = at.join(format!("{}.platform.json", image.name));
        for path in [&archive, &metadata] {
            ensure!(
                std::fs::symlink_metadata(path)?.is_file(),
                "unsafe image fixture file"
            );
        }
        let platform: build::PlatformRecord = serde_json::from_slice(&std::fs::read(metadata)?)?;
        let inputs = build::inputs(root, &image, &list)?;
        record(&platform, &image, &list, &inputs, &source.head_sha)?;
        let digest = crate::evidence::digest::sha256_file(&archive)?;
        std::fs::hard_link(&archive, ready.join(format!("{}.tar", image.name)))?;
        receipts.push(json!({"name": image.name, "inputs": inputs, "archive_sha256": digest}));
    }
    std::fs::write(
        dir.join("receipt.json"),
        serde_json::to_vec_pretty(
            &json!({"run":source.id,"source":source.head_sha,"images":receipts}),
        )?,
    )?;
    let ready = ready.canonicalize()?.to_string_lossy().into_owned();
    ensure!(!ready.contains(['\n', '\r']), "invalid fixture path");
    println!("AWMAN_COVERAGE_AGENT_IMAGES={ready}");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_fixtures_require_the_own_successful_main_workflow() {
        let good = json!({"id":7,"head_sha":"a".repeat(40),"head_branch":"main",
            "path":".github/workflows/images.yml","status":"completed","conclusion":"success",
            "event":"schedule","repository":{"full_name":"owner/repo"}});
        producer(&serde_json::from_value(good.clone()).unwrap(), "owner/repo").unwrap();
        for (key, value) in [
            ("id", json!(0)),
            ("head_sha", json!("other")),
            ("head_branch", json!("repair")),
            ("path", json!(".github/workflows/other.yml")),
            ("status", json!("queued")),
            ("conclusion", json!("failure")),
            ("event", json!("pull_request")),
            ("repository", json!({"full_name":"fork/repo"})),
        ] {
            let mut changed = good.clone();
            changed[key] = value;
            assert!(
                producer(&serde_json::from_value(changed).unwrap(), "owner/repo").is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn changed_recipe_architecture_or_source_never_grants_an_image() {
        let root = crate::gates::root();
        let list = list::load(&root).unwrap();
        for image in list.images() {
            let inputs = build::inputs(&root, &image, &list).unwrap();
            let source = "a".repeat(40);
            let good = build::PlatformRecord {
                schema: 1,
                name: image.name.clone(),
                platform: "linux/amd64".into(),
                manifest: "sha256:m".into(),
                compressed_bytes: 1,
                layers: 1,
                agent: image.agent.clone(),
                agent_version: None,
                inputs: inputs.clone(),
                base_digest: build::base_digest(&list).into(),
                labels: build::labels(
                    &image,
                    None,
                    &inputs,
                    build::base_digest(&list),
                    ("nightly", &source, "now"),
                )
                .into_iter()
                .collect(),
            };
            record(&good, &image, &list, &inputs, &source).unwrap();
            for key in [
                "schema",
                "name",
                "platform",
                "inputs",
                "base_digest",
                "revision",
            ] {
                let mut changed = good.clone();
                match key {
                    "schema" => changed.schema = 2,
                    "name" => changed.name = "other".into(),
                    "platform" => changed.platform = "linux/arm64".into(),
                    "inputs" => changed.inputs = "other".into(),
                    "base_digest" => changed.base_digest = "other".into(),
                    _ => {
                        changed
                            .labels
                            .insert("org.opencontainers.image.revision".into(), "other".into());
                    }
                }
                assert!(
                    record(&changed, &image, &list, &inputs, &source).is_err(),
                    "{key}"
                );
            }
        }
    }
}
