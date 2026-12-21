//! Runtime admission for squad.

use crate::command::dispatch::Engines;
use crate::command::error::CommandError;

/// The common refusal text used at daemon startup and task creation.
pub const SQUAD_RUNTIME_REFUSAL: &str = "squad needs a container runtime handle for the runtime \"{runtime}\", and this engine bundle was not given one.";

/// Admit only an engine bundle that carries its container runtime handle,
/// which squad uses to mount task directories and run workflow
/// setup/teardown steps. Every runtime awman detects (Docker, Apple
/// Containers, builtin) provides one; only a bundle built without it (a test
/// double) is refused, before any task state changes.
pub fn require_container_tier(engines: &Engines) -> Result<(), CommandError> {
    if engines.container_runtime.is_some() {
        return Ok(());
    }
    Err(CommandError::Other(
        SQUAD_RUNTIME_REFUSAL.replace("{runtime}", engines.runtime.runtime_name()),
    ))
}
