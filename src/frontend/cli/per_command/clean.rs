//! `CleanCommandFrontend` impl for the CLI.
//!
//! Prints the itemized cleanup plan to stdout, then asks Layer 2's
//! confirmation (`command::prompts::clean_confirm`). When `--yes` is passed
//! the prompt is skipped; when stdin is not a TTY and `--yes` was not passed,
//! the command aborts so scripted invocations never silently delete or hang.

use crate::command::commands::clean::CleanCommandFrontend;
use crate::command::error::CommandError;
use crate::data::cleanup::CleanupReport;
use crate::frontend::cli::command_frontend::CliFrontend;

impl CleanCommandFrontend for CliFrontend {
    fn show_summary(&mut self, plan: &CleanupReport) {
        // Print the itemized list to stdout so it is visible even when message
        // output is redirected.
        println!("{}", plan.render_plan());
    }

    fn confirm_deletion(&mut self, plan: &CleanupReport) -> Result<bool, CommandError> {
        // Refuse to guess when we cannot ask: abort rather than silently no-op.
        if self.non_interactive {
            return Err(CommandError::InteractiveInputUnavailable {
                prompt: "yes".to_string(),
            });
        }

        // Esc or a closed stdin deletes nothing; Ctrl-C stops the command.
        // The plan is already on stdout (`show_summary`), so the question
        // is asked without repeating it.
        let prompt = crate::command::prompts::clean_confirm(plan);
        self.pick_from_prompt(&crate::data::prompt::Prompt {
            body: String::new(),
            ..prompt
        })
    }
}
