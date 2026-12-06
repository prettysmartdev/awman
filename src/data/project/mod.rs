//! Project identity, configuration records and private persistence (Layer 0).
pub mod error_code;
pub mod id;
pub use error_code::ProjectErrorCode;
pub mod metadata;
pub mod paths;
pub mod store;
pub use id::*;
pub use metadata::*;
pub use store::*;
pub mod approval;
pub mod lease;
pub use approval::*;
pub use lease::*;
pub mod instance_state;
pub mod pin;
pub mod prompt_data;
pub mod setup_root;
pub use instance_state::*;
pub use pin::*;
pub use setup_root::*;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
pub mod workspace;
pub use workspace::*;
pub mod run;
pub use run::*;
// WI 0118 shared contracts (types only; behavior lives in `command::project`).
pub mod admission;
pub mod binding_diff;
pub mod editor;
pub mod publication;
pub mod reconcile;
pub mod worktree_guard;
pub use binding_diff::*;
pub use editor::*;

#[cfg(test)]
mod store_contracts;
