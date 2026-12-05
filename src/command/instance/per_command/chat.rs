//! `ChatCommandFrontend` impl for the TUI.

use crate::command::commands::chat::ChatCommandFrontend;
use crate::command::instance::frontend::InstanceCommandFrontend;

impl ChatCommandFrontend for InstanceCommandFrontend {}

/// One prompted-session surface for `chat` and `exec prompt` in the TUI.
impl crate::command::launch::SessionLaunchFrontend for InstanceCommandFrontend {
    fn report_session_worktree(&mut self, path: &std::path::Path, _branch: Option<&str>) {
        self.workflow.set_worktree_path(Some(path.to_path_buf()));
    }
}
