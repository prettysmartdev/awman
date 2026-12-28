//! The nightly check of image release tags: every `vX.Y.Z` image tag still
//! names the digest that release sealed. The registry does not enforce that,
//! and whoever moves a tag may also remove what would show it, so a missing
//! piece is a failure, never a reason to skip.
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

use super::{oci, publish::Registry};
use crate::release::evidence::{late_image_file, LateImage};
use crate::release::util::{sha256, valid_version};

/// What Git and GitHub say about one version.
#[derive(Debug, Default, Clone)]
pub struct Release {
    /// A release that is not a draft exists.
    pub published: bool,
    /// The annotated tag object, or `None` when the tag is missing or is not
    /// an annotated one.
    pub tag: Option<String>,
    /// `seal.json` of its state branch.
    pub seal: Option<Vec<u8>>,
    /// `late-image-<name>.json` files of its state branch, by file name.
    pub late: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub problems: Vec<String>,
    pub notes: Vec<String>,
}

/// What a seal says about its images.
#[derive(Debug, Default)]
struct SealedImages {
    /// Repository and digest.
    images: Vec<(String, String)>,
    /// Name and repository of each image the release went out without.
    left_out: Vec<(String, String)>,
}
/// The images of a seal, or why they cannot be told.
type Sealed = std::result::Result<SealedImages, String>;

fn order(version: &str) -> Vec<u64> {
    version
        .trim_start_matches('v')
        .split('.')
        .map(|n| n.parse().unwrap_or(0))
        .collect()
}

fn sealed_line(tag: &str) -> Option<&str> {
    let mut lines = tag
        .lines()
        .filter_map(|l| l.strip_prefix("awman-release-seal: sha256:"));
    let line = lines.next()?;
    (lines.next().is_none() && crate::release::util::is_sha256(line)).then_some(line)
}

fn sealed(version: &str, r: &Release) -> Sealed {
    let tag = r.tag.as_deref().ok_or("it has no annotated Git tag")?;
    let line = sealed_line(tag).ok_or("its Git tag names no seal")?;
    let raw = r
        .seal
        .as_deref()
        .ok_or("its state branch or seal.json is missing")?;
    if sha256(raw) != line {
        return Err("seal.json does not match its Git tag".into());
    }
    let seal: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("seal.json: {e}"))?;
    if seal["version"] != *version {
        return Err("seal.json is for another version".into());
    }
    let list = |key: &str| seal[key].as_array().cloned().unwrap_or_default();
    let mut out = SealedImages::default();
    for i in list("images") {
        let (Some(repository), Some(index)) = (i["repository"].as_str(), i["index"].as_str())
        else {
            return Err("seal.json has an image without repository or digest".into());
        };
        oci::require_digest(index).map_err(|e| format!("{e:#}"))?;
        out.images.push((repository.into(), index.into()));
    }
    for i in list("images_left_out") {
        let (Some(name), Some(repository)) = (i["name"].as_str(), i["repository"].as_str()) else {
            return Err("seal.json has a left-out image without name or repository".into());
        };
        out.left_out.push((name.into(), repository.into()));
    }
    Ok(out)
}

/// The digest a late image file gives for one left-out image of `version`.
fn late_index(
    version: &str,
    name: &str,
    repository: &str,
    raw: &[u8],
) -> std::result::Result<String, String> {
    let late: LateImage = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    if late.schema != 1
        || late.name != name
        || late.repository != repository
        || late.version != version
    {
        return Err("it is for another image or release".into());
    }
    oci::require_digest(&late.index).map_err(|e| format!("{e:#}"))?;
    Ok(late.index)
}

/// A left-out image may have no tag. When it followed later, its tag and the
/// file on the state branch belong together.
fn left_out_image(
    reg: &dyn Registry,
    version: &str,
    (name, repository): &(String, String),
    late: Option<&Vec<u8>>,
    report: &mut Report,
) -> Result<()> {
    let target = format!("{repository}:{version}");
    let tag = reg.manifest(&target)?.map(|raw| oci::digest_of(&raw));
    let index = match late.map(|raw| late_index(version, name, repository, raw)) {
        None => None,
        Some(Ok(index)) => Some(index),
        Some(Err(why)) => {
            let file = late_image_file(name);
            report.problems.push(format!("{version}: {file}: {why}"));
            return Ok(());
        }
    };
    match (tag, index) {
        (None, None) => report.notes.push(format!(
            "{target} does not exist: the release left this image out"
        )),
        (Some(tag), Some(index)) if tag == index => {}
        (Some(tag), Some(index)) => report.problems.push(format!(
            "{target} names {tag}, but its late image is recorded as {index}"
        )),
        (Some(tag), None) => report.problems.push(format!(
            "{target} names {tag}, but the release left it out and no late image is recorded"
        )),
        (None, Some(index)) => report.problems.push(format!(
            "{target} is missing; its late image is recorded as {index} (run `make release-image` again)"
        )),
    }
    Ok(())
}

/// `repositories` are today's image packages. Images exist from the first
/// version on whose seal lists some, or that has an image tag; every published
/// release from there on must be complete.
pub fn release_tags(
    reg: &dyn Registry,
    repositories: &[String],
    releases: &BTreeMap<String, Release>,
) -> Result<Report> {
    let mut report = Report::default();
    let mut sealed_by: BTreeMap<&str, Sealed> = BTreeMap::new();
    for (version, r) in releases.iter().filter(|(v, _)| valid_version(v)) {
        sealed_by.insert(version, sealed(version, r));
    }
    let with_images = |s: &Sealed| s.as_ref().is_ok_and(|s| !s.images.is_empty());
    let any = sealed_by.values().any(with_images);

    // What the registry holds: version tags by repository.
    let mut all: BTreeSet<String> = repositories.iter().cloned().collect();
    for s in sealed_by.values().flatten() {
        all.extend(s.images.iter().map(|(r, _)| r.clone()));
        all.extend(s.left_out.iter().map(|(_, r)| r.clone()));
    }
    let mut tagged: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for repository in &all {
        match reg.tags(repository) {
            Ok(tags) => {
                for t in tags.into_iter().filter(|t| valid_version(t)) {
                    tagged.entry(t).or_default().push(repository.clone());
                }
            }
            // A package that no workflow has created yet reads as refused.
            Err(e) if !any => report.notes.push(format!("{repository}: {e:#}")),
            Err(e) => return Err(e).context("image tags"),
        }
    }

    let first = sealed_by
        .iter()
        .filter(|(_, s)| with_images(s))
        .map(|(v, _)| (*v).to_string())
        .chain(tagged.keys().cloned())
        .min_by_key(|v| order(v));
    let Some(first) = first else {
        report
            .notes
            .push("no release has images yet; nothing to compare".into());
        return Ok(report);
    };
    report
        .notes
        .push(format!("releases with images start at {first}"));

    for (version, s) in &sealed_by {
        let published = releases[*version].published;
        if order(version) < order(&first) {
            continue;
        }
        let SealedImages { images, left_out } = match s {
            Ok(s) if s.images.is_empty() && published => {
                report
                    .problems
                    .push(format!("{version}: its seal lists no images"));
                continue;
            }
            Ok(s) => s,
            // An attempt that was never published and never tagged an image
            // owes nothing.
            Err(why) => {
                if published || tagged.contains_key(*version) {
                    report.problems.push(format!("{version}: {why}"));
                }
                continue;
            }
        };
        let mut named = BTreeSet::new();
        for (repository, index) in images {
            named.insert(repository.as_str());
            let target = format!("{repository}:{version}");
            match reg.manifest(&target)?.map(|raw| oci::digest_of(&raw)) {
                Some(d) if d == *index => {}
                Some(d) => report.problems.push(format!(
                    "{target} names {d}, but the release sealed {index}"
                )),
                None if published => report
                    .problems
                    .push(format!("{target} is missing; the release sealed {index}")),
                None => {}
            }
        }
        let late = &releases[*version].late;
        for image in left_out {
            named.insert(image.1.as_str());
            let file = late.get(&late_image_file(&image.0));
            left_out_image(reg, version, image, file, &mut report)?;
        }
        for file in late.keys() {
            if !left_out.iter().any(|(n, _)| &late_image_file(n) == file) {
                report.problems.push(format!(
                    "{version}: {file} is for an image that the release did not leave out"
                ));
            }
        }
        for repository in tagged.get(*version).into_iter().flatten() {
            if !named.contains(repository.as_str()) {
                report.problems.push(format!(
                    "{repository}:{version} is not in that release's seal"
                ));
            }
        }
        if !published && tagged.contains_key(*version) {
            // Images are tagged shortly before their release is published.
            report.notes.push(format!(
                "{version}: image tags exist and match its seal, but no release is published"
            ));
        }
    }
    for (version, repositories) in &tagged {
        if !sealed_by.contains_key(version.as_str()) {
            for repository in repositories {
                report.problems.push(format!(
                    "{repository}:{version} has no release and no Git tag"
                ));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::super::publish::tests::{FakeRegistry, REPO};
    use super::*;
    use serde_json::json;

    fn release(version: &str, index: Option<&str>) -> Release {
        let images: Vec<_> = index
            .iter()
            .map(|i| json!({"repository": REPO, "index": i}))
            .collect();
        let seal = serde_json::to_vec(&json!({"version": version, "images": images})).unwrap();
        Release {
            published: true,
            tag: Some(format!(
                "object x\ntype commit\n\nawman {version}\n\nawman-release-seal: sha256:{}\n",
                sha256(&seal)
            )),
            seal: Some(seal),
            ..Release::default()
        }
    }
    fn run(reg: &FakeRegistry, releases: &[(&str, Release)]) -> Report {
        let releases = releases
            .iter()
            .map(|(v, r)| (v.to_string(), r.clone()))
            .collect();
        release_tags(reg, &[REPO.to_string()], &releases).unwrap()
    }

    #[test]
    fn no_release_with_images_passes_and_says_so() {
        let reg = FakeRegistry::default();
        let bare = Release {
            published: true,
            ..Release::default()
        };
        let r = run(
            &reg,
            &[("v0.14.0", bare), ("v0.15.0", release("v0.15.0", None))],
        );
        assert!(r.problems.is_empty(), "{r:?}");
        assert!(r.notes[0].contains("no release has images"));
    }

    #[test]
    fn a_moved_missing_or_foreign_tag_is_a_problem() {
        let reg = FakeRegistry::default();
        let good = reg.put(REPO, b"good");
        let other = reg.put(REPO, b"other");
        let tag = |v: &str, d: &str| reg.copy(&format!("{REPO}@{d}"), &format!("{REPO}:{v}"));
        tag("v1.0.0", &good).unwrap();
        tag("v1.1.0", &other).unwrap();
        tag("v7.0.0", &other).unwrap();
        let r = run(
            &reg,
            &[
                // Before images existed: owes nothing.
                (
                    "v0.9.0",
                    Release {
                        published: true,
                        ..Release::default()
                    },
                ),
                ("v1.0.0", release("v1.0.0", Some(&good))),
                ("v1.1.0", release("v1.1.0", Some(&good))),
                ("v1.10.0", release("v1.10.0", Some(&good))),
            ],
        );
        let text = r.problems.join("\n");
        assert_eq!(r.problems.len(), 3, "{text}");
        assert!(text.contains(":v1.1.0 names"));
        assert!(text.contains(":v1.10.0 is missing"));
        assert!(text.contains(":v7.0.0 has no release"));
    }

    #[test]
    fn any_missing_evidence_of_a_release_with_images_is_a_problem() {
        let reg = FakeRegistry::default();
        let good = reg.put(REPO, b"good");
        for v in ["v1.0.0", "v1.1.0"] {
            reg.copy(&format!("{REPO}@{good}"), &format!("{REPO}:{v}"))
                .unwrap();
        }
        let whole = release("v1.1.0", Some(&good));
        let broken = [
            (
                Release {
                    tag: None,
                    ..whole.clone()
                },
                "no annotated Git tag",
            ),
            (
                Release {
                    seal: None,
                    ..whole.clone()
                },
                "seal.json is missing",
            ),
            (
                Release {
                    tag: Some("awman v1.1.0\n".into()),
                    ..whole.clone()
                },
                "names no seal",
            ),
            (
                Release {
                    seal: Some(b"{}".to_vec()),
                    ..whole.clone()
                },
                "does not match",
            ),
        ];
        for (r, why) in broken {
            // Also when the first release with images is the damaged one: its
            // image tag still shows that it had images.
            for releases in [
                vec![
                    ("v1.0.0", release("v1.0.0", Some(&good))),
                    ("v1.1.0", r.clone()),
                ],
                vec![("v1.1.0", r.clone())],
            ] {
                let got = run(&reg, &releases).problems.join("\n");
                assert!(got.contains("v1.1.0: ") && got.contains(why), "{got}");
            }
        }
    }

    #[test]
    fn a_release_that_is_being_published_is_only_noted() {
        let reg = FakeRegistry::default();
        let good = reg.put(REPO, b"good");
        reg.copy(&format!("{REPO}@{good}"), &format!("{REPO}:v1.0.0"))
            .unwrap();
        let mut pending = release("v1.0.0", Some(&good));
        pending.published = false;
        let r = run(&reg, &[("v1.0.0", pending)]);
        assert!(r.problems.is_empty(), "{r:?}");
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("no release is published")));
    }

    /// A release that went out without the codex image.
    fn left_out(version: &str, late: Option<&str>) -> Release {
        const NAME: &str = "awman-codex";
        let seal = serde_json::to_vec(&json!({"version": version,
            "images": [{"repository": BASE, "index": oci::digest_of(b"base")}],
            "images_left_out": [{"name": NAME, "repository": REPO}]}))
        .unwrap();
        let late = late.map(|index| {
            let file = json!({"schema": 1, "name": NAME, "repository": REPO, "version": version,
                "commit": "2".repeat(40), "index": index, "platforms": {}, "agent": "codex",
                "agent_version": "1.2.3", "run_id": 7});
            (late_image_file(NAME), file.to_string().into_bytes())
        });
        Release {
            tag: Some(format!("awman-release-seal: sha256:{}\n", sha256(&seal))),
            seal: Some(seal),
            late: late.into_iter().collect(),
            ..release(version, None)
        }
    }
    const BASE: &str = "ghcr.io/prettysmartdev/awman-base";

    #[test]
    fn only_a_left_out_image_may_lack_its_tag_and_a_late_one_is_compared() {
        let reg = FakeRegistry::default();
        let base = reg.put(BASE, b"base");
        let (late, other) = (reg.put(REPO, b"late"), reg.put(REPO, b"other"));
        let v = "v1.0.0";
        reg.copy(&format!("{BASE}@{base}"), &format!("{BASE}:{v}"))
            .unwrap();
        let problems = |r: &Release| run(&reg, &[(v, r.clone())]).problems.join("\n");
        // Not there yet: allowed, and said.
        let r = run(&reg, &[(v, left_out(v, None))]);
        assert!(r.problems.is_empty(), "{r:?}");
        assert!(r.notes.iter().any(|n| n.contains("left this image out")));
        // Recorded, but its tag is gone.
        assert!(problems(&left_out(v, Some(&late))).contains("is missing"));

        reg.copy(&format!("{REPO}@{late}"), &format!("{REPO}:{v}"))
            .unwrap();
        assert_eq!(problems(&left_out(v, Some(&late))), "");
        assert!(problems(&left_out(v, Some(&other))).contains("is recorded as"));
        assert!(problems(&left_out(v, None)).contains("no late image is recorded"));
        // A file for another version, and one for a name that is not left out.
        let mut wrong = left_out(v, Some(&late));
        wrong.late = left_out("v1.0.1", Some(&late)).late;
        assert!(problems(&wrong).contains("another image or release"));
        let mut extra = left_out(v, Some(&late));
        extra
            .late
            .insert("late-image-awman-base.json".into(), b"{}".to_vec());
        assert!(problems(&extra).contains("did not leave out"));
        // A sealed image is still never missing.
        reg.refs.borrow_mut().remove(&format!("{BASE}:{v}"));
        assert!(problems(&left_out(v, Some(&late))).contains("awman-base:v1.0.0 is missing"));
    }
}
