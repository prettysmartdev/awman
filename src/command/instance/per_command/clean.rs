//! `CleanCommandFrontend` impl for the instance (TUI, web and remote).
//!
//! Asks Layer 2's confirmation (`command::prompts::clean_confirm`) as a
//! scrolling review, because the plan can outgrow the screen. Only an
//! explicit yes deletes; a dismissal keeps everything.

use crate::command::commands::clean::CleanCommandFrontend;
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::cleanup::CleanupReport;
use crate::data::dialog::{DialogRequest, DialogResponse, ReviewBody};

impl CleanCommandFrontend for InstanceCommandFrontend {
    fn confirm_deletion(&mut self, plan: &CleanupReport) -> Result<bool, CommandError> {
        let prompt = crate::command::prompts::clean_confirm(plan);
        let review = crate::command::prompts::review_request(
            &prompt,
            ReviewBody::Exact(prompt.body.clone()),
            Vec::new(),
        );
        let answer = match self.ask_dialog(DialogRequest::Review(review))? {
            DialogResponse::Interrupted => return Err(CommandError::Aborted),
            DialogResponse::Char(key) => prompt.answer_for_key(key),
            _ => None,
        };
        answer
            .or(prompt.default_on_dismiss)
            .ok_or(CommandError::Aborted)
    }
}
