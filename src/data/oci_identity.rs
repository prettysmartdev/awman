//! OCI content identity — platform, digest, and the identity of an acquired
//! image.
//!
//! An image the builtin runtime runs is identified by content (manifest and
//! config digests), by platform, and by the kind of source it came from — not
//! by its name alone. Two images with the same reference from different
//! sources are different identities.

use serde::{Deserialize, Serialize};

use crate::data::config::image_source::ImageSourceKind;

/// An OCI platform (`os`/`architecture`[/`variant`]), in OCI spelling
/// (`amd64`, `arm64`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OciPlatform {
    pub os: String,
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl OciPlatform {
    /// `linux/<host architecture>` — the only platform a guest on this host
    /// can run. Architecture uses OCI spelling (`x86_64` → `amd64`,
    /// `aarch64` → `arm64`).
    pub fn host_linux() -> Self {
        Self {
            os: "linux".into(),
            architecture: oci_architecture(std::env::consts::ARCH).into(),
            variant: None,
        }
    }

    /// Whether an image built for `other` runs where `self` is wanted.
    ///
    /// OS and architecture must be equal. A missing variant on either side
    /// matches any variant, and `arm64` treats an absent variant as `v8`.
    pub fn matches(&self, other: &Self) -> bool {
        if self.os != other.os || self.architecture != other.architecture {
            return false;
        }
        let normalize = |p: &Self| -> Option<String> {
            match (p.architecture.as_str(), p.variant.as_deref()) {
                ("arm64", None) => Some("v8".into()),
                (_, v) => v.map(str::to_string),
            }
        };
        match (normalize(self), normalize(other)) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }
}

impl std::fmt::Display for OciPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        if let Some(variant) = &self.variant {
            write!(f, "/{variant}")?;
        }
        Ok(())
    }
}

/// Rust `target_arch` → OCI architecture name.
fn oci_architecture(rust_arch: &str) -> &str {
    match rust_arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

/// A `sha256:<64 lowercase hex>` content digest. Validated on construction
/// and on deserialization, so an unvalidated digest cannot exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

impl Digest {
    /// Parse `sha256:<64 lowercase hex>`. Other algorithms are rejected.
    pub fn parse(s: &str) -> Result<Self, String> {
        let hex = s
            .strip_prefix("sha256:")
            .ok_or_else(|| format!("digest `{s}` must start with `sha256:`"))?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!(
                "digest `{s}` must be `sha256:` followed by 64 lowercase hex characters"
            ));
        }
        Ok(Self(s.to_string()))
    }

    /// The full `sha256:<hex>` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Digest {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Digest::parse(&value)
    }
}

impl From<Digest> for String {
    fn from(value: Digest) -> Self {
        value.0
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The identity of an image acquired for the builtin runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageIdentity {
    /// The reference as resolved against its source.
    pub reference: String,
    /// Digest of the platform-specific image manifest.
    pub manifest_digest: Digest,
    /// Digest of the image config blob.
    pub config_digest: Digest,
    /// Platform of the manifest that was selected.
    pub platform: OciPlatform,
    /// Where the content came from.
    pub source: ImageSourceKind,
}

/// Installed content and its resolved acquisition source. Older identity
/// records remain readable; a missing source requires ready to establish
/// provenance before a builder-enabled check-only launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledImageIdentity {
    /// awman's attribution, without changing the acquired config digest.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(flatten)]
    pub identity: ImageIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquisition_source: Option<crate::data::config::image_source::ImageSourceSpec>,
}

/// What a local build produced, as reported by the builder that ran it: the
/// content the image later imported from that store must match.
///
/// A build receipt, not proof of installation. At least one digest is always
/// present (enforced on construction and deserialization). A Docker image ID
/// is a config digest, so it is compared with a config digest, never with a
/// manifest digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "BuiltImageIdentityRecord",
    into = "BuiltImageIdentityRecord"
)]
pub struct BuiltImageIdentity {
    config_digest: Option<Digest>,
    manifest_digest: Option<Digest>,
    platform: OciPlatform,
}

impl BuiltImageIdentity {
    /// A receipt naming at least one of the two digests.
    pub fn new(
        config_digest: Option<Digest>,
        manifest_digest: Option<Digest>,
        platform: OciPlatform,
    ) -> Result<Self, String> {
        if config_digest.is_none() && manifest_digest.is_none() {
            return Err("a build receipt needs a config or manifest digest".into());
        }
        Ok(Self {
            config_digest,
            manifest_digest,
            platform,
        })
    }

    pub fn config_digest(&self) -> Option<&Digest> {
        self.config_digest.as_ref()
    }

    pub fn manifest_digest(&self) -> Option<&Digest> {
        self.manifest_digest.as_ref()
    }

    pub fn platform(&self) -> &OciPlatform {
        &self.platform
    }

    /// Whether `identity` is the content this receipt describes: every
    /// digest the receipt holds equals the same kind of digest in
    /// `identity`, and the platforms match.
    pub fn matches(&self, identity: &ImageIdentity) -> bool {
        self.config_digest
            .as_ref()
            .is_none_or(|d| *d == identity.config_digest)
            && self
                .manifest_digest
                .as_ref()
                .is_none_or(|d| *d == identity.manifest_digest)
            && self.platform.matches(&identity.platform)
    }
}

/// Serialized form of [`BuiltImageIdentity`], validated on the way in.
#[derive(Serialize, Deserialize)]
struct BuiltImageIdentityRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_digest: Option<Digest>,
    platform: OciPlatform,
}

impl TryFrom<BuiltImageIdentityRecord> for BuiltImageIdentity {
    type Error = String;
    fn try_from(record: BuiltImageIdentityRecord) -> Result<Self, Self::Error> {
        Self::new(
            record.config_digest,
            record.manifest_digest,
            record.platform,
        )
    }
}

impl From<BuiltImageIdentity> for BuiltImageIdentityRecord {
    fn from(identity: BuiltImageIdentity) -> Self {
        Self {
            config_digest: identity.config_digest,
            manifest_digest: identity.manifest_digest,
            platform: identity.platform,
        }
    }
}
