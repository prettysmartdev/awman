//! `ExecWorkflowCommandFrontend` impl for the CLI.
//!
//! All supertraits (`UserMessageSink`, `AgentFrontend`, `WorkflowFrontend`,
//! `MountScopeFrontend`, `WorktreeLifecycleFrontend`) are implemented elsewhere in
//! `src/frontend/cli/`; this file only carries the trait's own methods
//! (PTY gating, the summary, and the resume prompts).

use crate::command::commands::exec_workflow::{
    ExecWorkflowCommandFrontend, WorkflowResumeDecision, WorkflowResumePrompt, WorkflowSummary,
};
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::workflow_state::PhaseKind;

use crate::frontend::cli::command_frontend::CliFrontend;
use crate::frontend::cli::CliParallelFrontend;

impl crate::command::launch::LaunchReports for CliFrontend {}

impl ExecWorkflowCommandFrontend for CliFrontend {
    /// `exec workflow` runs under the status chrome for parallel steps.
    fn into_exec_workflow_frontend(self) -> Box<dyn ExecWorkflowCommandFrontend> {
        Box::new(CliParallelFrontend::new(self))
    }

    /// Take the terminal back from the exited container: stop the raw stdin
    /// reader and restore cooked mode before the step's result is printed.
    /// Agent steps get the same release from their terminal
    /// `report_step_status`, which a phase step never receives.
    fn report_phase_step_container_exited(&mut self, _kind: PhaseKind, _exit_code: i32) {
        self.unbind_container_stdio();
        self.container_stdin_tx = None;
    }

    fn report_workflow_summary(&mut self, summary: &WorkflowSummary) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "workflow summary — {}/{} steps OK ({} failed)",
                summary.steps_completed,
                summary.steps_completed + summary.steps_failed,
                summary.steps_failed
            ),
        });
    }

    fn ask_workflow_resume(
        &mut self,
        prompt: &WorkflowResumePrompt,
    ) -> Result<WorkflowResumeDecision, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.workflow_resume(prompt));
        }
        self.pick_from_prompt(&crate::command::prompts::workflow_resume(prompt))
    }

    fn notify_dynamic_workflow_resume_unavailable(
        &mut self,
        work_item: &str,
        reason: &str,
    ) -> Result<(), CommandError> {
        let prompt = crate::command::prompts::dynamic_resume_unavailable(work_item, reason);
        if self.non_interactive {
            eprintln!("awman: {}", prompt.body.replace("\n\n", " "));
            return Ok(());
        }
        self.pick_from_prompt(&prompt)
    }
}
