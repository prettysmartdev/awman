//! OCI image layouts on disk: read what a build exported, hold it against the
//! rules for a published image, and join two platforms into one index.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use crate::release::util::sha256;

pub const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
/// awman's importer refuses more layers than this (docs/11-runtimes.md).
const MAX_LAYERS: usize = 256;

pub fn blob_path(layout: &Path, digest: &str) -> Result<PathBuf> {
    let hex = digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .with_context(|| format!("{digest:?} is not a sha256 digest"))?;
    Ok(layout.join("blobs/sha256").join(hex))
}

fn blob(layout: &Path, digest: &str) -> Result<Vec<u8>> {
    let bytes = fs::read(blob_path(layout, digest)?).with_context(|| format!("blob {digest}"))?;
    ensure!(
        format!("sha256:{}", sha256(&bytes)) == digest,
        "blob {digest} does not match its digest"
    );
    Ok(bytes)
}

/// One platform of one image, as exported by the build.
#[derive(Debug, Clone)]
pub struct Platform {
    pub layout: PathBuf,
    /// Digest of the image manifest.
    pub manifest: String,
    pub manifest_size: u64,
    /// `linux/amd64` or `linux/arm64`.
    pub platform: String,
    pub config: Value,
    pub config_digest: String,
    pub layers: Vec<(String, u64)>,
}

impl Platform {
    pub fn compressed_bytes(&self) -> u64 {
        self.layers.iter().map(|(_, size)| size).sum()
    }
    pub fn labels(&self) -> BTreeMap<String, String> {
        self.config["config"]["Labels"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
            .collect()
    }
}

/// Read a single-platform layout and check its shape: one image manifest,
/// gzip layers only, nothing foreign, within the layer limit.
pub fn read_platform(layout: &Path) -> Result<Platform> {
    let index: Value = serde_json::from_slice(
        &fs::read(layout.join("index.json"))
            .with_context(|| format!("{}/index.json", layout.display()))?,
    )?;
    let manifests = index["manifests"]
        .as_array()
        .context("index.json has no manifests")?;
    ensure!(
        manifests.len() == 1,
        "{}: expected one image, found {} (attestation manifests must not be part of the image)",
        layout.display(),
        manifests.len()
    );
    let entry = &manifests[0];
    ensure!(
        entry["mediaType"] == MANIFEST,
        "not an OCI image manifest: {}",
        entry["mediaType"]
    );
    let digest = entry["digest"]
        .as_str()
        .context("manifest digest")?
        .to_string();
    let raw = blob(layout, &digest)?;
    let manifest: Value = serde_json::from_slice(&raw)?;
    let config_digest = manifest["config"]["digest"]
        .as_str()
        .context("config digest")?;
    let config_digest = config_digest.to_string();
    let config: Value = serde_json::from_slice(&blob(layout, &config_digest)?)?;
    let os = config["os"].as_str().unwrap_or("");
    let arch = config["architecture"].as_str().unwrap_or("");
    ensure!(
        os == "linux" && matches!(arch, "amd64" | "arm64"),
        "unsupported platform {os}/{arch}"
    );
    let mut layers = Vec::new();
    for layer in manifest["layers"].as_array().context("layers")? {
        let media = layer["mediaType"].as_str().unwrap_or("");
        ensure!(
            media == LAYER_GZIP,
            "layer media type {media:?}: awman imports gzip layers only (no zstd, no foreign layers)"
        );
        ensure!(layer.get("urls").is_none(), "a layer names an external URL");
        let d = layer["digest"]
            .as_str()
            .context("layer digest")?
            .to_string();
        let size = layer["size"].as_u64().context("layer size")?;
        let actual = fs::metadata(blob_path(layout, &d)?)
            .with_context(|| format!("layer {d}"))?
            .len();
        ensure!(
            actual == size,
            "layer {d} is {actual} bytes, the manifest says {size}"
        );
        layers.push((d, size));
    }
    ensure!(
        !layers.is_empty() && layers.len() <= MAX_LAYERS,
        "{} layers",
        layers.len()
    );
    Ok(Platform {
        layout: layout.to_path_buf(),
        manifest: digest,
        manifest_size: raw.len() as u64,
        platform: format!("{os}/{arch}"),
        config,
        config_digest,
        layers,
    })
}

/// Join single-platform layouts into one layout with an image index.
/// Returns the index digest. Blobs are hard-linked where possible.
pub fn merge(platforms: &[Platform], out: &Path) -> Result<String> {
    ensure!(!platforms.is_empty(), "nothing to merge");
    let blobs = out.join("blobs/sha256");
    fs::create_dir_all(&blobs)?;
    let mut manifests = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for p in platforms {
        ensure!(
            seen.insert(p.platform.clone()),
            "{} appears twice",
            p.platform
        );
        // Only what the manifest reaches; nothing else in the folder travels.
        let reachable = [&p.manifest, &p.config_digest]
            .into_iter()
            .chain(p.layers.iter().map(|(d, _)| d));
        for digest in reachable {
            let from = blob_path(&p.layout, digest)?;
            let dest = blob_path(out, digest)?;
            if !dest.exists() && fs::hard_link(&from, &dest).is_err() {
                fs::copy(&from, &dest)?;
            }
        }
        let (os, arch) = p.platform.split_once('/').context("platform")?;
        manifests.push(json!({
            "mediaType": MANIFEST,
            "digest": p.manifest,
            "size": p.manifest_size,
            "platform": {"architecture": arch, "os": os},
        }));
    }
    manifests.sort_by(|a, b| {
        a["platform"]["architecture"]
            .as_str()
            .cmp(&b["platform"]["architecture"].as_str())
    });
    let index = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": INDEX,
        "manifests": manifests,
    }))?;
    let digest = format!("sha256:{}", sha256(&index));
    fs::write(blob_path(out, &digest)?, &index)?;
    fs::write(out.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    fs::write(
        out.join("index.json"),
        serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX,
            "manifests": [{"mediaType": INDEX, "digest": digest, "size": index.len()}],
        }))?,
    )?;
    Ok(digest)
}

/// Unpack an OCI layout archive into `dest`, which must not exist yet. Only
/// the files a layout consists of are taken: no link, no other name, nothing
/// twice.
pub fn unpack_archive(archive: &Path, dest: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(dest).is_err(),
        "{} already exists",
        dest.display()
    );
    fs::create_dir_all(dest.join("blobs/sha256"))?;
    let file = fs::File::open(archive).with_context(|| archive.display().to_string())?;
    let mut tar = tar::Archive::new(file);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let name = path.trim_start_matches("./").trim_end_matches('/');
        let kind = entry.header().entry_type();
        if kind.is_dir() && matches!(name, "" | "blobs" | "blobs/sha256") {
            continue;
        }
        let known = matches!(name, "oci-layout" | "index.json")
            || name.strip_prefix("blobs/sha256/").is_some_and(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
        ensure!(
            known && kind.is_file(),
            "{}: unexpected entry {path:?} in an image layout",
            archive.display()
        );
        let mut out = fs::File::create_new(dest.join(name))
            .with_context(|| format!("{path:?} (twice in the archive?)"))?;
        std::io::copy(&mut entry, &mut out)?;
        out.flush()?;
    }
    Ok(())
}

/// The image manifests an index names, or the manifest itself.
pub fn children(raw: &[u8]) -> Result<Vec<String>> {
    let v: Value = serde_json::from_slice(raw).context("manifest JSON")?;
    let Some(list) = v["manifests"].as_array() else {
        return Ok(Vec::new());
    };
    list.iter()
        .map(|m| Ok(m["digest"].as_str().context("child digest")?.to_string()))
        .collect()
}

/// The digest a manifest is attached to (`subject`): an attestation or a
/// signature stored for that image.
pub fn subject(raw: &[u8]) -> Result<Option<String>> {
    let v: Value = serde_json::from_slice(raw).context("manifest JSON")?;
    Ok(v["subject"]["digest"].as_str().map(str::to_owned))
}

pub fn digest_of(raw: &[u8]) -> String {
    format!("sha256:{}", sha256(raw))
}

pub fn require_digest(d: &str) -> Result<()> {
    if blob_path(Path::new(""), d).is_err() {
        bail!("{d:?} is not a sha256 digest");
    }
    Ok(())
}
