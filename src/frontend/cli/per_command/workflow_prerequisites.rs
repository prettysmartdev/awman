//! `WorkflowPrerequisiteFrontend` impl for the CLI.
//!
//! The report prints as the command layer's own text table. Questions are
//! asked only on a terminal (`can_ask_prerequisites`), through the same
//! `Prompt` rendering every other CLI question uses. A pasted token is read
//! with echo off and is never printed or logged. The terminal is not given
//! up for a host command: the CLI already owns it, so the closure just runs.

pub(crate) mod naming_editor;

use crate::command::commands::agent_trust::TrustDecision;
use crate::command::commands::workflow_prerequisites::{
    GapChoice, IdentityChoice, IdentityPersist, NamingReviewFrontend, PrerequisiteReportNext,
    SshChoice, TokenConsent, TokenSourceChoice, ToolChoice, WorkflowPrerequisiteFrontend,
};
use crate::command::error::CommandError;
use crate::data::naming_review::{
    NamingEditorAction, NamingEditorRequest, NamingReview, PrerequisiteReviewDecision,
};
use crate::data::prompt::{Prompt, TextPrompt};
use crate::data::workflow_prerequisites::WorkflowPrerequisiteReport;
use crate::engine::auth::credential::SecretString;
use crate::engine::auth::host_secret_command::HostSecretCommandReview;
use crate::frontend::cli::command_frontend::CliFrontend;
use crate::frontend::cli::per_command::helpers;

/// Print a report's text rendering to stderr (the summary line is its last line).
pub(crate) fn print_report(report: &WorkflowPrerequisiteReport) {
    for line in report.render_lines() {
        eprintln!(
            "{}",
            crate::frontend::render_helpers::terminal_safe_line(&line)
        );
    }
}

impl WorkflowPrerequisiteFrontend for CliFrontend {
    fn ask_prerequisite_image(&mut self, prompt: &Prompt<bool>) -> Result<bool, CommandError> {
        self.pick_from_prompt(prompt)
    }
    /// `--json` prints nothing here: the outcome carries the report. An
    /// interactive review waits for the command layer's decision, including
    /// a report with no missing checks. Names are already in render_lines.
    fn show_workflow_prerequisites(
        &mut self,
        report: &WorkflowPrerequisiteReport,
        next: PrerequisiteReportNext,
    ) -> Result<PrerequisiteReviewDecision, CommandError> {
        self.naming_editor = None;
        if !self.is_json_mode() {
            print_report(report);
            if self.can_ask_prerequisites() {
                let prompt = crate::command::prompts::prerequisite_report(report, next);
                eprintln!();
                eprintln!("{}", prompt.body);
                return helpers::press_key(&prompt);
            }
        }
        Ok(PrerequisiteReviewDecision::Continue)
    }

    fn can_ask_prerequisites(&self) -> bool {
        !self.non_interactive && !self.is_json_mode() && helpers::terminal_input_available()
    }

    fn edit_checkout_names(
        &mut self,
        request: &NamingEditorRequest,
    ) -> Result<NamingEditorAction, CommandError> {
        naming_editor::edit(self, request)
    }

    fn ask_prerequisite_identity(
        &mut self,
        prompt: &Prompt<IdentityChoice>,
    ) -> Result<IdentityChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_identity_text(
        &mut self,
        prompt: &TextPrompt,
    ) -> Result<Option<String>, CommandError> {
        if !self.can_ask_prerequisites() {
            return Ok(None);
        }
        eprintln!("awman: {}", prompt.title);
        let question = match &prompt.default {
            Some(default) => format!("{} [{default}]", prompt.body),
            None => prompt.body.clone(),
        };
        Ok(helpers::read_line(&question)?.and_then(|typed| {
            if typed.is_empty() {
                prompt.default.clone()
            } else {
                Some(typed)
            }
        }))
    }

    fn ask_prerequisite_identity_persist(
        &mut self,
        prompt: &Prompt<IdentityPersist>,
    ) -> Result<IdentityPersist, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_ssh(
        &mut self,
        prompt: &Prompt<SshChoice>,
    ) -> Result<SshChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_token_consent(
        &mut self,
        prompt: &Prompt<TokenConsent>,
    ) -> Result<TokenConsent, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_token_source(
        &mut self,
        prompt: &Prompt<TokenSourceChoice>,
    ) -> Result<TokenSourceChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_secret(
        &mut self,
        prompt: &TextPrompt,
    ) -> Result<Option<SecretString>, CommandError> {
        if !self.can_ask_prerequisites() {
            return Err(CommandError::InteractiveInputUnavailable {
                prompt: prompt.title.clone(),
            });
        }
        eprintln!("awman: {}", prompt.title);
        helpers::read_secret_line(&prompt.body)
    }

    fn ask_prerequisite_tool(
        &mut self,
        prompt: &Prompt<ToolChoice>,
    ) -> Result<ToolChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_work_item(
        &mut self,
        prompt: &crate::data::prompt::Prompt<usize>,
    ) -> Result<usize, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_prerequisite_gap(
        &mut self,
        prompt: &Prompt<GapChoice>,
    ) -> Result<GapChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    /// Never approved without a person: `--yes`, `--json` and
    /// `--headless` all decline.
    fn confirm_prerequisite_host_command(
        &mut self,
        _review: &HostSecretCommandReview,
        prompt: &Prompt<TrustDecision>,
    ) -> Result<TrustDecision, CommandError> {
        if !self.can_ask_prerequisites() {
            return Ok(TrustDecision::Decline);
        }
        self.pick_from_prompt(prompt)
    }
}

impl NamingReviewFrontend for CliFrontend {
    fn can_review_names(&self) -> bool {
        self.can_ask_prerequisites()
    }

    fn review_checkout_names(
        &mut self,
        review: &NamingReview,
        prompt: &Prompt<PrerequisiteReviewDecision>,
    ) -> Result<PrerequisiteReviewDecision, CommandError> {
        self.naming_editor = None;
        if !self.can_review_names() {
            return Err(CommandError::InteractiveInputUnavailable {
                prompt: prompt.title.clone(),
            });
        }
        for line in review.render_lines() {
            eprintln!(
                "{}",
                crate::frontend::render_helpers::terminal_safe_line(&line)
            );
        }
        eprintln!(
            "{}",
            crate::frontend::render_helpers::terminal_safe_text(&prompt.body)
        );
        helpers::press_key(prompt)
    }

    fn edit_checkout_names(
        &mut self,
        request: &NamingEditorRequest,
    ) -> Result<NamingEditorAction, CommandError> {
        naming_editor::edit(self, request)
    }
}
