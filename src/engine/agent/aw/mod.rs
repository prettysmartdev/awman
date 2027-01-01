//! Admission for the built-in aw loader. Only a reviewed (or entirely
//! host-owned) snapshot is handed to aw, by path with `-m`.
mod admission;
mod delivery;
pub mod home;
pub(crate) mod ping;
pub use admission::{AdmittedAwManifest, Review};
pub use delivery::Verification;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("aw has no manifest. awman looked for aw.toml in the working directory and manifests/default.toml in ~/.aw or ~/.config/aw, without what agents.hostSettings excludes. Write one, or create it with aw init: aw is needed on this host only for that.{0}")]
    Missing(String),
    #[error("aw manifest {0}, selected by {1}, does not exist. It is a path in the container: select an existing mounted path or a named manifest.")]
    NotFound(String, String),
    /// The input, and why: what follows "it".
    #[error("Cannot inspect aw input {0}: it {1}.")]
    Unsafe(String, String),
    #[error("Local aw component {0} has no pin. Run aw update -m {1:?} and keep the matching lock, or add sha256.")]
    Unpinned(String, std::path::PathBuf),
    #[error("aw manifest{0} is not approved. Run awman ready --agent aw with the same agent flags, overlays and worktree in an interactive terminal to review it.")]
    Untrusted(String),
    #[error("aw manifest approval declined")]
    Declined,
    #[error("aw input {0} changed after it was reviewed. Run awman ready --agent aw to review it again.")]
    Changed(String),
}
impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "aw_setup_missing",
            Self::NotFound(..) => "aw_manifest_not_found",
            Self::Unsafe(..) => "aw_manifest_uninspectable",
            Self::Unpinned(..) => "aw_manifest_unpinned_component",
            Self::Untrusted(_) => "aw_manifest_untrusted",
            Self::Declined => "aw_manifest_declined",
            Self::Changed(_) => "aw_manifest_changed",
        }
    }
}
fn refused(path: &Path, cause: impl Into<String>) -> Refusal {
    Refusal::Unsafe(format!("{path:?}"), cause.into())
}
fn unsafe_input(path: &Path) -> Refusal {
    refused(path, "is not a plain path inside this launch's mounts")
}
/// What starts is not what was inspected, though no file changed.
fn layout(manifest: &Path, what: &str) -> Refusal {
    let cause = format!("was reviewed for another launch: {what} differs. Run the command again");
    refused(manifest, cause)
}
