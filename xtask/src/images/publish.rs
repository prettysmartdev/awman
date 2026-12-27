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

fn absent(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("manifest unknown") || s.contains("name unknown") || s.contains("not found")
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

/// Join the per-architecture builds of one image. Both platforms must be
/// there, from the same inputs, with the same agent version.
/// What a run stamps on every image it assembles.
pub struct Stamp<'a> {
    pub mode: &'a str,
    pub version: &'a str,
    pub commit: &'a str,
    pub created: &'a str,
}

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
            platforms
                .insert(record.platform.clone(), record.manifest.clone())
                .is_none(),
            "{}: {} was built twice",
            image.name,
            record.platform
        );
        sizes.insert(record.platform.clone(), record.compressed_bytes);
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
    let before = reg.manifest(&target)?.map(|raw| oci::digest_of(&raw));
    let outcome = match before {
        Some(d) if d == index => return Ok(Tagged::Already),
        Some(d) if !moving => {
            bail!("{target} already names {d}; a fixed tag is never moved (wanted {index})")
        }
        Some(d) => Tagged::Moved { from: d },
        None => Tagged::Written,
    };
    reg.copy(&source, &target)?;
    let after = reg
        .manifest(&target)?
        .map(|raw| oci::digest_of(&raw))
        .with_context(|| format!("{target} is not there after tagging"))?;
    ensure!(
        after == index,
        "{target} names {after} after tagging, not {index}"
    );
    Ok(outcome)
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
    today: chrono::NaiveDate,
    refresh_days: u32,
) -> (bool, String) {
    let Some(current) = current else {
        return (true, "there is no nightly yet".into());
    };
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
    let age = chrono::DateTime::parse_from_rfc3339(get("org.opencontainers.image.created"))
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

/// Every image tag a published release sealed, checked against the
/// registry: each must still name the sealed digest. Returns one line per
/// tag that is missing or names something else.
pub fn release_tags_intact(
    reg: &dyn Registry,
    seals: &[(String, serde_json::Value)],
) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for (version, seal) in seals {
        release_tag(version)?;
        for entry in seal["images"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let repository = entry["repository"].as_str().context("image repository")?;
            let index = entry["index"].as_str().context("image index")?;
            oci::require_digest(index)?;
            let target = format!("{repository}:{version}");
            match reg.manifest(&target)?.map(|raw| oci::digest_of(&raw)) {
                Some(d) if d == index => {}
                Some(d) => problems.push(format!(
                    "{target} names {d}, but the release sealed {index}"
                )),
                None => problems.push(format!("{target} is missing; the release sealed {index}")),
            }
        }
    }
    Ok(problems)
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
        fn labels(&self, _: &str) -> Result<BTreeMap<String, String>> {
            Ok(BTreeMap::new())
        }
    }

    const REPO: &str = "ghcr.io/prettysmartdev/awman-codex";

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
    fn a_release_tag_that_moved_or_vanished_is_reported() {
        let reg = FakeRegistry::default();
        let sealed = reg.put(REPO, b"sealed");
        let other = reg.put(REPO, b"other");
        let seal = |v: &str| {
            (
                v.to_string(),
                serde_json::json!({"images": [{"repository": REPO, "index": sealed}]}),
            )
        };
        set_tag(&reg, REPO, &sealed, "v1.0.0", false).unwrap();
        // Written behind the release flow's back.
        reg.copy(&format!("{REPO}@{other}"), &format!("{REPO}:v1.1.0"))
            .unwrap();
        let problems =
            release_tags_intact(&reg, &[seal("v1.0.0"), seal("v1.1.0"), seal("v1.2.0")]).unwrap();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains(":v1.1.0 names") && problems[0].contains(&other));
        assert!(problems[1].contains(":v1.2.0 is missing"));
        // A release sealed before images existed lists none and is fine.
        let none = ("v0.9.0".to_string(), serde_json::json!({}));
        assert!(release_tags_intact(&reg, &[none]).unwrap().is_empty());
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
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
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
}
