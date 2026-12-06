//! `MountScopeFrontend` impl for the instance host (TUI, web and relayed CLI).

use std::path::Path;

use crate::command::commands::mount_scope::{MountScopeDecision, MountScopeFrontend};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::dialog::{DialogRequest, DialogResponse, MountScopeState};

impl MountScopeFrontend for InstanceCommandFrontend {
    fn ask_mount_scope(
        &mut self,
        git_root: &Path,
        cwd: &Path,
    ) -> Result<MountScopeDecision, CommandError> {
        if let Some(defaults) = self.cli_defaults() {
            return Ok(defaults.mount_scope());
        }
        let prompt = crate::command::prompts::mount_scope(git_root, cwd);
        let dismissed = prompt
            .default_on_dismiss
            .unwrap_or(MountScopeDecision::Abort);
        let response = self.ask_dialog(DialogRequest::MountScope(MountScopeState {
            git_root: git_root.display().to_string(),
            cwd: cwd.display().to_string(),
            prompt,
        }))?;
        Ok(match response {
            DialogResponse::MountScope(decision) => decision,
            _ => dismissed,
        })
    }
}
