//! `ReadyFrontend` impl for the TUI.

use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::config::image_source_prompt::{ImageSourceAnswer, ImageSourcePrompt};
use crate::data::dialog::{DialogRequest, DialogResponse, ReviewRequest};
use crate::data::message::UserMessageSink;
use crate::data::ready_phase::ReadyPhase;
use crate::data::ready_summary::ReadySummary;
use crate::engine::error::EngineError;
use crate::engine::ready::frontend::ReadyFrontend;

impl ReadyFrontend for InstanceCommandFrontend {
    fn ask_create_dockerfile(
        &mut self,
        dockerfile_path: &std::path::Path,
    ) -> Result<bool, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.create_dockerfile());
        }
        Ok(self
            .pick_from_keyed_prompt(&crate::command::prompts::create_dockerfile(dockerfile_path))?)
    }

    /// The questions are `command::prompts`' and asked in Layer 2's order
    /// (`source_questions::ask`) as keyed and text dialogs; the stage-2
    /// preview is a scrolling review. A dismissal never writes; an interrupt
    /// (Ctrl-C, a cancelled command) stops `ready`.
    fn ask_image_source(
        &mut self,
        prompt: &ImageSourcePrompt,
    ) -> Result<ImageSourceAnswer, EngineError> {
        // The CLI profile (relayed `--headless`) never opens a dialog.
        if self.preset_answers().is_some() {
            return Ok(ImageSourceAnswer::Unavailable);
        }
        Ok(crate::command::commands::ready::source_questions::ask(
            prompt,
            &mut DialogSourceQuestions(self),
        )?)
    }

    fn report_phase(&mut self, phase: &ReadyPhase) {
        // The shared `ReadyPhase` Display text, as the API reports it.
        self.messages.info(format!("ready: {phase}"));
    }

    fn report_summary(&mut self, summary: &ReadySummary) {
        // The rows, outcome line and hint are the summary's own (F-23;
        // readiness now accounts for per-image build/import results too):
        // this renders them without recomputing any of that itself.
        let text = self.presentation.ready_summary(summary);
        for line in text.lines() {
            self.messages.info(line.to_string());
        }

        if summary.is_ready() {
            self.messages.success(summary.outcome_line().to_string());
        } else {
            self.messages.error_msg(summary.outcome_line().to_string());
        }
    }
}

/// The instance frontend's renderers for the image-source questions.
struct DialogSourceQuestions<'a>(&'a InstanceCommandFrontend);

impl crate::command::commands::ready::source_questions::SourceQuestions
    for DialogSourceQuestions<'_>
{
    fn pick<D: Clone + PartialEq>(
        &mut self,
        prompt: &crate::data::prompt::Prompt<D>,
    ) -> Result<D, CommandError> {
        self.0.pick_from_keyed_prompt(prompt)
    }

    /// The preview can outgrow the screen, so it scrolls under a fixed
    /// footer (`Review`). Its dismissal is the prompt's: nothing is saved.
    fn review(&mut self, prompt: &crate::data::prompt::Prompt<bool>) -> Result<bool, CommandError> {
        let response = self.0.ask_dialog(DialogRequest::Review(ReviewRequest::new(
            prompt.title.clone(),
            prompt.body.clone(),
            prompt
                .choices
                .iter()
                .map(|choice| (choice.key, choice.label.clone()))
                .collect(),
            vec![],
            crate::command::prompts::dismiss_label(prompt),
        )))?;
        let answer = match response {
            DialogResponse::Char(key) => prompt.answer_for_key(key),
            _ => None,
        };
        answer
            .or(prompt.default_on_dismiss)
            .ok_or(CommandError::Aborted)
    }

    fn text(
        &mut self,
        prompt: &crate::data::prompt::TextPrompt,
    ) -> Result<Option<String>, CommandError> {
        self.0.ask_text_prompt(prompt)
    }
}
