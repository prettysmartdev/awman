//! Clean-up of a package: remove old nightlies and what nothing refers to
//! any more, and never anything a release tag reaches.
//!
//! The plan starts from what must stay, and nothing is deleted unless the
//! listing is proven complete (`require_complete`): a release index that is
//! missing from the listing would make its platform manifests look unused.
//!
//! About GHCR. Known from GitHub's documentation: the versions API lists every
//! manifest of a package, also the untagged ones; it deletes one version at a
//! time; it refuses a public version with more than 5000 downloads. Assumed,
//! because no test here can reach GHCR: that attestations are stored under
//! `sha256-<hex>` tags (GHCR offers no referrers API today) and that these
//! tags appear both in the versions API and in the registry's tag list. If
//! that is wrong or changes, the clean-up refuses to run, or finds the
//! attestation by its `subject` field; it does not delete it.
use anyhow::{ensure, Context, Result};
use awman_time::{DateTime, NaiveDate, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub id: u64,
    /// The manifest digest, `sha256:…`.
    pub digest: String,
    pub tags: Vec<String>,
    pub created: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Tag {
    Release,
    Nightly,
    Dated(NaiveDate),
    /// `sha256-<hex>…`: an attestation or signature stored for that digest.
    Referrer,
    Unknown,
}

fn classify(tag: &str) -> Tag {
    if crate::release::util::valid_version(tag) {
        return Tag::Release;
    }
    if tag == "nightly" {
        return Tag::Nightly;
    }
    if let Some(date) = tag.strip_prefix("nightly-") {
        return NaiveDate::parse_from_str(date, "%Y%m%d").map_or(Tag::Unknown, Tag::Dated);
    }
    if referrer_subject(tag).is_some() {
        return Tag::Referrer;
    }
    Tag::Unknown
}

/// The digest a `sha256-<hex>[.suffix]` tag belongs to.
fn referrer_subject(tag: &str) -> Option<String> {
    let hex = tag.strip_prefix("sha256-")?;
    let hex = hex.split('.').next()?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("sha256:{hex}"))
}

/// What a stored manifest refers to.
#[derive(Debug, Clone, Default)]
pub struct Links {
    /// The manifests an index names.
    pub children: Vec<String>,
    /// The digest this manifest is attached to.
    pub subject: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Candidate {
    pub id: u64,
    pub digest: String,
    pub tags: Vec<String>,
    pub reason: String,
    /// Candidates that name this one. It is deleted only after they are gone,
    /// so no index is ever left with a missing part.
    pub after: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// In the order to delete: what refers comes before what it refers to.
    pub delete: Vec<Candidate>,
    pub kept: usize,
}

/// The listing is paged, and a deletion or a push in between shifts the pages.
/// It counts as complete when two full listings are the same and every tag
/// that the registry itself names is in them.
pub fn require_complete(
    first: &[Version],
    second: &[Version],
    registry_tags: &[String],
) -> Result<()> {
    let by_id = |list: &[Version]| -> Result<BTreeMap<u64, Version>> {
        let map: BTreeMap<u64, Version> = list.iter().map(|v| (v.id, v.clone())).collect();
        ensure!(map.len() == list.len(), "a version is listed twice");
        Ok(map)
    };
    ensure!(
        by_id(first)? == by_id(second)?,
        "the package changed while it was listed; nothing is deleted"
    );
    let listed: BTreeSet<&str> = first
        .iter()
        .flat_map(|v| v.tags.iter().map(String::as_str))
        .collect();
    for tag in registry_tags {
        ensure!(
            listed.contains(tag.as_str()),
            "the registry has the tag {tag}, but the listing does not; nothing is deleted"
        );
    }
    Ok(())
}

/// Decide what to delete. `links` reads one manifest: `None` when the registry
/// does not have it, and an error when it cannot tell, which ends the
/// clean-up before anything is deleted.
pub fn plan(
    versions: &[Version],
    links: &mut dyn FnMut(&str) -> Result<Option<Links>>,
    now: DateTime<Utc>,
    keep_days: u32,
) -> Result<Plan> {
    let cutoff = now - awman_time::Duration::days(i64::from(keep_days));
    let listed: BTreeSet<&str> = versions.iter().map(|v| v.digest.as_str()).collect();
    let mut keep: BTreeSet<String> = BTreeSet::new();
    let mut why: BTreeMap<u64, String> = BTreeMap::new();

    // 1. Roots: a release tag, the moving nightly, a recent dated nightly,
    //    any tag this code does not understand, and anything recent (a
    //    release in flight holds untagged digests until it is confirmed).
    for v in versions {
        let tags: Vec<Tag> = v.tags.iter().map(|t| classify(t)).collect();
        let root = tags.iter().any(|t| match t {
            Tag::Release | Tag::Nightly | Tag::Unknown => true,
            Tag::Dated(date) => *date >= cutoff.date_naive(),
            Tag::Referrer => false,
        });
        if root || v.created >= cutoff {
            keep.insert(v.digest.clone());
        } else if tags.iter().any(|t| matches!(t, Tag::Dated(_))) {
            why.insert(v.id, format!("nightly older than {keep_days} days"));
        }
    }
    // 2. Read the rest. One that the registry does not have cannot be judged,
    //    so it stays.
    let mut others: BTreeMap<&str, Links> = BTreeMap::new();
    for v in versions.iter().filter(|v| !keep.contains(&v.digest)) {
        if let Some(l) = links(&v.digest).with_context(|| format!("manifest {}", v.digest))? {
            others.insert(&v.digest, l);
        }
    }
    let unreadable: Vec<String> = versions
        .iter()
        .filter(|v| !keep.contains(&v.digest) && !others.contains_key(v.digest.as_str()))
        .map(|v| v.digest.clone())
        .collect();
    // 3. Everything a kept manifest names, and every attestation (by its tag or
    //    its `subject`) of a kept manifest, until nothing is added.
    let mut pending: Vec<String> = keep.iter().cloned().collect();
    loop {
        while let Some(digest) = pending.pop() {
            let children = match others.get(digest.as_str()) {
                Some(l) => l.children.clone(),
                None => {
                    links(&digest)
                        .and_then(|l| l.context("it cannot be read"))
                        .with_context(|| format!("{digest} must stay"))?
                        .children
                }
            };
            for child in children {
                // A kept digest that the listing lacks means that the listing
                // is incomplete or the registry inconsistent: do not guess.
                ensure!(
                    listed.contains(child.as_str()),
                    "{child} is referenced but not listed; refusing to clean up from an incomplete listing"
                );
                if keep.insert(child.clone()) {
                    pending.push(child);
                }
            }
        }
        for v in versions.iter().filter(|v| !keep.contains(&v.digest)) {
            let attached = v
                .tags
                .iter()
                .filter_map(|t| referrer_subject(t))
                .chain(
                    others
                        .get(v.digest.as_str())
                        .and_then(|l| l.subject.clone()),
                )
                .any(|s| keep.contains(&s));
            if attached {
                pending.push(v.digest.clone());
            }
        }
        if pending.is_empty() {
            break;
        }
        keep.extend(pending.iter().cloned());
    }
    keep.extend(unreadable);

    let mut left: Vec<Candidate> = Vec::new();
    for v in versions.iter().filter(|v| !keep.contains(&v.digest)) {
        let after = others
            .iter()
            .filter(|(parent, l)| !keep.contains(**parent) && l.children.contains(&v.digest))
            .map(|(parent, _)| (*parent).to_string())
            // An attestation goes after the image it speaks about.
            .chain(
                v.tags
                    .iter()
                    .filter_map(|t| referrer_subject(t))
                    .chain(
                        others
                            .get(v.digest.as_str())
                            .and_then(|l| l.subject.clone()),
                    )
                    .filter(|s| listed.contains(s.as_str())),
            )
            .collect();
        left.push(Candidate {
            id: v.id,
            digest: v.digest.clone(),
            tags: v.tags.clone(),
            reason: why.remove(&v.id).unwrap_or_else(|| {
                format!("nothing refers to it and it is older than {keep_days} days")
            }),
            after,
        });
    }
    let mut delete: Vec<Candidate> = Vec::new();
    while !left.is_empty() {
        let waiting: BTreeSet<String> = left.iter().map(|c| c.digest.clone()).collect();
        let (ready, rest): (Vec<_>, Vec<_>) = left
            .into_iter()
            .partition(|c| c.after.iter().all(|a| !waiting.contains(a)));
        ensure!(
            !ready.is_empty(),
            "the manifests refer to each other in a circle"
        );
        delete.extend(ready);
        left = rest;
    }
    Ok(Plan {
        kept: versions.len() - delete.len(),
        delete,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub deleted: usize,
    /// Versions that stay for now, each with the reason.
    pub stayed: Vec<String>,
    /// Whether something other than GitHub's download limit went wrong.
    pub failed: bool,
}

/// GitHub never deletes a public version with more than 5000 downloads. That
/// is final and nobody's mistake, so it does not turn the run red.
fn too_popular(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("5,000 downloads") || e.contains("5000 downloads")
}

/// Carry out a plan. `current` reads a version again right before its turn; one
/// that got another tag since the listing stays. After a refusal everything
/// that the refused version names stays too.
pub fn execute(
    plan: &Plan,
    current: &mut dyn FnMut(u64) -> Result<Vec<String>>,
    delete: &mut dyn FnMut(u64) -> Result<()>,
) -> Outcome {
    let mut out = Outcome::default();
    let mut stayed: BTreeSet<&str> = BTreeSet::new();
    for c in &plan.delete {
        let result = if let Some(a) = c.after.iter().find(|a| stayed.contains(a.as_str())) {
            Err((format!("{a}, which refers to it, stayed"), false))
        } else {
            match current(c.id) {
                Err(e) => Err((format!("{e:#}"), true)),
                Ok(tags) if tags != c.tags => Err(("its tags changed meanwhile".into(), false)),
                Ok(_) => delete(c.id).map_err(|e| {
                    let text = format!("{e:#}");
                    let failed = !too_popular(&text);
                    (text, failed)
                }),
            }
        };
        match result {
            Ok(()) => out.deleted += 1,
            Err((why, failed)) => {
                stayed.insert(&c.digest);
                out.failed |= failed;
                out.stayed.push(format!("{} {}: {why}", c.id, c.digest));
            }
        }
    }
    out
}

/// Parse the GitHub packages API listing of container versions.
pub fn parse_versions(json: &str) -> Result<Vec<Version>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("package versions")?;
    list.iter().map(version).collect()
}

/// One container version as the packages API describes it.
pub fn version(v: &serde_json::Value) -> Result<Version> {
    let mut tags = v["metadata"]["container"]["tags"]
        .as_array()
        .context("version tags")?
        .iter()
        .map(|t| Ok(t.as_str().context("tag name")?.to_string()))
        .collect::<Result<Vec<_>>>()?;
    tags.sort();
    Ok(Version {
        id: v["id"].as_u64().context("version id")?,
        digest: v["name"].as_str().context("version name")?.to_string(),
        tags,
        created: DateTime::parse_from_rfc3339(v["created_at"].as_str().context("created_at")?)?
            .with_timezone(&Utc),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(n: &str) -> String {
        format!("sha256:{}", crate::release::util::sha256(n.as_bytes()))
    }
    fn v(id: u64, name: &str, tags: &[&str], days_old: i64) -> Version {
        Version {
            id,
            digest: d(name),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            created: now() - awman_time::Duration::days(days_old),
        }
    }
    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-27T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
    fn referrer(name: &str) -> String {
        d(name).replace("sha256:", "sha256-")
    }
    fn run(versions: &[Version], graph: &[(&str, &[&str])]) -> Result<Plan> {
        let graph: BTreeMap<String, Vec<String>> = graph
            .iter()
            .map(|(k, c)| (d(k), c.iter().map(|x| d(x)).collect()))
            .collect();
        plan(
            versions,
            &mut |digest| {
                Ok(Some(Links {
                    children: graph.get(digest).cloned().unwrap_or_default(),
                    subject: None,
                }))
            },
            now(),
            30,
        )
    }

    fn ids(plan: &Plan) -> Vec<u64> {
        plan.delete.iter().map(|c| c.id).collect()
    }

    #[test]
    fn a_release_keeps_its_platforms_and_attestations_however_old() {
        let att = referrer("rel-index");
        let versions = vec![
            v(1, "rel-index", &["v0.16.0"], 400),
            v(2, "rel-amd64", &[], 400),
            v(3, "rel-arm64", &[], 400),
            v(4, "rel-att", &[&att], 400),
            v(5, "rel-att-blobs", &[], 400),
            v(6, "orphan", &[], 400),
        ];
        let plan = run(
            &versions,
            &[
                ("rel-index", &["rel-amd64", "rel-arm64"]),
                ("rel-att", &["rel-att-blobs"]),
            ],
        )
        .unwrap();
        assert_eq!(ids(&plan), vec![6]);
    }

    #[test]
    fn old_dated_nightlies_go_and_the_moving_nightly_stays() {
        let versions = vec![
            v(1, "n-new", &["nightly", "nightly-20261226"], 1),
            v(2, "n-new-amd64", &[], 1),
            v(3, "n-old", &["nightly-20261001"], 87),
            v(4, "n-old-amd64", &[], 87),
            v(5, "n-shared", &["nightly-20261002"], 86),
            // Still what `nightly` points at, although its date tag is old.
            v(6, "n-stuck", &["nightly-20260901"], 117),
        ];
        let mut versions = versions;
        versions[5].tags.push("nightly".into());
        versions[0].tags.retain(|t| t != "nightly");
        let plan = run(
            &versions,
            &[
                ("n-new", &["n-new-amd64"]),
                ("n-old", &["n-old-amd64"]),
                ("n-shared", &["n-new-amd64"]),
            ],
        )
        .unwrap();
        // The two indexes first, then the platform manifest of one of them.
        assert_eq!(ids(&plan), vec![3, 5, 4]);
        assert!(plan.delete[0].reason.contains("nightly older"));
    }

    #[test]
    fn a_platform_shared_with_a_release_survives_its_nightly() {
        let versions = vec![
            v(1, "rel", &["v0.16.0"], 90),
            v(2, "shared-amd64", &[], 90),
            v(3, "old-nightly", &["nightly-20260901"], 117),
        ];
        let plan = run(
            &versions,
            &[
                ("rel", &["shared-amd64"]),
                ("old-nightly", &["shared-amd64"]),
            ],
        )
        .unwrap();
        assert_eq!(ids(&plan), vec![3]);
    }

    #[test]
    fn recent_untagged_digests_of_a_release_in_flight_stay() {
        let versions = vec![
            v(1, "sealed-not-tagged", &[], 13),
            v(2, "its-amd64", &[], 13),
        ];
        assert!(run(&versions, &[("sealed-not-tagged", &["its-amd64"])])
            .unwrap()
            .delete
            .is_empty());
    }

    #[test]
    fn an_unknown_tag_is_kept_and_a_failed_lookup_deletes_nothing() {
        let versions = vec![
            v(1, "odd", &["latest"], 400),
            v(2, "rel", &["v1.0.0"], 400),
            v(3, "orphan", &[], 400),
        ];
        assert_eq!(run(&versions, &[]).unwrap().delete.len(), 1);
        let err = plan(
            &versions,
            &mut |_| anyhow::bail!("registry unavailable"),
            now(),
            30,
        );
        assert!(err.is_err());
        // A release that names a manifest the listing lacks: refuse.
        assert!(run(&versions, &[("rel", &["not-listed"])]).is_err());
    }

    #[test]
    fn the_listing_parses() {
        let json = r#"[{"id":7,"name":"sha256:ab","created_at":"2026-12-01T00:00:00Z","metadata":{"container":{"tags":["nightly"]}}}]"#;
        let versions = parse_versions(json).unwrap();
        assert_eq!(
            (versions[0].id, versions[0].tags[0].as_str()),
            (7, "nightly")
        );
    }

    #[test]
    fn nothing_is_deleted_from_a_listing_that_may_be_incomplete() {
        let index = v(1, "rel", &["v0.16.0"], 90);
        let amd64 = v(2, "rel-amd64", &[], 90);
        let full = vec![index.clone(), amd64.clone()];
        let tags = vec!["v0.16.0".to_string()];
        require_complete(&full, &full, &tags).unwrap();
        // The order of a page does not matter, its content does.
        require_complete(&full, &[amd64.clone(), index.clone()], &tags).unwrap();
        // A shifted page dropped the release index both times: without this
        // check its platform manifest would look unused and be deleted.
        let short = vec![amd64.clone()];
        assert_eq!(ids(&run(&short, &[]).unwrap()), vec![2]);
        let err = require_complete(&short, &short, &tags).unwrap_err();
        assert!(format!("{err:#}").contains("v0.16.0"));
        assert!(require_complete(&full, &short, &[]).is_err());
        assert!(require_complete(&[index.clone(), index.clone()], &full, &[]).is_err());
        let mut retagged = full.clone();
        retagged[1].tags.push("nightly".into());
        assert!(require_complete(&full, &retagged, &tags).is_err());
    }

    #[test]
    fn an_untagged_attestation_is_kept_by_its_subject() {
        let versions = vec![
            v(1, "rel", &["v0.16.0"], 90),
            v(2, "rel-att", &[], 90),
            v(3, "gone-att", &[], 90),
            v(4, "att-of-att", &[], 90),
        ];
        let subjects = [
            ("rel-att", "rel"),
            ("gone-att", "gone"),
            ("att-of-att", "rel-att"),
        ];
        let plan = plan(
            &versions,
            &mut |digest| {
                Ok(Some(Links {
                    children: Vec::new(),
                    subject: subjects
                        .iter()
                        .find(|(a, _)| d(a) == digest)
                        .map(|(_, s)| d(s)),
                }))
            },
            now(),
            30,
        )
        .unwrap();
        assert_eq!(ids(&plan), vec![3]);
    }

    #[test]
    fn a_version_the_registry_does_not_have_stays() {
        let versions = vec![v(1, "ghost", &[], 90), v(2, "orphan", &[], 90)];
        let plan = plan(
            &versions,
            &mut |digest| Ok((digest != d("ghost")).then(Links::default)),
            now(),
            30,
        )
        .unwrap();
        assert_eq!(ids(&plan), vec![2]);
    }

    #[test]
    fn a_refused_deletion_keeps_everything_below_it() {
        let att = referrer("popular");
        let versions = vec![
            // Listed children first: the plan must not follow that order.
            v(1, "popular-amd64", &[], 90),
            v(2, "popular-att", &[&att], 90),
            v(3, "popular", &["nightly-20260901"], 90),
            v(4, "old", &["nightly-20260902"], 90),
            v(5, "old-amd64", &[], 90),
            v(6, "retagged", &[], 90),
        ];
        let plan = run(
            &versions,
            &[("popular", &["popular-amd64"]), ("old", &["old-amd64"])],
        )
        .unwrap();
        let mut deleted = Vec::new();
        let mut current = |id: u64| {
            let mut tags = versions[id as usize - 1].tags.clone();
            if id == 6 {
                tags.push("v9.0.0".into());
            }
            Ok(tags)
        };
        let out = execute(&plan, &mut current, &mut |id| {
            anyhow::ensure!(
                id != 3,
                "Publicly visible package versions with more than 5,000 downloads cannot be deleted."
            );
            deleted.push(id);
            Ok(())
        });
        assert_eq!(deleted, vec![4, 5]);
        assert_eq!((out.deleted, out.stayed.len(), out.failed), (2, 4, false));
        assert!(out.stayed.iter().any(|s| s.contains("5,000 downloads")));
        // Any other refusal is a failure of the run.
        let out = execute(&plan, &mut current, &mut |_| anyhow::bail!("HTTP 403"));
        assert!(out.failed && out.deleted == 0);
    }
}
