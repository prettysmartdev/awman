//! `MountScopeFrontend` impl for the CLI.
//!
//! When stdin is a TTY the CLI asks Layer 2's `prompts::mount_scope`;
//! otherwise it returns the CLI profile's answer from
//! `src/command/headless.rs`.

use std::path::Path;

use crate::command::commands::mount_scope::{MountScopeDecision, MountScopeFrontend};
use crate::command::error::CommandError;

use crate::frontend::cli::command_frontend::CliFrontend;

impl MountScopeFrontend for CliFrontend {
    fn ask_mount_scope(
        &mut self,
        git_root: &Path,
        cwd: &Path,
    ) -> Result<MountScopeDecision, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.mount_scope());
        }
        self.pick_from_prompt(&crate::command::prompts::mount_scope(git_root, cwd))
    }
}
