//! Admission for the built-in aw loader. Only a reviewed (or entirely
//! host-owned) snapshot can produce the read-only trust carrier.
mod admission;
mod delivery;
pub mod home;
pub(crate) mod ping;
pub use admission::{AdmittedAwManifest, Review};
pub use delivery::Verification;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("aw has no manifest. Run aw init on the owning host or select an inspectable manifest. ~/.aw takes precedence over ~/.config/aw (manifests/default.toml); agents.hostSettings exclusions apply.{0}")]
    Missing(String),
    #[error("aw manifest {0} was selected explicitly but does not exist. Select an existing mounted path or named manifest.")]
    NotFound(String),
    #[error("Cannot inspect aw input {0}. Use regular, bounded files in the workspace, selected aw settings or an authorized dir() mount. Remove links and unsupported paths. Settings in your aw home must belong to you and not be writable by everyone.")]
    Unsafe(String),
    #[error("Local aw component {0} has no pin. Run aw update -m <manifest> and keep the matching lock, or add sha256.")]
    Unpinned(String),
    #[error("aw manifest inputs are not approved. Run awman ready --agent aw in an interactive terminal to review them.")]
    Untrusted,
    #[error("aw manifest approval declined")]
    Declined,
    #[error("The aw image uses the home directory {0:?}, which differs from the one its manifest was reviewed for. Run the command again now that the image is ready.")]
    HomeChanged(std::path::PathBuf),
    #[error("aw manifest inputs changed after review. Run awman ready --agent aw again.")]
    Changed,
}
impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "aw_setup_missing",
            Self::NotFound(_) => "aw_manifest_not_found",
            Self::Unsafe(_) => "aw_manifest_uninspectable",
            Self::Unpinned(_) => "aw_manifest_unpinned_component",
            Self::Untrusted => "aw_manifest_untrusted",
            Self::Declined => "aw_manifest_declined",
            Self::HomeChanged(_) | Self::Changed => "aw_manifest_changed",
        }
    }
}
fn unsafe_input(path: &Path) -> Refusal {
    Refusal::Unsafe(format!("{path:?}"))
}
