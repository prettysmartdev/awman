//! `ExecWorkflowCommandFrontend` impl for the TUI.

use crate::command::commands::exec_workflow::{
    ExecWorkflowCommandFrontend, WorkflowResumeDecision, WorkflowResumePrompt, WorkflowSummary,
};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::message::UserMessageSink;

/// The TUI pairs every launch's facts with its agent window.
impl crate::command::launch::LaunchReports for InstanceCommandFrontend {
    fn report_launch(&mut self, facts: crate::data::launch_metadata::LaunchFacts) {
        self.publish_launch(facts);
    }

    /// WI 0165: each recovery stage is a dialog (`host_settings_recovery`).
    fn ask_host_settings_recovery(
        &mut self,
        prompt: &crate::data::host_settings_recovery::HostSettingsRecoveryPrompt,
    ) -> Result<crate::data::host_settings_recovery::HostSettingsRecoveryAnswer, CommandError> {
        self.ask_host_settings_stage(prompt)
    }
}

impl ExecWorkflowCommandFrontend for InstanceCommandFrontend {
    fn configure_preset_answers(
        &mut self,
        answers: &crate::command::headless::HeadlessDefaults,
    ) -> Result<(), CommandError> {
        self.preset = Some(answers.clone());
        Ok(())
    }

    fn report_workflow_context_path(&mut self, host_path: &std::path::Path) {
        self.workflow
            .set_context_path(Some(host_path.to_path_buf()));
    }

    fn report_workflow_summary(&mut self, summary: &WorkflowSummary) {
        self.workflow.set_context_path(None);
        self.messages.info(format!(
            "Workflow: {} completed, {} failed",
            summary.steps_completed, summary.steps_failed
        ));
        if summary.steps_failed > 0 {
            self.messages
                .error_msg(format!("Failed steps: {}", summary.steps_failed));
        }
    }

    fn ask_workflow_resume(
        &mut self,
        prompt: &WorkflowResumePrompt,
    ) -> Result<WorkflowResumeDecision, CommandError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.workflow_resume(prompt));
        }
        self.pick_from_keyed_prompt(&crate::command::prompts::workflow_resume(prompt))
    }

    fn notify_dynamic_workflow_resume_unavailable(
        &mut self,
        work_item: &str,
        reason: &str,
    ) -> Result<(), CommandError> {
        if self.preset_answers().is_some() {
            self.messages
                .info(format!("Cannot resume {work_item}: {reason}"));
            return Ok(());
        }
        self.pick_from_keyed_prompt(&crate::command::prompts::dynamic_resume_unavailable(
            work_item, reason,
        ))
    }
}
