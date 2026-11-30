//! Shared context storage and attempt-pinned command records (Layer 0).
pub mod file;
pub mod identity;
pub mod invocation_pin;
pub mod key;
pub mod path;
pub mod project;
pub mod snapshot;
pub mod staging;
pub mod store;
pub use file::ContextFileMeta;
pub use identity::RepoContextIdentities;
pub use invocation_pin::{CommandInvocationPins, InvocationPin};
pub use key::{ContextKey, ContextKeyError};
pub use path::{ContextPathError, ContextRelPath};
pub use project::{project_context_guidance, secondary_repo_context_guidance, ProjectContextStore};
pub use snapshot::{ChangeKind, CommandContextRecord, ContextChange, ContextSnapshot};
pub use staging::{StagedFile, StagingError};
pub use store::{ContextLimits, ContextStoreError, Precondition, RepoContextStore, WriteOutcome};
