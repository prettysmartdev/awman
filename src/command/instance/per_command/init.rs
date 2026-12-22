//! `InitFrontend` impl for the TUI.

use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::config::work_items::WorkItemsConfig;
use crate::data::message::UserMessageSink;
use crate::data::prompt::Prompt;
use crate::engine::error::EngineError;
use crate::engine::init::frontend::{DockerfileSetupChoice, DockerfileSetupDecision, InitFrontend};
use crate::engine::init::phase::InitPhase;
use crate::engine::init::summary::InitSummary;

impl InitFrontend for InstanceCommandFrontend {
    fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.replace_aspec());
        }
        Ok(self.pick_from_keyed_prompt(&crate::command::prompts::replace_aspec())?)
    }

    fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.run_audit());
        }
        Ok(self.pick_from_keyed_prompt(&crate::command::prompts::run_audit())?)
    }

    fn ask_work_items_setup(&mut self) -> Result<Option<WorkItemsConfig>, EngineError> {
        // A headless or input-less relayed CLI answers as the local CLI does,
        // without sending questions nobody will see.
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.work_items_setup());
        }
        let Some(dir) = self.ask_text_prompt(&crate::command::prompts::work_items_dir())? else {
            return Ok(None);
        };
        let template = self.ask_text_prompt(&crate::command::prompts::work_item_template())?;
        Ok(Some(WorkItemsConfig {
            dir: Some(dir),
            template,
            ..WorkItemsConfig::default()
        }))
    }

    /// The wording, the options and the answer a dismissal means are
    /// `prompt`'s (F-19); `display_path` is a fact the engine resolved, shown
    /// beside the question.
    fn ask_dockerfile_setup(
        &mut self,
        prompt: &Prompt<DockerfileSetupChoice>,
        _git_root: &std::path::Path,
        display_path: &str,
    ) -> Result<DockerfileSetupDecision, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.dockerfile_setup());
        }
        self.messages
            .info(format!("init: looked for a Dockerfile at {display_path}"));
        let choice = self.pick_from_keyed_prompt(prompt)?;
        let path = if choice == DockerfileSetupChoice::UseExisting {
            self.ask_text_prompt(&crate::command::prompts::existing_dockerfile_path())?
        } else {
            None
        };
        Ok(choice.decide(prompt, path))
    }

    fn report_phase(&mut self, phase: &InitPhase) {
        self.messages.info(format!("init: {phase:?}"));
    }

    fn report_summary(&mut self, summary: &InitSummary) {
        for (label, reason) in summary.failed_steps() {
            self.messages.error_msg(format!("{label} failed: {reason}"));
        }
        if summary.failed() {
            self.messages
                .error_msg("Setup did not complete; review the errors above.");
        } else if summary.audit == crate::data::step_status::StepStatus::Done {
            self.messages
                .success("Setup completed; the refresh agent finished and images were prepared.");
        } else {
            self.messages
                .info("Setup completed; the refresh agent was not run.");
        }
    }
}
