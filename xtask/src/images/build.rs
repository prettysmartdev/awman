//! Build one default image for this machine's architecture, test it inside
//! the build, export it as an OCI layout and hold the result against the
//! rules for a published image. Nothing is pushed here.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use super::{
    list::{Image, ImageList},
    oci,
};
use crate::release::util::sha256;

pub const CHECKS_DIR: &str = "ci/agent-images/checks";
pub const NOTICES_DIR: &str = "ci/agent-images/notices";
pub const SOURCE: &str = "https://github.com/prettysmartdev/awman";
/// Extra `docker buildx build` arguments, split on whitespace: a proxy or a
/// mirror for a machine that cannot reach the internet directly.
pub const EXTRA_ARGS_ENV: &str = "AWMAN_IMAGES_BUILDX_ARGS";

/// What one platform build produced. Written as `<out>/<name>.platform.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlatformRecord {
    pub schema: u32,
    pub name: String,
    pub platform: String,
    pub manifest: String,
    pub compressed_bytes: u64,
    pub layers: usize,
    pub agent: Option<String>,
    pub agent_version: Option<String>,
    pub inputs: String,
    pub base_digest: String,
    pub labels: BTreeMap<String, String>,
}

pub struct Request<'a> {
    pub image: &'a Image,
    pub out: &'a Path,
    /// The exported `awman-base` layout of the same architecture (agents only).
    pub base: Option<&'a Path>,
    pub version: &'a str,
    pub commit: &'a str,
    pub created: &'a str,
}

/// The Dockerfile that is built: the template as it is, then stages that add
/// licence texts, test the image and hand the test's results out.
pub fn render(template: &str, image: &Image, list: &ImageList) -> Result<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut named = false;
    for line in template.lines() {
        if !named && line.starts_with("FROM ") {
            let from = line["FROM ".len()..].trim();
            let from = if from == "{{AWMAN_BASE_IMAGE}}" {
                "awman-base"
            } else {
                ensure!(
                    image.agent.is_none() && from == list.base.from,
                    "templates/Dockerfile.{}: unexpected first FROM {from:?}",
                    image.template
                );
                from
            };
            lines.push(format!("FROM {from} AS awman-image"));
            named = true;
        } else {
            ensure!(
                !line.starts_with("FROM "),
                "templates/Dockerfile.{} has more than one stage",
                image.template
            );
            lines.push(line.replace("{{AWMAN_HEADER}}", "# awman default image"));
        }
    }
    ensure!(
        named,
        "templates/Dockerfile.{} has no FROM line",
        image.template
    );
    let mut text = lines.join("\n");
    ensure!(
        !text.contains("{{"),
        "templates/Dockerfile.{} has an unresolved placeholder",
        image.template
    );
    text.push_str(
        "\n\n# ── Added by `cargo xtask images build` ──\nFROM awman-image AS awman-published\n",
    );
    if image.notices.is_some() {
        text.push_str("COPY --from=awman-notices / /usr/share/licenses/awman-agent/\n");
    }
    text.push_str("\nFROM awman-published AS awman-verify\n");
    if image.agent.is_none() {
        // The base ends as root for `FROM` users; agents run on it as awman.
        text.push_str("USER awman\nENV HOME=/home/awman\nWORKDIR /workspace\n");
    }
    text.push_str(
        "RUN --network=none --mount=type=bind,from=awman-checks,target=/awman-checks \\\n    bash /awman-checks/verify.sh offline\n\
         RUN --mount=type=bind,from=awman-checks,target=/awman-checks \\\n    bash /awman-checks/verify.sh installers\n\n\
         FROM scratch AS awman-report\nCOPY --from=awman-verify /tmp/awman-verify/ /\n",
    );
    Ok(text)
}

/// Everything in the repository that decides what the image holds.
pub fn inputs(root: &Path, image: &Image, list: &ImageList) -> Result<String> {
    let mut all = Vec::new();
    let mut add = |label: &str, bytes: &[u8]| {
        all.extend_from_slice(label.as_bytes());
        all.push(0);
        all.extend_from_slice(sha256(bytes).as_bytes());
        all.push(b'\n');
    };
    let read = |rel: String| fs::read(root.join(&rel)).with_context(|| rel);
    add(
        "base-template",
        &read(format!("templates/Dockerfile.{}", list.base.template))?,
    );
    add(
        "template",
        &read(format!("templates/Dockerfile.{}", image.template))?,
    );
    add("checks", &read(format!("{CHECKS_DIR}/verify.sh"))?);
    add("tools", list.base.tools.join(" ").as_bytes());
    add("version", image.version.join(" ").as_bytes());
    if let Some(dir) = &image.notices {
        let mut files: Vec<PathBuf> = fs::read_dir(root.join(NOTICES_DIR).join(dir))
            .with_context(|| format!("{NOTICES_DIR}/{dir}"))?
            .map(|e| Ok(e?.path()))
            .collect::<Result<_>>()?;
        files.sort();
        for f in files {
            add(
                &f.file_name().unwrap_or_default().to_string_lossy(),
                &fs::read(&f)?,
            );
        }
    }
    Ok(sha256(&all))
}

fn buildx(args: &[String]) -> Result<()> {
    let mut cmd = Command::new("docker");
    cmd.args(["buildx", "build"]);
    if let Ok(extra) = std::env::var(EXTRA_ARGS_ENV) {
        cmd.args(extra.split_whitespace());
    }
    cmd.args(args).env("DOCKER_BUILDKIT", "1");
    let status = cmd.status().context("docker buildx build")?;
    ensure!(status.success(), "docker buildx build failed ({status})");
    Ok(())
}

fn host_platform() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("linux/amd64"),
        "aarch64" => Ok("linux/arm64"),
        other => bail!("no default image for architecture {other}"),
    }
}

fn unpack(tar_path: &Path, dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)?;
    let mut archive = tar::Archive::new(fs::File::open(tar_path)?);
    archive.set_preserve_permissions(false);
    archive
        .unpack(dir)
        .with_context(|| format!("unpack {}", tar_path.display()))
}

/// A layout folder, unpacked from `<folder>.tar` beside it when only the
/// archive is there (as after an artifact download).
pub fn layout_dir(dir: &Path) -> Result<PathBuf> {
    if !dir.join("index.json").exists() {
        let tar_path = dir.with_extension("tar");
        ensure!(
            tar_path.exists(),
            "neither {} nor {} exists",
            dir.display(),
            tar_path.display()
        );
        unpack(&tar_path, dir)?;
    }
    Ok(dir.to_path_buf())
}

pub fn build(root: &Path, list: &ImageList, req: &Request) -> Result<PlatformRecord> {
    let image = req.image;
    let name = &image.name;
    let platform = host_platform()?;
    let work = req.out.join(format!("work-{name}"));
    if work.exists() {
        fs::remove_dir_all(&work)?;
    }
    for d in ["context", "checks", "notices", "report"] {
        fs::create_dir_all(work.join(d))?;
    }
    let abs = |p: &Path| fs::canonicalize(p).with_context(|| p.display().to_string());

    let template =
        fs::read_to_string(root.join(format!("templates/Dockerfile.{}", image.template)))?;
    let dockerfile = work.join("Dockerfile");
    fs::write(&dockerfile, render(&template, image, list)?)?;
    fs::copy(
        root.join(CHECKS_DIR).join("verify.sh"),
        work.join("checks/verify.sh"),
    )?;
    let kind = if image.agent.is_some() {
        "agent"
    } else {
        "base"
    };
    fs::write(
        work.join("checks/expect.env"),
        format!(
            "KIND={kind}\nTOOLS=\"{}\"\nVERSION_CMD=\"{}\"\nNOTICES=\"{}\"\n",
            list.base.tools.join(" "),
            image.version.join(" "),
            image.notices.clone().unwrap_or_default()
        ),
    )?;
    if let Some(dir) = &image.notices {
        for entry in fs::read_dir(root.join(NOTICES_DIR).join(dir))? {
            let entry = entry?;
            fs::copy(entry.path(), work.join("notices").join(entry.file_name()))?;
        }
    }

    let mut common: Vec<String> = vec![
        "--file".into(),
        dockerfile.display().to_string(),
        "--platform".into(),
        platform.into(),
        "--build-context".into(),
        format!("awman-checks={}", abs(&work.join("checks"))?.display()),
        "--build-context".into(),
        format!("awman-notices={}", abs(&work.join("notices"))?.display()),
    ];
    // The Debian pin: the same for every image, so a rebuilt awman-base alone
    // never makes a nightly look changed.
    let base_digest = list
        .base
        .from
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .to_string();
    match (&image.agent, req.base) {
        (Some(_), Some(base)) => {
            let base = oci::read_platform(&layout_dir(base)?)?;
            ensure!(
                base.platform == platform,
                "the base layout is {}, this machine builds {platform}",
                base.platform
            );
            common.push("--build-context".into());
            common.push(format!(
                "awman-base=oci-layout://{}@{}",
                abs(&base.layout)?.display(),
                base.manifest
            ));
        }
        (Some(_), None) => bail!("--base <awman-base layout> is required for an agent image"),
        (None, _) => {}
    }
    let context = work.join("context").display().to_string();

    // 1. Build and test. The test stages sit on top of the image's own
    //    layers, so what passed here is what step 2 exports.
    let report = work.join("report");
    let mut args = common.clone();
    args.extend([
        "--target".into(),
        "awman-report".into(),
        "--output".into(),
        format!("type=local,dest={}", report.display()),
        context.clone(),
    ]);
    buildx(&args)?;
    for part in ["offline", "installers"] {
        ensure!(
            fs::read_to_string(report.join(part)).is_ok_and(|s| s.trim() == "ok"),
            "{name}: the in-image test did not finish its {part} part"
        );
    }
    let agent_version = match &image.agent {
        Some(_) => {
            let v = fs::read_to_string(report.join("agent-version"))
                .with_context(|| format!("{name}: no agent version"))?
                .trim()
                .to_string();
            ensure!(!v.is_empty(), "{name}: the agent printed no version");
            Some(v)
        }
        None => None,
    };

    // 2. Export the tested image with its labels.
    let inputs = inputs(root, image, list)?;
    let description = match (&image.agent, &agent_version) {
        (Some(agent), Some(v)) => format!("awman default agent image. Preinstalled: {agent} {v}."),
        _ => "awman default base image.".to_string(),
    };
    let mut labels: Vec<(String, String)> = vec![
        ("org.opencontainers.image.title".into(), name.clone()),
        ("org.opencontainers.image.description".into(), description),
        ("org.opencontainers.image.source".into(), SOURCE.into()),
        (
            "org.opencontainers.image.revision".into(),
            req.commit.into(),
        ),
        (
            "org.opencontainers.image.created".into(),
            req.created.into(),
        ),
        (
            "org.opencontainers.image.version".into(),
            req.version.into(),
        ),
        (
            "org.opencontainers.image.base.digest".into(),
            base_digest.clone(),
        ),
        ("awman.image.inputs".into(), inputs.clone()),
    ];
    if let (Some(agent), Some(v)) = (&image.agent, &agent_version) {
        labels.push(("awman.agent".into(), agent.clone()));
        labels.push(("awman.agent.cli.version".into(), v.clone()));
    }
    let tar_path = req.out.join(format!("{name}.tar"));
    let mut args = common;
    for (k, v) in &labels {
        args.push("--label".into());
        args.push(format!("{k}={v}"));
    }
    args.extend([
        "--target".into(),
        "awman-published".into(),
        "--provenance=false".into(),
        "--sbom=false".into(),
        "--output".into(),
        format!(
            "type=oci,dest={},compression=gzip,force-compression=true,oci-mediatypes=true",
            tar_path.display()
        ),
        context,
    ]);
    buildx(&args)?;
    let layout = req.out.join(name);
    unpack(&tar_path, &layout)?;

    // 3. Hold the exported bytes against the rules.
    let exported = oci::read_platform(&layout)?;
    ensure!(
        exported.platform == platform,
        "{name}: exported {}",
        exported.platform
    );
    let config = &exported.config["config"];
    let user = config["User"].as_str().unwrap_or("");
    if image.agent.is_some() {
        ensure!(
            user == "awman",
            "{name}: the image runs as {user:?}, not awman"
        );
    }
    ensure!(
        config["WorkingDir"].as_str() == Some("/workspace"),
        "{name}: working directory is {}",
        config["WorkingDir"]
    );
    ensure!(
        config["Entrypoint"].as_array().is_none_or(|e| e.is_empty()),
        "{name}: the image has an entrypoint"
    );
    // A proxy or a CA baked into the image is a build-machine detail. It is
    // tolerated only in a local build that says so through the variable.
    if std::env::var_os(EXTRA_ARGS_ENV).is_none() {
        for env in config["Env"].as_array().into_iter().flatten() {
            let name = env
                .as_str()
                .and_then(|e| e.split('=').next())
                .unwrap_or("")
                .to_ascii_uppercase();
            ensure!(
                !name.ends_with("_PROXY")
                    && !name.contains("CA_BUNDLE")
                    && !name.contains("CA_CERTS"),
                "{name}: the image carries a build machine's {name} setting"
            );
        }
    }
    let got = exported.labels();
    for (k, v) in &labels {
        ensure!(
            got.get(k) == Some(v),
            "{name}: label {k} is {:?}, expected {v:?}",
            got.get(k)
        );
    }
    for local in ["dev.awman.inputs", "dev.awman.repo"] {
        ensure!(
            !got.contains_key(local),
            "{name}: carries the local-build label {local}"
        );
    }
    let limit = image.max_compressed_mib * 1024 * 1024;
    ensure!(
        exported.compressed_bytes() <= limit,
        "{name}: {} MiB compressed is over the limit of {} MiB",
        exported.compressed_bytes() / (1024 * 1024),
        image.max_compressed_mib
    );
    let secrets = oci::scan_secrets(&exported)?;
    ensure!(
        secrets.is_empty(),
        "{name}: possible credentials in the image:\n  {}",
        secrets.join("\n  ")
    );

    let record = PlatformRecord {
        schema: 1,
        name: name.clone(),
        platform: platform.into(),
        manifest: exported.manifest.clone(),
        compressed_bytes: exported.compressed_bytes(),
        layers: exported.layers.len(),
        agent: image.agent.clone(),
        agent_version,
        inputs,
        base_digest,
        labels: got,
    };
    crate::release::util::write_json(&req.out.join(format!("{name}.platform.json")), &record)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_keeps_the_template_and_adds_only_test_stages() {
        let root = crate::gates::root();
        let list = super::super::list::load(&root).unwrap();
        for image in list.images() {
            let template =
                fs::read_to_string(root.join(format!("templates/Dockerfile.{}", image.template)))
                    .unwrap();
            let text = render(&template, &image, &list).unwrap();
            let (own, added) = text.split_once("# ── Added by").unwrap();
            // Every template line but the first FROM is carried over unchanged.
            let carried: Vec<&str> = own.trim_end().lines().collect();
            let original: Vec<&str> = template.trim_end().lines().collect();
            assert_eq!(carried.len(), original.len(), "{}", image.name);
            for (a, b) in carried.iter().zip(&original) {
                if b.starts_with("FROM ") {
                    assert!(a.ends_with(" AS awman-image"), "{a}");
                } else {
                    assert_eq!(a, b);
                }
            }
            assert!(added.contains("--network=none"));
            assert_eq!(
                added.contains("awman-notices"),
                image.notices.is_some(),
                "{}",
                image.name
            );
            // The published stage adds nothing but licence texts.
            let published = added
                .split("FROM awman-published AS awman-verify")
                .next()
                .unwrap();
            assert!(!published.contains("RUN "), "{published}");
        }
    }

    #[test]
    fn inputs_change_with_the_template_and_are_stable_otherwise() {
        let root = crate::gates::root();
        let list = super::super::list::load(&root).unwrap();
        let images = list.images();
        let a = inputs(&root, &images[0], &list).unwrap();
        assert_eq!(a, inputs(&root, &images[0], &list).unwrap());
        assert_ne!(a, inputs(&root, &images[1], &list).unwrap());
    }
}
