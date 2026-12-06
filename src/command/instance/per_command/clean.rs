//! `CleanCommandFrontend` impl for the TUI.
//!
//! Presents the itemized cleanup summary in Layer 2's confirmation
//! (`command::prompts::clean_confirm`) and proceeds only when the user
//! confirms; a dismissal deletes nothing.

use crate::command::commands::clean::{CleanCommandFrontend, CleanSummary};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;

impl CleanCommandFrontend for InstanceCommandFrontend {
    fn confirm_deletion(&mut self, summary: &CleanSummary) -> Result<bool, CommandError> {
        self.pick_from_keyed_prompt(&crate::command::prompts::clean_confirm(summary))
    }
}
