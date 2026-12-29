//! The publish steps: join the platforms, push by digest, tag, decide whether
//! a nightly is worth publishing. Every rule about tags lives here, behind
//! the `Registry` trait, so it is tested without a registry.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::{Command, Stdio},
};

use super::{build::PlatformRecord, list::Image, oci};

/// `image.json`: one published (or rehearsed) image. The release command and
/// the tag job read it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImageRecord {
    pub schema: u32,
    pub mode: String,
    pub name: String,
    pub repository: String,
    pub commit: String,
    pub version: String,
    pub agent: Option<String>,
    pub agent_version: Option<String>,
    pub index: String,
    pub platforms: BTreeMap<String, String>,
    pub created: String,
    pub pushed: bool,
    /// Hash of the repository inputs, and the base the image stands on:
    /// what a nightly compares to decide whether anything changed.
    pub inputs: String,
    pub base_digest: String,
    pub compressed_bytes: BTreeMap<String, u64>,
}

pub trait Registry {
    /// The raw manifest of a reference, or `None` when it does not exist.
    fn manifest(&self, reference: &str) -> Result<Option<Vec<u8>>>;
    /// Push a whole layout to `repository@digest`, without any tag.
    fn push_layout(&self, layout: &Path, reference: &str) -> Result<()>;
    /// Copy an image inside the registry, keeping its digest.
    fn copy(&self, from: &str, to: &str) -> Result<()>;
    /// Every tag of a repository; none when the registry does not know it.
    fn tags(&self, repository: &str) -> Result<Vec<String>>;
    /// The labels of an image's configuration.
    fn labels(&self, reference: &str) -> Result<BTreeMap<String, String>>;
}

/// The registry through `skopeo`, which the hosted runners carry.
pub struct Skopeo;

fn loopback(reference: &str) -> bool {
    let host = reference.split('/').next().unwrap_or("");
    host.starts_with("127.0.0.1:") || host.starts_with("localhost:")
}

impl Skopeo {
    fn run(&self, reference: &str, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = Command::new("skopeo");
        cmd.args(args).stdin(Stdio::null());
        if loopback(reference) {
            // A throwaway registry on this machine speaks plain HTTP.
            match args[0] {
                "copy" => {
                    cmd.args(["--src-tls-verify=false", "--dest-tls-verify=false"]);
                }
                _ => {
                    cmd.arg("--tls-verify=false");
                }
            }
        }
        cmd.output().context("skopeo (is it installed?)")
    }
}

/// The registry's own answers for "no such tag" and "no such repository", in
/// words or as the error code. Any other text (a refused login, a 404 from
/// something in between, a missing helper program) is an error, because
/// taking it for "no tag yet" would let a fixed tag be written again.
fn absent(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase().replace('_', " ");
    s.contains("manifest unknown")
        || s.contains("name unknown")
        || s.contains("repository name not known to registry")
}

/// A read that the registry refused. Only [`current_nightly`]'s caller may
/// take this for "nothing there yet".
pub fn refused(error: &str) -> bool {
    let s = error.to_ascii_lowercase();
    s.contains("denied") || s.contains("unauthorized")
}

impl Registry for Skopeo {
    fn manifest(&self, reference: &str) -> Result<Option<Vec<u8>>> {
        let target = format!("docker://{reference}");
        let out = self.run(reference, &["inspect", "--raw", &target])?;
        if out.status.success() {
            return Ok(Some(out.stdout));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if absent(&stderr) {
            return Ok(None);
        }
        bail!("could not read {reference}: {}", stderr.trim());
    }
    fn push_layout(&self, layout: &Path, reference: &str) -> Result<()> {
        let from = format!("oci:{}", layout.display());
        let to = format!("docker://{reference}");
        let out = self.run(
            reference,
            &["copy", "--all", "--preserve-digests", &from, &to],
        )?;
        ensure!(
            out.status.success(),
            "push to {reference} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        let (f, t) = (format!("docker://{from}"), format!("docker://{to}"));
        let out = self.run(to, &["copy", "--all", "--preserve-digests", &f, &t])?;
        ensure!(
            out.status.success(),
            "copy {from} to {to} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }
    fn tags(&self, repository: &str) -> Result<Vec<String>> {
        let target = format!("docker://{repository}");
        let out = self.run(repository, &["list-tags", &target])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if absent(&stderr) {
                return Ok(Vec::new());
            }
            bail!("could not list the tags of {repository}: {}", stderr.trim());
        }
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        v["Tags"]
            .as_array()
            .context("tag listing")?
            .iter()
            .map(|t| Ok(t.as_str().context("tag name")?.to_string()))
            .collect()
    }
    fn labels(&self, reference: &str) -> Result<BTreeMap<String, String>> {
        let target = format!("docker://{reference}");
        let out = self.run(
            reference,
            &[
                "inspect",
                "--config",
                "--override-os",
                "linux",
                "--override-arch",
                "amd64",
                &target,
            ],
        )?;
        ensure!(
            out.status.success(),
            "could not read the configuration of {reference}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let config: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        Ok(config["config"]["Labels"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
            .collect())
    }
}

/// What a run stamps on every image it assembles.
pub struct Stamp<'a> {
    pub mode: &'a str,
    pub version: &'a str,
    pub commit: &'a str,
    pub created: &'a str,
}

/// Join the per-architecture builds of one image. Both platforms must be
/// there, from the same inputs, with the same agent version. The records come
/// from the build jobs, so whatever the layouts can say is read from them.
pub fn assemble(
    image: &Image,
    builds: &[(PlatformRecord, oci::Platform)],
    out: &Path,
    stamp: &Stamp,
    want: &[String],
) -> Result<ImageRecord> {
    let Stamp {
        mode,
        version,
        commit,
        created,
    } = *stamp;
    let mut platforms = BTreeMap::new();
    let mut sizes = BTreeMap::new();
    for (record, layout) in builds {
        ensure!(
            record.name == image.name,
            "{} is not {}",
            record.name,
            image.name
        );
        ensure!(
            record.manifest == layout.manifest,
            "{}: record and layout differ",
            image.name
        );
        ensure!(
            record.platform == layout.platform,
            "{}: the record says {}, the image is {}",
            image.name,
            record.platform,
            layout.platform
        );
        ensure!(
            record.agent == image.agent && record.agent_version.is_some() == image.agent.is_some(),
            "{}: the record names another agent",
            image.name
        );
        if let Some(v) = &record.agent_version {
            super::inspect::agent_version(v).with_context(|| image.name.clone())?;
        }
        ensure!(
            platforms
                .insert(record.platform.clone(), record.manifest.clone())
                .is_none(),
            "{}: {} was built twice",
            image.name,
            record.platform
        );
        sizes.insert(record.platform.clone(), layout.compressed_bytes());
    }
    for p in want {
        ensure!(
            platforms.contains_key(p),
            "{}: no build for {p}",
            image.name
        );
    }
    ensure!(
        platforms.len() == want.len(),
        "{}: unexpected platforms {:?}",
        image.name,
        platforms.keys()
    );
    // The amd64 build stands for the image where one value is recorded.
    let first = &builds
        .iter()
        .find(|(r, _)| r.platform == "linux/amd64")
        .unwrap_or(&builds[0])
        .0;
    for (record, _) in builds {
        ensure!(
            record.agent_version == first.agent_version,
            "{}: the platforms hold different agent versions ({:?} on {}, {:?} on {}); nothing is published",
            image.name,
            first.agent_version,
            first.platform,
            record.agent_version,
            record.platform
        );
        ensure!(
            record.inputs == first.inputs,
            "{}: the platforms were built from different inputs",
            image.name
        );
    }
    let layouts: Vec<oci::Platform> = builds.iter().map(|(_, l)| l.clone()).collect();
    let index = oci::merge(&layouts, out)?;
    Ok(ImageRecord {
        schema: 1,
        mode: mode.into(),
        name: image.name.clone(),
        repository: image.repository.clone(),
        commit: commit.into(),
        version: version.into(),
        agent: image.agent.clone(),
        agent_version: first.agent_version.clone(),
        index,
        platforms,
        created: created.into(),
        pushed: false,
        inputs: first.inputs.clone(),
        // Each platform's label names its own base; this is the amd64 one.
        base_digest: first.base_digest.clone(),
        compressed_bytes: sizes,
    })
}

/// Push by digest only. The registry must answer with the same bytes.
pub fn push(reg: &dyn Registry, record: &ImageRecord, layout: &Path) -> Result<()> {
    oci::require_digest(&record.index)?;
    let reference = format!("{}@{}", record.repository, record.index);
    reg.push_layout(layout, &reference)?;
    let raw = reg
        .manifest(&reference)?
        .with_context(|| format!("{reference} is not there after the push"))?;
    ensure!(
        oci::digest_of(&raw) == record.index,
        "{reference}: the registry holds other bytes"
    );
    let children = oci::children(&raw)?;
    for digest in record.platforms.values() {
        ensure!(
            children.contains(digest),
            "{reference}: platform {digest} is missing from the index"
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Tagged {
    /// The tag already named this digest; nothing was written.
    Already,
    Written,
    /// A moving tag went from another digest to this one.
    Moved {
        from: String,
    },
}

/// Point `repository:tag` at `index`.
///
/// A fixed tag (a release `vX.Y.Z`, a dated nightly) is written once: the
/// same digest again is a no-op and another digest is refused. Only a tag
/// passed as `moving` may change.
pub fn set_tag(
    reg: &dyn Registry,
    repository: &str,
    index: &str,
    tag: &str,
    moving: bool,
) -> Result<Tagged> {
    oci::require_digest(index)?;
    ensure!(
        !moving || tag == "nightly",
        "{tag} is not a moving tag: only `nightly` may move"
    );
    let source = format!("{repository}@{index}");
    let target = format!("{repository}:{tag}");
    ensure!(
        reg.manifest(&source)?.is_some(),
        "{source} does not exist; it has to be pushed first"
    );
    let read =
        || -> Result<Option<String>> { Ok(reg.manifest(&target)?.map(|raw| oci::digest_of(&raw))) };
    // The registry has no compare-and-swap, so for a fixed tag "not there"
    // is asked twice before it is believed.
    let before = match read()? {
        None if !moving => read()?,
        other => other,
    };
    let outcome = match before {
        Some(d) if d == index => return Ok(Tagged::Already),
        Some(d) if !moving => {
            bail!("{target} already names {d}; a fixed tag is never moved (wanted {index})")
        }
        Some(d) => Tagged::Moved { from: d },
        None => Tagged::Written,
    };
    reg.copy(&source, &target)?;
    let after = read()?.with_context(|| format!("{target} is not there after tagging"))?;
    ensure!(
        after == index,
        "{target} names {after} after tagging, not {index}"
    );
    Ok(outcome)
}

const CREATED: &str = "org.opencontainers.image.created";

/// Whether an image with these labels was built after `candidate`.
fn newer(current: &BTreeMap<String, String>, candidate: &str) -> Result<bool> {
    let candidate = awman_time::DateTime::parse_from_rfc3339(candidate).context("build date")?;
    Ok(current
        .get(CREATED)
        .and_then(|c| awman_time::DateTime::parse_from_rfc3339(c).ok())
        .is_some_and(|c| c > candidate))
}

/// The labels of the current `nightly`, or `None` before the first one.
pub fn current_nightly(
    reg: &dyn Registry,
    repository: &str,
) -> Result<Option<BTreeMap<String, String>>> {
    let nightly = format!("{repository}:nightly");
    match reg.manifest(&nightly)? {
        Some(_) => Ok(Some(reg.labels(&nightly)?)),
        None => Ok(None),
    }
}

/// Write the dated tag, then move `nightly`, and never to an older build: a
/// job of an earlier run can be started again days later.
pub fn tag_nightly(reg: &dyn Registry, record: &ImageRecord) -> Result<(Tagged, Tagged)> {
    ensure!(
        record.mode == "nightly" && record.pushed,
        "{}: not a pushed nightly build",
        record.name
    );
    ensure!(
        record.version.starts_with("nightly-"),
        "{}: version {}",
        record.name,
        record.version
    );
    if let Some(current) = current_nightly(reg, &record.repository)? {
        ensure!(
            !newer(&current, &record.created)?,
            "{}: `nightly` was built after this image ({}); it never moves back",
            record.repository,
            record.created
        );
    }
    // The dated tag first: if the move fails, `nightly` is where it was.
    let dated = set_tag(
        reg,
        &record.repository,
        &record.index,
        &record.version,
        false,
    )?;
    let moved = set_tag(reg, &record.repository, &record.index, "nightly", true)?;
    Ok((dated, moved))
}

/// Write `version` on every image that the seal lists. `attested` proves that
/// this repository's image workflow built a reference from the release
/// commit; every image has to pass it before the first tag is written.
/// Returns one line per image and whether all were written.
///
/// With `dry_run` nothing is written: every pushed digest must be served and
/// attested, and its version tag must be free or already right. A rehearsal
/// seals images that were not pushed; there is nothing to ask about those.
pub fn tag_release(
    reg: &dyn Registry,
    known: &[Image],
    seal: &serde_json::Value,
    version: &str,
    dry_run: bool,
    attested: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<(Vec<String>, usize)> {
    release_tag(version)?;
    let images = seal["images"]
        .as_array()
        .context("the seal lists no images")?;
    ensure!(!images.is_empty(), "the seal lists no images");
    let mut wanted = Vec::new();
    for entry in images {
        let name = entry["name"].as_str().context("image name")?;
        let repository = entry["repository"].as_str().context("image repository")?;
        let index = entry["index"].as_str().context("image index")?;
        oci::require_digest(index)?;
        let pushed = entry["pushed"].as_bool() == Some(true);
        ensure!(
            pushed || dry_run,
            "{name}: the seal does not say this image was pushed"
        );
        // Only this repository's own packages are ever tagged.
        ensure!(
            known
                .iter()
                .any(|i| i.name == name && i.repository == repository),
            "{repository} is not one of awman's image packages"
        );
        if pushed {
            wanted.push((repository, index));
        }
    }
    for (repository, index) in &wanted {
        attested(&format!("{repository}@{index}")).with_context(|| {
            format!("{repository}@{index}: no valid attestation; no tag written")
        })?;
    }
    if dry_run {
        let mut lines = vec![format!(
            "dry run: {} of {} sealed images were pushed; no tag is written",
            wanted.len(),
            images.len()
        )];
        for (repository, index) in wanted {
            let served = reg.manifest(&format!("{repository}@{index}"))?;
            ensure!(served.is_some(), "{repository}@{index} is not served");
            if let Some(tagged) = reg.manifest(&format!("{repository}:{version}"))? {
                let tagged = oci::digest_of(&tagged);
                ensure!(
                    tagged == index,
                    "{repository}:{version} already names {tagged}, not {index}"
                );
            }
            lines.push(format!("{repository}@{index}: served and attested"));
        }
        return Ok((lines, 0));
    }
    let (mut lines, mut failed) = (Vec::new(), 0);
    for (repository, index) in wanted {
        lines.push(match set_tag(reg, repository, index, version, false) {
            Ok(outcome) => format!("{repository}:{version} -> {index} ({outcome:?})"),
            Err(e) => {
                failed += 1;
                format!("FAIL: {repository}:{version}: {e:#}")
            }
        });
    }
    Ok((lines, failed))
}

/// Write the version tag of one image that the sealed release left out. The
/// seal cannot name its digest, so `late` does; the seal still decides that
/// this name may come late, and the attestation that the release commit made
/// the bytes.
pub fn tag_late(
    reg: &dyn Registry,
    image: &Image,
    seal: &serde_json::Value,
    late: &crate::release::evidence::LateImage,
    (version, commit): (&str, &str),
    attested: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<String> {
    release_tag(version)?;
    ensure!(
        seal["version"] == version && seal["commit"] == commit,
        "the seal is for another release"
    );
    let lists = |key: &str| {
        (seal[key].as_array().into_iter().flatten()).any(|i| {
            i["name"] == image.name.as_str() || i["repository"] == image.repository.as_str()
        })
    };
    let left_out = (seal["images_left_out"].as_array().into_iter().flatten())
        .any(|i| i["name"] == image.name.as_str() && i["repository"] == image.repository.as_str());
    ensure!(
        left_out && !lists("images") && image.agent.is_some(),
        "{version} did not leave out {}",
        image.name
    );
    ensure!(
        late.schema == 1
            && late.name == image.name
            && late.repository == image.repository
            && late.version == version
            && late.commit == commit,
        "the late image file is for another image or release"
    );
    oci::require_digest(&late.index)?;
    let reference = format!("{}@{}", late.repository, late.index);
    attested(&reference)
        .with_context(|| format!("{reference}: no valid attestation; no tag written"))?;
    let outcome = set_tag(reg, &late.repository, &late.index, version, false)?;
    Ok(format!(
        "{}:{version} -> {} ({outcome:?})",
        late.repository, late.index
    ))
}

pub fn release_tag(version: &str) -> Result<()> {
    ensure!(
        crate::release::util::valid_version(version),
        "{version:?} is not a release version (vX.Y.Z)"
    );
    Ok(())
}

/// Whether tonight's build differs from what `nightly` holds.
pub fn nightly_decision(
    current: Option<&BTreeMap<String, String>>,
    candidate: &ImageRecord,
    today: awman_time::NaiveDate,
    refresh_days: u32,
) -> (bool, String) {
    let Some(current) = current else {
        return (true, "there is no nightly yet".into());
    };
    match newer(current, &candidate.created) {
        Ok(false) => {}
        Ok(true) => return (false, "the current nightly was built later".into()),
        Err(e) => return (false, format!("this build has no usable date: {e:#}")),
    }
    let get = |k: &str| current.get(k).map(String::as_str).unwrap_or("");
    let version = candidate.agent_version.as_deref().unwrap_or("");
    if get("awman.agent.cli.version") != version {
        return (
            true,
            format!(
                "agent version {} -> {version}",
                get("awman.agent.cli.version")
            ),
        );
    }
    if get("awman.image.inputs") != candidate.inputs {
        return (true, "the recipe, the template or the test changed".into());
    }
    if get("org.opencontainers.image.base.digest") != candidate.base_digest {
        return (true, "the base image changed".into());
    }
    let age = awman_time::DateTime::parse_from_rfc3339(get(CREATED))
        .ok()
        .map(|c| (today - c.date_naive()).num_days());
    match age {
        Some(days) if days < i64::from(refresh_days) => (
            false,
            format!("nothing changed; the nightly is {days} days old"),
        ),
        Some(days) => (
            true,
            format!("nothing changed, but the nightly is {days} days old"),
        ),
        None => (true, "the nightly has no build date".into()),
    }
}

pub fn read_record(path: &Path) -> Result<ImageRecord> {
    let record: ImageRecord =
        serde_json::from_slice(&fs::read(path).with_context(|| path.display().to_string())?)
            .with_context(|| path.display().to_string())?;
    ensure!(
        record.schema == 1,
        "{}: unknown record schema",
        path.display()
    );
    Ok(record)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A registry in memory: digests by reference.
    #[derive(Default)]
    pub struct FakeRegistry {
        pub refs: RefCell<BTreeMap<String, Vec<u8>>>,
        pub writes: RefCell<Vec<String>>,
        pub fail_copy: RefCell<bool>,
        /// Labels by digest.
        pub labels: RefCell<BTreeMap<String, BTreeMap<String, String>>>,
    }
    impl FakeRegistry {
        pub fn put(&self, repository: &str, raw: &[u8]) -> String {
            let digest = oci::digest_of(raw);
            self.refs
                .borrow_mut()
                .insert(format!("{repository}@{digest}"), raw.to_vec());
            digest
        }
        pub fn digest(&self, reference: &str) -> Option<String> {
            self.refs.borrow().get(reference).map(|r| oci::digest_of(r))
        }
    }
    impl Registry for FakeRegistry {
        fn manifest(&self, reference: &str) -> Result<Option<Vec<u8>>> {
            Ok(self.refs.borrow().get(reference).cloned())
        }
        fn push_layout(&self, _: &Path, _: &str) -> Result<()> {
            unreachable!("tests put manifests directly")
        }
        fn copy(&self, from: &str, to: &str) -> Result<()> {
            ensure!(!*self.fail_copy.borrow(), "registry unavailable");
            let raw = self.refs.borrow().get(from).cloned().context("source")?;
            self.refs.borrow_mut().insert(to.to_string(), raw);
            self.writes.borrow_mut().push(to.to_string());
            Ok(())
        }
        fn tags(&self, repository: &str) -> Result<Vec<String>> {
            let prefix = format!("{repository}:");
            let refs = self.refs.borrow();
            Ok(refs
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix).map(str::to_owned))
                .collect())
        }
        fn labels(&self, reference: &str) -> Result<BTreeMap<String, String>> {
            let digest = self.digest(reference).context("reference")?;
            Ok(self
                .labels
                .borrow()
                .get(&digest)
                .cloned()
                .unwrap_or_default())
        }
    }

    pub const REPO: &str = "ghcr.io/prettysmartdev/awman-codex";

    #[test]
    fn a_release_tag_is_written_once_and_never_moved() {
        let reg = FakeRegistry::default();
        let first = reg.put(REPO, b"first");
        let second = reg.put(REPO, b"second");
        assert_eq!(
            set_tag(&reg, REPO, &first, "v0.16.0", false).unwrap(),
            Tagged::Written
        );
        // The same command again changes nothing and writes nothing.
        assert_eq!(
            set_tag(&reg, REPO, &first, "v0.16.0", false).unwrap(),
            Tagged::Already
        );
        assert_eq!(reg.writes.borrow().len(), 1);
        let err = set_tag(&reg, REPO, &second, "v0.16.0", false).unwrap_err();
        assert!(format!("{err:#}").contains("never moved"), "{err:#}");
        assert_eq!(reg.digest(&format!("{REPO}:v0.16.0")), Some(first));
    }

    #[test]
    fn only_nightly_may_move_and_a_dated_nightly_may_not() {
        let reg = FakeRegistry::default();
        let old = reg.put(REPO, b"old");
        let new = reg.put(REPO, b"new");
        set_tag(&reg, REPO, &old, "nightly", true).unwrap();
        assert_eq!(
            set_tag(&reg, REPO, &new, "nightly", true).unwrap(),
            Tagged::Moved { from: old.clone() }
        );
        set_tag(&reg, REPO, &old, "nightly-20261227", false).unwrap();
        assert!(set_tag(&reg, REPO, &new, "nightly-20261227", false).is_err());
        // Nothing but `nightly` can be asked to move, a release tag least of all.
        assert!(set_tag(&reg, REPO, &new, "v0.16.0", true).is_err());
        assert!(set_tag(&reg, REPO, &new, "nightly-20261227", true).is_err());
    }

    #[test]
    fn a_tag_needs_a_pushed_digest_and_a_failed_copy_leaves_the_old_tag() {
        let reg = FakeRegistry::default();
        let old = reg.put(REPO, b"old");
        set_tag(&reg, REPO, &old, "nightly", true).unwrap();
        let missing = oci::digest_of(b"never pushed");
        assert!(set_tag(&reg, REPO, &missing, "nightly", true).is_err());
        let new = reg.put(REPO, b"new");
        *reg.fail_copy.borrow_mut() = true;
        assert!(set_tag(&reg, REPO, &new, "nightly", true).is_err());
        assert_eq!(reg.digest(&format!("{REPO}:nightly")), Some(old));
    }

    fn record(version: &str, inputs: &str) -> ImageRecord {
        ImageRecord {
            schema: 1,
            mode: "nightly".into(),
            name: "awman-codex".into(),
            repository: REPO.into(),
            commit: "c".into(),
            version: "nightly-20261227".into(),
            agent: Some("codex".into()),
            agent_version: Some(version.into()),
            index: oci::digest_of(b"i"),
            platforms: BTreeMap::new(),
            created: "2026-12-27T00:00:00Z".into(),
            pushed: false,
            inputs: inputs.into(),
            base_digest: "sha256:b".into(),
            compressed_bytes: BTreeMap::new(),
        }
    }

    #[test]
    fn a_nightly_is_published_only_when_something_changed_or_it_is_old() {
        let today = awman_time::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let labels =
            |version: &str, inputs: &str, base: &str, created: &str| -> BTreeMap<String, String> {
                [
                    ("awman.agent.cli.version", version),
                    ("awman.image.inputs", inputs),
                    ("org.opencontainers.image.base.digest", base),
                    ("org.opencontainers.image.created", created),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
            };
        let candidate = record("1.2.3", "in");
        let decide = |current: Option<&BTreeMap<String, String>>| {
            nightly_decision(current, &candidate, today, 7)
        };
        assert!(decide(None).0);
        let same = labels("1.2.3", "in", "sha256:b", "2026-12-25T03:00:00Z");
        assert_eq!(
            decide(Some(&same)),
            (false, "nothing changed; the nightly is 2 days old".into())
        );
        assert!(
            decide(Some(&labels(
                "1.2.2",
                "in",
                "sha256:b",
                "2026-12-25T03:00:00Z"
            )))
            .0
        );
        assert!(
            decide(Some(&labels(
                "1.2.3",
                "other",
                "sha256:b",
                "2026-12-25T03:00:00Z"
            )))
            .0
        );
        assert!(
            decide(Some(&labels(
                "1.2.3",
                "in",
                "sha256:x",
                "2026-12-25T03:00:00Z"
            )))
            .0
        );
        // A week without changes still publishes, for fixed system packages.
        assert!(
            decide(Some(&labels(
                "1.2.3",
                "in",
                "sha256:b",
                "2026-12-20T03:00:00Z"
            )))
            .0
        );
    }

    #[test]
    fn nightly_never_moves_to_an_older_build() {
        let reg = FakeRegistry::default();
        let push = |raw: &[u8], created: &str, version: &str| {
            let index = reg.put(REPO, raw);
            let labels = BTreeMap::from([(CREATED.to_string(), created.to_string())]);
            reg.labels.borrow_mut().insert(index.clone(), labels);
            ImageRecord {
                index,
                created: created.into(),
                version: version.into(),
                pushed: true,
                ..record("1.2.3", "in")
            }
        };
        let old = push(b"old", "2026-12-20T04:41:00Z", "nightly-20261220");
        let new = push(b"new", "2026-12-27T04:41:00Z", "nightly-20261227");
        tag_nightly(&reg, &new).unwrap();
        // The failed job of last week's run, started again today.
        let current = current_nightly(&reg, REPO).unwrap().unwrap();
        let today = awman_time::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let (publish, why) = nightly_decision(Some(&current), &old, today, 7);
        assert!(!publish && why.contains("later"), "{why}");
        let err = tag_nightly(&reg, &old).unwrap_err();
        assert!(format!("{err:#}").contains("never moves back"));
        assert_eq!(reg.tags(REPO).unwrap(), vec!["nightly", "nightly-20261227"]);
        // The same build again (a repeated job) is a no-op.
        assert_eq!(
            tag_nightly(&reg, &new).unwrap(),
            (Tagged::Already, Tagged::Already)
        );
    }

    #[test]
    fn a_release_tags_nothing_unless_every_sealed_digest_is_attested() {
        let list = crate::images::list::load(&crate::gates::root()).unwrap();
        let known: Vec<Image> = list.images().into_iter().take(2).collect();
        let reg = FakeRegistry::default();
        let images: Vec<_> = known
            .iter()
            .map(|i| {
                let index = reg.put(&i.repository, i.name.as_bytes());
                serde_json::json!({"name": i.name, "repository": i.repository,
                    "index": index, "pushed": true})
            })
            .collect();
        let seal = serde_json::json!({ "images": images });
        let second = known[1].repository.clone();
        let err = tag_release(&reg, &known, &seal, "v1.0.0", false, &mut |r| {
            ensure!(!r.starts_with(&second), "no attestation");
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("no tag written"), "{err:#}");
        assert!(reg.writes.borrow().is_empty());
        let mut asked = Vec::new();
        let (lines, failed) = tag_release(&reg, &known, &seal, "v1.0.0", false, &mut |r| {
            asked.push(r.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!((lines.len(), failed, reg.writes.borrow().len()), (2, 0, 2));
        assert!(asked.iter().all(|r| r.contains("@sha256:")), "{asked:?}");
        // A package that is not awman's, or a digest that was not pushed.
        let mut foreign = seal.clone();
        foreign["images"][0]["repository"] = "ghcr.io/other/x".into();
        assert!(tag_release(&reg, &known, &foreign, "v1.0.0", false, &mut |_| Ok(())).is_err());
        let mut unpushed = seal;
        unpushed["images"][0]["pushed"] = false.into();
        assert!(tag_release(&reg, &known, &unpushed, "v1.0.0", false, &mut |_| Ok(())).is_err());
    }

    #[test]
    fn a_dry_run_of_the_tagging_checks_every_pushed_image_and_writes_nothing() {
        let list = crate::images::list::load(&crate::gates::root()).unwrap();
        let known: Vec<Image> = list.images().into_iter().take(2).collect();
        let reg = FakeRegistry::default();
        let entry = |i: &Image, index: String, pushed: bool| {
            serde_json::json!({"name": i.name, "repository": i.repository,
                "index": index, "pushed": pushed})
        };
        let first = reg.put(&known[0].repository, b"first");
        let absent = oci::digest_of(b"never pushed");
        let run = |seal: &serde_json::Value, attested: bool| {
            tag_release(&reg, &known, seal, "v1.0.0", true, &mut |_| {
                ensure!(attested, "no attestation");
                Ok(())
            })
        };
        // A rehearsal: nothing was pushed, so nothing is asked of the registry.
        let rehearsal = serde_json::json!({"images": [entry(&known[0], absent.clone(), false)]});
        assert!(run(&rehearsal, false).unwrap().0[0].contains("0 of 1"));
        let good = serde_json::json!({"images": [entry(&known[0], first.clone(), true)]});
        assert_eq!(run(&good, true).unwrap().1, 0);
        assert!(run(&good, false).is_err());
        let missing = serde_json::json!({"images": [entry(&known[1], absent, true)]});
        let err = run(&missing, true).unwrap_err();
        assert!(format!("{err:#}").contains("is not served"), "{err:#}");
        assert!(reg.writes.borrow().is_empty());
        // The version already names something else: said before the Git tag.
        let other = reg.put(&known[0].repository, b"other");
        set_tag(&reg, &known[0].repository, &other, "v1.0.0", false).unwrap();
        let err = run(&good, true).unwrap_err();
        assert!(format!("{err:#}").contains("already names"), "{err:#}");
        assert_eq!(reg.writes.borrow().len(), 1);
    }

    #[test]
    fn only_the_registrys_own_answer_counts_as_absent() {
        for yes in [
            "reading manifest x in ghcr.io/a/b: manifest unknown",
            "MANIFEST_UNKNOWN: manifest unknown to registry",
            "name unknown: repository name not known to registry",
            "fetching tags list: repository name not known to registry",
        ] {
            assert!(absent(yes), "{yes}");
        }
        for no in [
            "exec: \"docker-credential-x\": executable file not found in $PATH",
            "unexpected status 404 Not Found",
            "denied: requested access to the resource is denied",
            "unauthorized: authentication required",
            "dial tcp: lookup ghcr.io: no such host",
        ] {
            assert!(!absent(no), "{no}");
        }
    }

    #[test]
    fn assemble_trusts_the_layouts_and_refuses_a_record_that_differs() {
        use crate::images::inspect::fixture;
        let list = crate::images::list::load(&crate::gates::root()).unwrap();
        let image = list.image("awman-codex").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let build = |arch: &str| {
            let layout = fixture::layout(
                &tmp.path().join(arch),
                arch,
                fixture::config(&BTreeMap::new()),
                &fixture::accounts(),
            );
            let record = PlatformRecord {
                schema: 1,
                name: image.name.clone(),
                platform: layout.platform.clone(),
                manifest: layout.manifest.clone(),
                compressed_bytes: 7,
                layers: 1,
                agent: Some("codex".into()),
                agent_version: Some("1.2.3".into()),
                inputs: "i".into(),
                base_digest: "b".into(),
                labels: BTreeMap::new(),
            };
            (record, layout)
        };
        let stamp = Stamp {
            mode: "release",
            version: "v1.0.0",
            commit: "c",
            created: "t",
        };
        let good = vec![build("amd64"), build("arm64")];
        let run = |builds: &[(PlatformRecord, oci::Platform)], out: &str| {
            assemble(
                &image,
                builds,
                &tmp.path().join(out),
                &stamp,
                &list.platforms,
            )
        };
        // A stray blob in a build's folder does not reach the pushed layout.
        let stray = format!("blobs/sha256/{}", "e".repeat(64));
        fs::write(tmp.path().join("amd64").join(&stray), "x").unwrap();
        let record = run(&good, "out").unwrap();
        assert!(!tmp.path().join("out").join(&stray).exists());
        assert_eq!(
            record.compressed_bytes["linux/amd64"],
            good[0].1.compressed_bytes()
        );
        let mut swapped = good.clone();
        swapped[0].0.platform = "linux/arm64".into();
        swapped[1].0.platform = "linux/amd64".into();
        assert!(format!("{:#}", run(&swapped, "o2").unwrap_err()).contains("the image is"));
        let mut version = good;
        for b in &mut version {
            b.0.agent_version = Some("1.2.3\n::error::x".into());
        }
        assert!(run(&version, "o3").is_err());
    }

    /// The state branch names the digest of a late image; the seal decides
    /// whether that name may come late, and the attestation whether the bytes
    /// are this release's.
    #[test]
    fn a_late_image_is_tagged_only_when_the_seal_left_it_out() {
        use crate::release::evidence::LateImage;
        use serde_json::json;
        let list = crate::images::list::load(&crate::gates::root()).unwrap();
        let (base, image) = (list.images()[0].clone(), list.images()[1].clone());
        let reg = FakeRegistry::default();
        let index = reg.put(&image.repository, b"late");
        let (version, commit) = ("v1.0.0", "2".repeat(40));
        let entry = |i: &Image| json!({"name": i.name, "repository": i.repository});
        let seal = json!({"version": version, "commit": commit,
            "images": [entry(&base)], "images_left_out": [entry(&image)]});
        let late = LateImage {
            schema: 1,
            name: image.name.clone(),
            repository: image.repository.clone(),
            version: version.into(),
            commit: commit.clone(),
            index: index.clone(),
            platforms: BTreeMap::new(),
            agent: image.agent.clone(),
            agent_version: Some("1.2.3".into()),
            run_id: 7,
        };
        let tag = |image: &Image, seal: &serde_json::Value, late: &LateImage, genuine: bool| {
            tag_late(&reg, image, seal, late, (version, &commit), &mut |r| {
                assert_eq!(r, format!("{}@{index}", image.repository));
                ensure!(genuine, "no attestation");
                Ok(())
            })
        };
        let nothing = json!({"version": version, "commit": commit, "images": [entry(&base)]});
        let mut both = seal.clone();
        both["images"] = json!([entry(&base), entry(&image)]);
        let mut other = seal.clone();
        other["commit"] = json!("3".repeat(40));
        for (image, seal) in [
            (&image, &nothing),
            (&image, &both),
            (&image, &other),
            (&base, &seal),
        ] {
            tag(image, seal, &late, true).unwrap_err();
        }
        for wrong in [
            LateImage {
                name: base.name.clone(),
                ..late.clone()
            },
            LateImage {
                repository: base.repository.clone(),
                ..late.clone()
            },
            LateImage {
                version: "v1.0.1".into(),
                ..late.clone()
            },
            LateImage {
                commit: "3".repeat(40),
                ..late.clone()
            },
            LateImage {
                index: "sha256:x".into(),
                ..late.clone()
            },
        ] {
            tag(&image, &seal, &wrong, true).unwrap_err();
        }
        let e = tag(&image, &seal, &late, false).unwrap_err();
        assert!(format!("{e:#}").contains("no valid attestation"), "{e:#}");
        assert!(reg.writes.borrow().is_empty());

        assert!(tag(&image, &seal, &late, true).unwrap().contains("Written"));
        assert!(tag(&image, &seal, &late, true).unwrap().contains("Already"));
        let second = LateImage {
            index: reg.put(&image.repository, b"second"),
            ..late.clone()
        };
        let e = tag_late(
            &reg,
            &image,
            &seal,
            &second,
            (version, &commit),
            &mut |_| Ok(()),
        );
        assert!(format!("{:#}", e.unwrap_err()).contains("never moved"));
    }
}
