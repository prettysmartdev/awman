//! The nightly check of image release tags: every `vX.Y.Z` image tag still
//! names the digest that release sealed. The registry does not enforce that,
//! and whoever moves a tag may also remove what would show it, so a missing
//! piece is a failure, never a reason to skip.
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

use super::{oci, publish::Registry};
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
}

#[derive(Debug, Default)]
pub struct Report {
    pub problems: Vec<String>,
    pub notes: Vec<String>,
}

/// Repository and digest of each sealed image, or why that cannot be told.
type Sealed = std::result::Result<Vec<(String, String)>, String>;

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
    let Some(images) = seal["images"].as_array() else {
        return Ok(Vec::new());
    };
    images
        .iter()
        .map(|i| {
            let (Some(repository), Some(index)) = (i["repository"].as_str(), i["index"].as_str())
            else {
                return Err("seal.json has an image without repository or digest".to_string());
            };
            oci::require_digest(index).map_err(|e| format!("{e:#}"))?;
            Ok((repository.to_string(), index.to_string()))
        })
        .collect()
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
    let with_images = |s: &Sealed| s.as_ref().is_ok_and(|images| !images.is_empty());
    let any = sealed_by.values().any(with_images);

    // What the registry holds: version tags by repository.
    let mut all: BTreeSet<String> = repositories.iter().cloned().collect();
    for images in sealed_by.values().flatten() {
        all.extend(images.iter().map(|(r, _)| r.clone()));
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
        let images = match s {
            Ok(images) if images.is_empty() && published => {
                report
                    .problems
                    .push(format!("{version}: its seal lists no images"));
                continue;
            }
            Ok(images) => images,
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
}
