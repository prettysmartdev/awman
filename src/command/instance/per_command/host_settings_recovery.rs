//! Host-settings budget recovery (WI 0165) for
//! [`InstanceCommandFrontend`]: the TUI and a CLI relayed through the daemon.
//!
//! Each stage Layer 2 hands over becomes one typed dialog request; the
//! answer comes back as the stage's typed answer. Nothing here words,
//! validates, decides availability or loops: `launch::host_settings_recovery`
//! does. A relayed `--headless`/`--json` CLI (or one without a terminal)
//! cannot ask, so the launch gets the unattended refusal.

use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::data::host_settings_recovery::{
    ExclusionsAction, HostSettingsRecoveryAnswer as Answer, HostSettingsRecoveryPrompt as Stage,
    SizesAction,
};

impl InstanceCommandFrontend {
    /// Ask one recovery stage as a dialog. A dismissal is the stage's own
    /// dismissal (the overview's cancels; the others go back), and an
    /// interrupt aborts the launch.
    pub(crate) fn ask_host_settings_stage(
        &mut self,
        stage: &Stage,
    ) -> Result<Answer, CommandError> {
        if self.preset_answers().is_some() {
            return Ok(Answer::Unavailable);
        }
        Ok(match stage {
            Stage::Measuring { review, running } => {
                self.ask_until_closed(DialogRequest::Review(review.clone()), || {
                    running.has_changed().is_err()
                })?;
                Answer::StopMeasuring
            }
            Stage::Overview(overview) => {
                let mut prompt = overview.prompt.clone();
                prompt.body = crate::command::prompts::host_settings_overview_text(overview);
                Answer::Overview(self.pick_from_keyed_prompt(&prompt)?)
            }
            Stage::Sizes(view) => {
                match self.ask_dialog(DialogRequest::HostSettingsSizes(view.clone()))? {
                    DialogResponse::HostSettingsSizes(action) => Answer::Sizes(action),
                    _ => Answer::Sizes(SizesAction::Done),
                }
            }
            Stage::Limit(question) => Answer::Limit(
                self.ask_text_retaining(&question.prompt, question.rejected.as_ref())?,
            ),
            Stage::Exclusions(view) => {
                match self.ask_dialog(DialogRequest::HostSettingsExclusions(view.clone()))? {
                    DialogResponse::HostSettingsExclusions(action) => Answer::Exclusions(action),
                    _ => Answer::Exclusions(ExclusionsAction::Done),
                }
            }
            Stage::ExcludePath(prompt, rejected) => {
                Answer::ExcludePath(self.ask_text_retaining(prompt, rejected.as_ref())?)
            }
            Stage::SaveScope(prompt) => Answer::SaveScope(self.pick_from_keyed_prompt(prompt)?),
            // The exact write can outgrow the screen, so it is a scrolling
            // review. Its dismissal writes nothing.
            Stage::SaveConfirm(prompt) => {
                let request = DialogRequest::Review(
                    crate::command::prompts::host_settings_save_review(prompt),
                );
                let response = self.ask_dialog(request)?;
                Answer::SaveConfirm(crate::command::prompts::host_settings_save_answer(
                    prompt, response,
                )?)
            }
        })
    }
}

impl InstanceCommandFrontend {
    /// A text question asked again after a rejected answer. The TUI's text
    /// box opens on the rejected text so it can be corrected in place; a
    /// relayed CLI cannot edit a line, so it shows the prompt's default (the
    /// body already quotes the rejected text). Either way an empty answer
    /// is the prompt's default, never the rejected text.
    fn ask_text_retaining(
        &self,
        prompt: &crate::data::prompt::TextPrompt,
        rejected: Option<&crate::data::host_settings_recovery::RejectedInput>,
    ) -> Result<Option<String>, CommandError> {
        let Some(rejected) = rejected.filter(|_| !self.is_cli()) else {
            return self.ask_text_prompt(prompt);
        };
        Ok(
            match self.ask_dialog(DialogRequest::TextInput {
                title: prompt.title.clone(),
                prompt: prompt.body.clone(),
                default_text: Some(rejected.text.clone()),
            })? {
                DialogResponse::Text(text) => prompt.resolve(&text),
                _ => None,
            },
        )
    }
}
