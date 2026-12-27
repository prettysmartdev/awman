//! Clean-up of a package: remove old nightlies and what nothing refers to
//! any more, and never anything a release tag reaches.
//!
//! The plan starts from what must stay. A registry lists the per-platform
//! manifests and the attestations of a tagged image as untagged versions, so
//! "untagged" alone is never a reason to delete.
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Version ids to delete, with the reason.
    pub delete: Vec<(u64, String)>,
    pub kept: usize,
}

/// Decide what to delete. `children` names the manifests an index refers to
/// and must fail when it cannot tell: then nothing is deleted.
pub fn plan(
    versions: &[Version],
    children: &mut dyn FnMut(&str) -> Result<Vec<String>>,
    now: DateTime<Utc>,
    keep_days: u32,
) -> Result<Plan> {
    let cutoff = now - chrono::Duration::days(i64::from(keep_days));
    let by_digest: BTreeMap<&str, &Version> =
        versions.iter().map(|v| (v.digest.as_str(), v)).collect();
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
    // 2. Everything a kept index names. One level is all an image index has;
    //    the loop still runs to a fixed point.
    let mut pending: Vec<String> = keep.iter().cloned().collect();
    while let Some(digest) = pending.pop() {
        for child in children(&digest).with_context(|| format!("manifests of {digest}"))? {
            if keep.insert(child.clone()) {
                pending.push(child);
            }
        }
    }
    // 3. Attestations stored for a kept digest stay with it.
    loop {
        let mut grew = false;
        for v in versions {
            if keep.contains(&v.digest) {
                continue;
            }
            let subjects: Vec<String> = v.tags.iter().filter_map(|t| referrer_subject(t)).collect();
            if subjects.iter().any(|s| keep.contains(s)) {
                keep.insert(v.digest.clone());
                for child in children(&v.digest)? {
                    keep.insert(child);
                }
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut delete = Vec::new();
    for v in versions {
        if keep.contains(&v.digest) {
            continue;
        }
        let reason = why.remove(&v.id).unwrap_or_else(|| {
            format!("nothing refers to it and it is older than {keep_days} days")
        });
        delete.push((v.id, reason));
    }
    // A kept digest that the listing does not hold means the listing is
    // incomplete or the registry is inconsistent: do not guess.
    for digest in &keep {
        anyhow::ensure!(
            by_digest.contains_key(digest.as_str()),
            "{digest} is referenced but not listed; refusing to clean up from an incomplete listing"
        );
    }
    Ok(Plan {
        kept: versions.len() - delete.len(),
        delete,
    })
}

/// Parse the GitHub packages API listing of container versions.
pub fn parse_versions(json: &str) -> Result<Vec<Version>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("package versions")?;
    list.iter()
        .map(|v| {
            Ok(Version {
                id: v["id"].as_u64().context("version id")?,
                digest: v["name"].as_str().context("version name")?.to_string(),
                tags: v["metadata"]["container"]["tags"]
                    .as_array()
                    .context("version tags")?
                    .iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect(),
                created: DateTime::parse_from_rfc3339(
                    v["created_at"].as_str().context("created_at")?,
                )?
                .with_timezone(&Utc),
            })
        })
        .collect()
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
            created: now() - chrono::Duration::days(days_old),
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
            &mut |digest| Ok(graph.get(digest).cloned().unwrap_or_default()),
            now(),
            30,
        )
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
        assert_eq!(
            plan.delete.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![6]
        );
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
        let ids: Vec<u64> = plan.delete.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![3, 4, 5]);
        assert!(plan.delete[0].1.contains("nightly older"));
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
        assert_eq!(
            plan.delete.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![3]
        );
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
}
