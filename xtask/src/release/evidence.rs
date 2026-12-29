//! Release-owned documents (design 3.9, 7.4, 7.13): the remote claim, the
//! byte manifest (`SHA256SUMS`), the prepublication evidence
//! (`release-evidence.json`), the immutable seal and the postpublication
//! receipt. All are deterministic for the same inputs so a retry after a
//! lost response regenerates identical bytes.

use super::journal::{ImageRecord, Journal, LeftOutImage, SealedAsset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Owner {
    pub id: String,
    pub host: String,
    pub pid: u32,
}

/// `claim.json` on `awman-release-state/<key>`: inert metadata only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClaimDoc {
    pub schema: u32,
    pub repository_id: u64,
    pub version: String,
    pub mode: String,
    pub commit: String,
    pub tree: String,
    pub base_main: String,
    pub plan_sha256: String,
    pub policy_sha256: String,
    pub generation: u32,
    pub operation: String,
    pub nonce: String,
    pub push_ref: String,
    pub owner: Owner,
    #[serde(default)]
    pub(crate) linux_host: Option<String>,
    #[serde(default)]
    pub previous_owners: Vec<Owner>,
    #[serde(default)]
    pub ci_run: Option<u64>,
    #[serde(default)]
    pub build_runs: BTreeMap<String, u64>,
    #[serde(default)]
    pub draft_id: Option<u64>,
    #[serde(default)]
    pub seal_sha256: Option<String>,
    /// When the attempt was admitted: the timing identity survives a lost
    /// journal (design 7.12).
    #[serde(default)]
    pub started: Option<awman_time::DateTime<awman_time::Utc>>,
    #[serde(default)]
    pub decided_at: Option<awman_time::DateTime<awman_time::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at_raw: Option<String>,
    /// The one `images.yml` run of this attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images_run: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images_left_out: Vec<LeftOutImage>,
}

pub fn host_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

impl ClaimDoc {
    pub fn from_journal(j: &Journal, previous: Vec<Owner>) -> ClaimDoc {
        let mut doc = Self::identity(j);
        doc.owner.host = host_name();
        doc.owner.pid = std::process::id();
        doc.previous_owners = previous;
        doc
    }

    pub(super) fn identity(j: &Journal) -> ClaimDoc {
        ClaimDoc {
            schema: j.schema,
            linux_host: j.linux_host.clone(),
            repository_id: j.repository_id,
            version: j.version.clone(),
            mode: j.mode().into(),
            commit: j.commit.clone(),
            tree: j.tree.clone(),
            base_main: j.base_main.clone(),
            plan_sha256: j.plan_sha256.clone(),
            policy_sha256: j.policy_sha256.clone(),
            generation: j.generation,
            operation: j.operation.clone(),
            nonce: j.nonce.clone(),
            push_ref: j.push_ref.clone(),
            owner: Owner {
                id: j.owner.clone(),
                host: String::new(),
                pid: 0,
            },
            previous_owners: vec![],
            ci_run: j.ci.dispatch.run_id,
            build_runs: j
                .builds
                .iter()
                .filter_map(|(a, b)| b.dispatch.run_id.map(|r| (a.clone(), r)))
                .collect(),
            draft_id: j.release.draft_id,
            seal_sha256: j.release.seal_sha256.clone(),
            started: Some(j.started),
            decided_at: j.decided_at,
            decided_at_raw: j.decided_at_raw.clone(),
            images_run: j.images_run.as_ref().and_then(|r| r.dispatch.run_id),
            images_left_out: j.images_left_out.clone(),
        }
    }
}

/// `SHA256SUMS`: `<sha256>  <name>` per binary asset, sorted by name.
pub fn sha256sums(assets: &BTreeMap<String, String>) -> String {
    assets
        .iter()
        .map(|(name, sha)| format!("{sha}  {name}\n"))
        .collect()
}

pub fn parse_sha256sums(text: &str) -> Option<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (sha, name) = line.split_once("  ")?;
        if !super::util::is_sha256(sha) || out.insert(name.to_string(), sha.to_string()).is_some() {
            return None;
        }
    }
    Some(out)
}

/// `release-evidence.json` (schema 2). Only executed, verified obligations
/// appear; every required gate id is listed with an explicit outcome.
pub fn release_evidence(j: &Journal) -> serde_json::Value {
    let assets: Vec<_> = j
        .builds
        .iter()
        .map(|(name, b)| {
            serde_json::json!({
                "name": name,
                "sha256": b.sha256,
                "size": b.size,
                "build": {"run_id": b.dispatch.run_id, "run_attempt": b.run_attempt,
                          "artifact_id": b.artifact_id, "build_json_sha256": b.build_json_sha256},
                "attestation": b.attestation,
                "kit": b.kit,
                "additional_kits": b.additional_kits,
                "validated": b.validated,
            })
        })
        .collect();
    let mut gates = BTreeMap::new();
    gates.insert("ci.release".to_string(), "passed");
    for name in j.builds.keys() {
        gates.insert(format!("build.{name}"), "passed");
        gates.insert(format!("smoke.{name}"), "passed");
    }
    for (id, n) in &j.native {
        gates.insert(
            id.clone(),
            if n.outcome == "passed" {
                "passed"
            } else if n.outcome == "blocked" {
                "blocked"
            } else {
                "failed"
            },
        );
    }
    for name in j.images.keys() {
        gates.insert(format!("image.{name}"), "passed");
    }
    for i in &j.images_left_out {
        gates.insert(format!("image.{}", i.name), "left-out");
    }
    let mut evidence = serde_json::json!({
        "schema": super::journal::SCHEMA,
        "linux_host": j.linux_host,
        "native_ssh_destinations": j.native.keys()
            .filter(|id| id.starts_with("native.linux-"))
            .map(|id| (id.clone(), j.linux_host.clone()))
            .collect::<BTreeMap<_, _>>(),
        "version": j.version,
        "repository": j.repo,
        "repository_id": j.repository_id,
        "commit": j.commit,
        "tree": j.tree,
        "manifest_sha256": j.manifest_sha256,
        "plan_sha256": j.plan_sha256,
        "policy_sha256": j.policy_sha256,
        "ci": {"run_id": j.ci.dispatch.run_id, "run_attempt": j.ci.run_attempt, "reused": j.ci.reused,
               "verified_sha256": j.ci.verified_sha256, "completed": j.ci.completed},
        "started": j.started,
        "assets": assets,
        "native": j.native,
        "gates": gates,
    });
    // Only with images: evidence sealed before they existed is regenerated
    // and compared byte for byte.
    if !j.images.is_empty() {
        let run = j.images_run.clone().unwrap_or_default();
        evidence["images"] = serde_json::json!({
            "run_id": run.dispatch.run_id,
            "run_attempt": run.run_attempt,
            "items": j.images,
        });
    }
    if !j.images_left_out.is_empty() {
        evidence["images_left_out"] = serde_json::json!(j.images_left_out);
    }
    evidence
}

/// One image as the seal freezes it. `images-tag.yml` tags `index` in
/// `repository` with the release version, and only when it was `pushed`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SealedImage {
    pub name: String,
    pub repository: String,
    pub index: String,
    pub platforms: BTreeMap<String, String>,
    pub agent: Option<String>,
    pub agent_version: Option<String>,
    pub pushed: bool,
}

impl SealedImage {
    pub fn new(name: &str, r: &ImageRecord) -> SealedImage {
        SealedImage {
            name: name.into(),
            repository: r.repository.clone(),
            index: r.index.clone(),
            platforms: r.platforms.clone(),
            agent: r.agent.clone(),
            agent_version: r.agent_version.clone(),
            pushed: r.pushed,
        }
    }
}

/// The immutable seal: hashes the frozen files; it never hashes itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Seal {
    pub schema: u32,
    pub version: String,
    pub repository_id: u64,
    pub commit: String,
    pub tree: String,
    pub plan_sha256: String,
    pub policy_sha256: String,
    pub release_id: u64,
    pub assets: Vec<SealedAsset>,
    /// Kept apart from `assets`, which must equal the draft's files. Never
    /// written when empty: the digest is taken over re-serialized bytes, and
    /// a seal from before images must keep its digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<SealedImage>,
    /// Planned images this release goes out without. The only names that
    /// `images-tag.yml` may later tag from a [`LateImage`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images_left_out: Vec<LeftOutImage>,
}

/// `late-image-<name>.json` on the release-state branch: an image that the
/// sealed release left out and that was built afterwards at its Git tag. The
/// seal cannot name it, so this file does. Written once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LateImage {
    pub schema: u32,
    pub name: String,
    pub repository: String,
    pub version: String,
    pub commit: String,
    pub index: String,
    pub platforms: BTreeMap<String, String>,
    pub agent: Option<String>,
    pub agent_version: Option<String>,
    /// The `images.yml` run that built it.
    pub run_id: u64,
}

/// Beside `seal.json`, not in a folder: a claim is read one level deep.
pub fn late_image_file(name: &str) -> String {
    format!("{LATE_IMAGE_PREFIX}{name}.json")
}
pub const LATE_IMAGE_PREFIX: &str = "late-image-";

impl Seal {
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = serde_json::to_vec_pretty(self).expect("seal serializes");
        b.push(b'\n');
        b
    }
    pub fn digest(&self) -> String {
        super::util::sha256(&self.bytes())
    }
}

/// The line the annotated tag carries; binds the tag to the seal.
pub fn tag_message(version: &str, seal_sha256: &str) -> String {
    format!("awman {version}\n\nawman-release-seal: sha256:{seal_sha256}\n")
}

pub fn tag_seal(message: &str) -> Option<String> {
    message
        .lines()
        .find_map(|l| l.strip_prefix("awman-release-seal: sha256:"))
        .map(|s| s.trim().to_string())
}

/// The marker in the draft body that identifies the owning attempt. It names
/// the attempt (operation key), not the controller, so an explicit takeover
/// keeps ownership of the same draft.
pub fn draft_marker(operation: &str) -> String {
    format!("<!-- awman-release operation={operation} -->")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Receipt {
    pub schema: u32,
    pub outcome: String,
    pub version: String,
    pub release_id: u64,
    pub tag: String,
    pub commit: String,
    pub seal_sha256: String,
    pub assets: Vec<ReceiptAsset>,
    pub verified_at: awman_time::DateTime<awman_time::Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ReceiptImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images_left_out: Vec<LeftOutImage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiptImage {
    pub name: String,
    /// `<repository>:<version>`, what a user pulls.
    pub reference: String,
    pub index: String,
    /// `verified`, or `rehearsal` when nothing was pushed, tagged or read.
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiptAsset {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

/// What the receipt must say about the sealed images.
pub fn receipt_images(j: &Journal, seal: &Seal) -> Vec<ReceiptImage> {
    let outcome = if j.publishes_images() {
        "verified"
    } else {
        "rehearsal"
    };
    seal.images
        .iter()
        .map(|i| ReceiptImage {
            name: i.name.clone(),
            reference: format!("{}:{}", i.repository, j.version),
            index: i.index.clone(),
            outcome: outcome.into(),
        })
        .collect()
}

/// A receipt proves verification only when its bytes are the recorded ones
/// and it names this release's version, release ID, commit, seal and every
/// sealed file. Returns the first reason it does not.
pub fn check_receipt(path: &std::path::Path, j: &Journal, seal: &Seal) -> Result<Receipt, String> {
    let bytes = std::fs::read(path).map_err(|_| "no verification receipt".to_string())?;
    if j.release.receipt_sha256.as_deref() != Some(super::util::sha256(&bytes).as_str()) {
        return Err("the receipt differs from the recorded receipt digest".into());
    }
    let r: Receipt =
        serde_json::from_slice(&bytes).map_err(|e| format!("the receipt is unreadable: {e}"))?;
    let mut names: Vec<_> = r.assets.iter().map(|a| (&a.name, &a.sha256)).collect();
    let mut want: Vec<_> = seal.assets.iter().map(|a| (&a.name, &a.sha256)).collect();
    names.sort();
    want.sort();
    let bound = r.schema == 1
        && r.outcome == "verified"
        && r.version == j.version
        && r.tag == j.tag_name()
        && r.commit == j.commit
        && Some(r.release_id) == j.release.draft_id
        && r.release_id == seal.release_id
        && r.seal_sha256 == seal.digest()
        && names == want
        && r.images == receipt_images(j, seal)
        && r.images_left_out == seal.images_left_out;
    if !bound {
        return Err(
            "the receipt does not name this release, its seal and every sealed file and image"
                .into(),
        );
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_round_trip_and_the_tag_carries_the_seal() {
        let assets = BTreeMap::from([
            ("b".to_string(), "1".repeat(64)),
            ("a".to_string(), "2".repeat(64)),
        ]);
        let text = sha256sums(&assets);
        assert!(text.starts_with(&"2".repeat(64)));
        assert_eq!(parse_sha256sums(&text).unwrap(), assets);
        assert!(parse_sha256sums("zz  a\n").is_none());
        let m = tag_message("v1.2.3", &"f".repeat(64));
        assert_eq!(tag_seal(&m).unwrap(), "f".repeat(64));
        assert_eq!(tag_seal("awman v1.2.3"), None);
    }
}
