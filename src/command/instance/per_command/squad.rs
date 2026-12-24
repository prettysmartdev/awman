//! `SquadCommandFrontend` impl for the TUI — the sectioned task editor
//! (WI 0150), the workspace confirmations a scripted `squad add` can still
//! raise, and the persistent-directory delete confirmation (BLOCKER-2, §9.2),
//! all driven through `ask_dialog`.
//!
//! These COLLECT input only. Layer 2 (`squad::editor`) validates every draft,
//! computes its pending changes and commits it. The sequential interview the
//! trait also describes is the CLI's; `supports_task_editor` keeps it from
//! ever being asked here.

use std::path::Path;

use crate::command::commands::squad::commands::SquadCommandFrontend;
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::data::squad_task_editor::{TaskEditorAction, TaskEditorView};

impl SquadCommandFrontend for InstanceCommandFrontend {
    fn supports_task_editor(&self) -> bool {
        true
    }

    fn task_editor(&mut self, view: &TaskEditorView) -> Result<TaskEditorAction, CommandError> {
        match self.ask_dialog(DialogRequest::SquadTaskEditor(Box::new(view.clone())))? {
            DialogResponse::SquadTaskEditor(action) => Ok(action),
            DialogResponse::Dismissed | DialogResponse::Cancel => Ok(TaskEditorAction::Close),
            _ => Err(CommandError::Aborted),
        }
    }

    /// No dismissal answer (`prompts::squad_non_git_workspace`): a dismissal
    /// abandons the command and nothing is persisted after it.
    fn confirm_non_git_workspace(&mut self, path: &Path) -> Result<bool, CommandError> {
        self.pick_from_keyed_prompt(&crate::command::prompts::squad_non_git_workspace(path))
    }

    fn confirm_parent_directory_workspace(
        &mut self,
        path: &Path,
        current_dir: &Path,
    ) -> Result<bool, CommandError> {
        self.pick_from_keyed_prompt(&crate::command::prompts::squad_parent_directory_workspace(
            path,
            current_dir,
        ))
    }

    fn ask_delete_task_dir(&mut self, name: &str, path: &Path) -> Result<bool, CommandError> {
        self.pick_from_keyed_prompt(&crate::command::prompts::delete_task_dir(name, path))
    }
}
