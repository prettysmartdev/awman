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
    inspect,
    list::{Image, ImageList},
    oci,
};
use crate::release::util::{sha256, sha256_file};

pub const CHECKS_DIR: &str = "ci/agent-images/checks";
pub const NOTICES_DIR: &str = "ci/agent-images/notices";
pub const SOURCE: &str = "https://github.com/prettysmartdev/awman";
/// Extra `docker buildx build` arguments, split on whitespace: a proxy or a
/// mirror for a machine that cannot reach the internet directly. Refused on
/// GitHub Actions (`super::refuse_overrides`).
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
        text.push_str(&format!(
            "COPY --from=awman-notices / {}/\n",
            notices_target(image)
        ));
    }
    text.push_str(&verify_stages("awman-published", image, true));
    Ok(text)
}

/// Where an image keeps the licence texts awman adds. An agent image has its
/// own folder beside the one it inherits from the base.
fn notices_target(image: &Image) -> &'static str {
    match image.agent {
        Some(_) => "/usr/share/licenses/awman-agent",
        None => "/usr/share/licenses/awman-base",
    }
}

/// The stages that test `from` as the user an agent runs as, and hand the
/// results out. The offline part has no network.
fn verify_stages(from: &str, image: &Image, installers: bool) -> String {
    let mut text = format!("\nFROM {from} AS awman-verify\n");
    if image.agent.is_none() {
        // The base ends as root for `FROM` users; agents run on it as awman.
        text.push_str("USER awman\nENV HOME=/home/awman\nWORKDIR /workspace\n");
    }
    text.push_str(
        "RUN --network=none --mount=type=bind,from=awman-checks,target=/awman-checks \\\n    bash /awman-checks/verify.sh offline\n",
    );
    if installers {
        text.push_str(
            "RUN --mount=type=bind,from=awman-checks,target=/awman-checks \\\n    bash /awman-checks/verify.sh installers\n",
        );
    }
    text.push_str(
        "\nFROM scratch AS awman-report\nCOPY --from=awman-verify /tmp/awman-verify/ /\n",
    );
    text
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
    add("setuid", &read(format!("{CHECKS_DIR}/setuid-allowed.txt"))?);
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

/// The `awman-base` layout for an agent build: the folder of a local build, or
/// the archive beside it when only that is there (after an artifact
/// download). Publishing never reads a folder; see `accepted`.
fn base_layout(dir: &Path) -> Result<PathBuf> {
    if !dir.join("index.json").exists() {
        oci::unpack_archive(&dir.with_extension("tar"), dir)?;
    }
    Ok(dir.to_path_buf())
}

/// One platform of an image as a build job handed it over: exactly the archive
/// and its record, the archive with the SHA-256 that awman accepted, unpacked
/// into `dest`, a new folder. Whatever else is in `dir` is an error, so
/// nothing that was not accepted can be read by mistake.
pub fn accepted(
    dir: &Path,
    name: &str,
    sha: &str,
    dest: &Path,
) -> Result<(PlatformRecord, oci::Platform)> {
    let (tar_name, record_name) = (format!("{name}.tar"), format!("{name}.platform.json"));
    for entry in fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        ensure!(
            (file == tar_name || file == record_name) && entry.file_type()?.is_file(),
            "{}: unexpected {file:?} beside the archive",
            dir.display()
        );
    }
    let tar_path = dir.join(tar_name);
    let actual = sha256_file(&tar_path)?;
    ensure!(
        actual == sha,
        "{}: sha256 {actual}, but awman accepted {sha:?}",
        tar_path.display()
    );
    oci::unpack_archive(&tar_path, dest)?;
    let record = crate::release::util::read_json(&dir.join(record_name))?;
    Ok((record, oci::read_platform(dest)?))
}

/// The labels of a published image.
pub fn labels(
    image: &Image,
    agent_version: Option<&str>,
    inputs: &str,
    base_digest: &str,
    (version, commit, created): (&str, &str, &str),
) -> Vec<(String, String)> {
    let description = match (&image.agent, agent_version) {
        (Some(agent), Some(v)) => format!("awman default agent image. Preinstalled: {agent} {v}."),
        _ => "awman default base image.".to_string(),
    };
    let mut labels: Vec<(String, String)> = [
        ("title", image.name.as_str()),
        ("description", &description),
        ("source", SOURCE),
        ("revision", commit),
        ("created", created),
        ("version", version),
        ("base.digest", base_digest),
    ]
    .into_iter()
    .map(|(k, v)| (format!("org.opencontainers.image.{k}"), v.to_string()))
    .collect();
    labels.push(("awman.image.inputs".into(), inputs.into()));
    if let (Some(agent), Some(v)) = (&image.agent, agent_version) {
        labels.push(("awman.agent".into(), agent.clone()));
        labels.push(("awman.agent.cli.version".into(), v.into()));
    }
    labels
}

/// The Debian pin: the same for every image, so a rebuilt awman-base alone
/// never makes a nightly look changed.
pub fn base_digest(list: &ImageList) -> &str {
    list.base.from.rsplit('@').next().unwrap_or_default()
}

/// A result file of the in-image test. The image wrote it: only a small
/// plain file counts, never a link that this machine would follow.
fn read_report(report: &Path, part: &str) -> Result<String> {
    let path = report.join(part);
    let meta = fs::symlink_metadata(&path).with_context(|| path.display().to_string())?;
    ensure!(
        meta.is_file() && meta.len() <= 4096,
        "{}: not a small plain file",
        path.display()
    );
    Ok(fs::read_to_string(&path)?
        .trim_end_matches('\n')
        .to_string())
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
    for f in ["verify.sh", "setuid-allowed.txt"] {
        fs::copy(root.join(CHECKS_DIR).join(f), work.join("checks").join(f))?;
    }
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
            image.notices.as_ref().map_or("", |_| notices_target(image))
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
    let base_digest = base_digest(list).to_string();
    match (&image.agent, req.base) {
        (Some(_), Some(base)) => {
            let base = oci::read_platform(&base_layout(base)?)?;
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
    //    layers. Step 2 exports those layers from the builder's cache. If the
    //    builder dropped one in between, an unpinned installer runs a second
    //    time, so step 3 tests the exported bytes themselves.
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
            read_report(&report, part)? == "ok",
            "{name}: the in-image test did not finish its {part} part"
        );
    }
    let agent_version = match &image.agent {
        Some(_) => {
            let v = read_report(&report, "agent-version")?;
            inspect::agent_version(&v).with_context(|| name.clone())?;
            Some(v)
        }
        None => None,
    };

    // 2. Export the tested image with its labels.
    let inputs = inputs(root, image, list)?;
    let labels = labels(
        image,
        agent_version.as_deref(),
        &inputs,
        &base_digest,
        (req.version, req.commit, req.created),
    );
    let tar_path = req.out.join(format!("{name}.tar"));
    let mut args = common.clone();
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
        context.clone(),
    ]);
    buildx(&args)?;
    let layout = req.out.join(name);
    if layout.exists() {
        fs::remove_dir_all(&layout)?;
    }
    oci::unpack_archive(&tar_path, &layout)?;

    // 3. The offline test again, on the exported manifest by digest.
    let exported = oci::read_platform(&layout)?;
    ensure!(
        exported.platform == platform,
        "{name}: exported {}",
        exported.platform
    );
    let dockerfile = work.join("Dockerfile.exported");
    fs::write(&dockerfile, verify_stages("awman-exported", image, false))?;
    let report = work.join("report-exported");
    buildx(&[
        "--file".into(),
        dockerfile.display().to_string(),
        "--platform".into(),
        platform.into(),
        "--build-context".into(),
        format!("awman-checks={}", abs(&work.join("checks"))?.display()),
        "--build-context".into(),
        format!(
            "awman-exported=oci-layout://{}@{}",
            abs(&layout)?.display(),
            exported.manifest
        ),
        "--target".into(),
        "awman-report".into(),
        "--output".into(),
        format!("type=local,dest={}", report.display()),
        context,
    ])?;
    ensure!(
        read_report(&report, "offline")? == "ok",
        "{name}: the exported image did not finish the in-image test"
    );
    if let Some(tested) = &agent_version {
        let found = read_report(&report, "agent-version")?;
        ensure!(
            found == *tested,
            "{name}: the exported image holds version {found}, but {tested} was built and tested"
        );
    }

    // 4. Hold the exported bytes against the rules.
    inspect::check(
        &exported,
        &inspect::Rules {
            name,
            is_agent: image.agent.is_some(),
            labels: &labels,
            max_compressed_mib: image.max_compressed_mib,
            setuid: &inspect::setuid_allowed(root)?,
            build_machine_settings: std::env::var_os(EXTRA_ARGS_ENV).is_some(),
        },
    )?;
    // The label that the exported image carries is the version the test read.
    ensure!(
        exported.labels().get("awman.agent.cli.version") == agent_version.as_ref(),
        "{name}: the exported image names another agent version than the test"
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
        labels: exported.labels(),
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
            // The export is tested by the same stages, without a network.
            let again = verify_stages("awman-exported", &image, false);
            assert!(again.contains("FROM awman-exported AS awman-verify"));
            assert!(again.contains("--network=none"));
            assert!(again.contains("verify.sh offline") && !again.contains("installers"));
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

    #[test]
    fn only_the_accepted_archive_is_read_and_only_into_a_new_folder() {
        use inspect::fixture::{accounts, archive, config, file, layout};
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        let record = |manifest: &str| PlatformRecord {
            schema: 1,
            name: "awman-codex".into(),
            platform: "linux/amd64".into(),
            manifest: manifest.into(),
            compressed_bytes: 1,
            layers: 1,
            agent: None,
            agent_version: None,
            inputs: "i".into(),
            base_digest: "b".into(),
            labels: BTreeMap::new(),
        };
        let plain = config(&BTreeMap::new());
        let good = layout(&at("good"), "amd64", plain.clone(), &accounts());
        fs::create_dir_all(at("in")).unwrap();
        archive(&at("good"), &at("in/awman-codex.tar"));
        crate::release::util::write_json(
            &at("in/awman-codex.platform.json"),
            &record(&good.manifest),
        )
        .unwrap();
        let sha = sha256_file(&at("in/awman-codex.tar")).unwrap();
        let run = |sha: &str, dest: &str| accepted(&at("in"), "awman-codex", sha, &at(dest));
        assert_eq!(run(&sha, "a").unwrap().1.manifest, good.manifest);
        // Any other hash, none at all, or a folder that is already there.
        assert!(run(&"0".repeat(64), "b").is_err());
        assert!(run("", "b").is_err());
        assert!(format!("{:#}", run(&sha, "a").unwrap_err()).contains("already exists"));
        // An unpacked layout of another image beside the accepted archive.
        let evil = file("opt/x", "untested");
        layout(&at("in/awman-codex"), "amd64", plain, &[evil]);
        let err = run(&sha, "c").unwrap_err();
        assert!(format!("{err:#}").contains("unexpected"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_test_report_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("ok"), "1.2.3\n").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("ok"), tmp.path().join("link")).unwrap();
        assert_eq!(read_report(tmp.path(), "ok").unwrap(), "1.2.3");
        assert!(read_report(tmp.path(), "link").is_err());
    }
}
