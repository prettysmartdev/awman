use crate::command::launch::{BufferedLaunchReports, LaunchReports};
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::host_settings_recovery::{HostSettingsRecoveryAnswer, HostSettingsRecoveryPrompt};
use crate::data::launch_metadata::LaunchFacts;
use crate::data::workspace::WorkspaceAccess;
use std::sync::{Arc, Mutex, MutexGuard};

use super::ExecWorkflowCommandFrontend;
use crate::command::commands::agent_trust::{AgentTrustFrontend, AgentTrustReview, TrustDecision};
use crate::command::commands::worktree_lifecycle::{
    ExistingWorktreeChoice, FinalizeOutcome, FinalizePolicy, MergeFailure, ProjectWorktreeSet,
    WorktreeLifecycle,
};
use crate::command::error::CommandError;
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::prompt::Prompt;
use crate::engine::agent_runtime::frontend::AgentFrontend;
use crate::engine::workflow::frontend::WorkflowFrontend;
use std::path::PathBuf;

#[derive(Clone)]
pub(crate) struct SharedWorkflowFrontend(Arc<Mutex<Box<dyn ExecWorkflowCommandFrontend>>>);

impl SharedWorkflowFrontend {
    pub(crate) fn new(frontend: Box<dyn ExecWorkflowCommandFrontend>) -> Self {
        Self(Arc::new(Mutex::new(frontend)))
    }

    pub(crate) fn lock(
        &self,
    ) -> std::sync::LockResult<MutexGuard<'_, Box<dyn ExecWorkflowCommandFrontend>>> {
        self.0.lock()
    }

    pub(crate) fn with<T>(
        &self,
        operation: impl FnOnce(&mut dyn ExecWorkflowCommandFrontend) -> T,
    ) -> T {
        operation(self.lock().unwrap().as_mut())
    }

    pub(crate) fn launch_reports(&self) -> WorkflowLaunchReports {
        WorkflowLaunchReports {
            shared: self.clone(),
            buffer: BufferedLaunchReports::default(),
        }
    }

    pub(crate) fn set_pty_active(&self, active: bool) {
        self.with(|frontend| frontend.set_pty_active(active));
    }

    pub(crate) fn replay_queued(&self) {
        self.with(|frontend| frontend.replay_queued());
    }

    /// Where a prelaunch worktree cleanup that runs on an early return
    /// reports.
    pub(crate) fn prelaunch_reporter(&self) -> Box<dyn UserMessageSink + Send> {
        Box::new(PrelaunchReporter(self.clone()))
    }

    pub(crate) fn into_agent_frontend(self) -> Box<dyn AgentFrontend> {
        Box::new(self.0)
    }

    pub(crate) fn into_workflow_frontend(self) -> Box<dyn WorkflowFrontend> {
        Box::new(self.0)
    }

    /// Git probes and interactive answers block, so worktree preparation and
    /// finalization run on the blocking pool with the frontend locked;
    /// waiting for a person never stalls the runtime.
    async fn blocking<T: Send + 'static>(
        &self,
        task: &'static str,
        operation: impl FnOnce(&mut dyn ExecWorkflowCommandFrontend) -> Result<T, CommandError>
            + Send
            + 'static,
    ) -> Result<T, CommandError> {
        let frontend = self.clone();
        tokio::task::spawn_blocking(move || frontend.with(operation))
            .await
            .map_err(|error| CommandError::Other(format!("{task} task failed: {error}")))?
    }

    /// Prepare a Default run's worktree.
    pub(crate) async fn prepare_worktree(
        &self,
        mut lifecycle: WorktreeLifecycle,
        choice: ExistingWorktreeChoice,
    ) -> Result<(WorktreeLifecycle, PathBuf), CommandError> {
        self.blocking("worktree prepare", move |frontend| {
            let path = lifecycle.prepare_with_existing(frontend, choice)?;
            Ok((lifecycle, path))
        })
        .await
    }

    /// Prepare a named project's worktrees ([`ProjectWorktreeSet::prepare`]).
    pub(crate) async fn prepare_project_worktrees(
        &self,
        mut set: ProjectWorktreeSet,
        choice: ExistingWorktreeChoice,
        resumed: bool,
    ) -> Result<
        (
            ProjectWorktreeSet,
            Option<(
                PathBuf,
                crate::command::project::worktree_guard::PrelaunchWorktreeGuard,
            )>,
        ),
        CommandError,
    > {
        self.blocking("worktree prepare", move |frontend| {
            let prepared = set.prepare(frontend, choice, resumed)?;
            Ok((set, prepared))
        })
        .await
    }

    /// Runs `finalize` with the frontend locked. A requested merge-fix agent
    /// is not run here: it reports through this same frontend, so the caller
    /// runs it after this returns and then calls
    /// [`Self::complete_merge_after_fix`].
    pub(crate) async fn finalize_worktree(
        &self,
        lifecycle: &WorktreeLifecycle,
        had_error: bool,
        policy: FinalizePolicy,
    ) -> Result<FinalizeOutcome, CommandError> {
        let lifecycle = lifecycle.clone();
        self.blocking("worktree finalize", move |frontend| {
            lifecycle.finalize(frontend, had_error, policy)
        })
        .await
    }

    pub(crate) async fn complete_merge_after_fix(
        &self,
        lifecycle: &WorktreeLifecycle,
        failure: &MergeFailure,
        agent_ran: bool,
        policy: FinalizePolicy,
    ) -> Result<(), CommandError> {
        let lifecycle = lifecycle.clone();
        let failure = failure.clone();
        self.blocking("merge completion", move |frontend| {
            lifecycle.complete_merge_after_fix(frontend, &failure, agent_ran, policy)
        })
        .await
    }

    pub(crate) fn report_workflow_context_path(&self, path: &std::path::Path) {
        self.with(|frontend| frontend.report_workflow_context_path(path));
    }
}

impl AgentTrustFrontend for SharedWorkflowFrontend {
    fn confirm_aw_manifest(
        &mut self,
        prompt: &Prompt<TrustDecision>,
    ) -> Result<TrustDecision, CommandError> {
        self.with(|frontend| frontend.confirm_aw_manifest(prompt))
    }

    fn confirm_agent_definition(
        &mut self,
        review: &AgentTrustReview,
        prompt: &Prompt<TrustDecision>,
    ) -> Result<TrustDecision, CommandError> {
        self.with(|frontend| frontend.confirm_agent_definition(review, prompt))
    }
}

impl UserMessageSink for SharedWorkflowFrontend {
    fn write_message(&mut self, message: UserMessage) {
        self.with(|frontend| frontend.write_message(message));
    }

    fn replay_queued(&mut self) {
        SharedWorkflowFrontend::replay_queued(self);
    }

    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.with(|frontend| frontend.report_image_stale(warning));
    }
}

struct PrelaunchReporter(SharedWorkflowFrontend);

impl UserMessageSink for PrelaunchReporter {
    fn write_message(&mut self, message: UserMessage) {
        // Never block: an unwinding caller may still hold the frontend.
        match (self.0).0.try_lock() {
            Ok(mut frontend) => {
                // The command is ending; queued output must reach the user.
                frontend.set_pty_active(false);
                frontend.replay_queued();
                frontend.write_message(message);
            }
            Err(_) => tracing::warn!(target: "awman::prelaunch", "{}", message.text),
        }
    }

    fn replay_queued(&mut self) {}
}

/// Workflow steps buffer reports while building. Flush them before each
/// question, then ask through the same shared frontend as the leader.
pub(crate) struct WorkflowLaunchReports {
    shared: SharedWorkflowFrontend,
    buffer: BufferedLaunchReports,
}

impl WorkflowLaunchReports {
    pub(crate) fn replay(self) {
        self.shared.with(|frontend| self.buffer.replay(frontend));
    }
}

impl UserMessageSink for WorkflowLaunchReports {
    fn write_message(&mut self, message: UserMessage) {
        self.buffer.write_message(message);
    }
    fn replay_queued(&mut self) {}
}

impl LaunchReports for WorkflowLaunchReports {
    fn report_workspace_access(&mut self, access: WorkspaceAccess, step: Option<&str>) {
        self.buffer.report_workspace_access(access, step);
    }
    fn report_agent_policy(&mut self, policy: ResolvedAgentPolicy, step: Option<&str>) {
        self.buffer.report_agent_policy(policy, step);
    }
    fn report_launch(&mut self, facts: LaunchFacts) {
        self.buffer.report_launch(facts);
    }
    fn ask_host_settings_recovery(
        &mut self,
        prompt: &HostSettingsRecoveryPrompt,
    ) -> Result<HostSettingsRecoveryAnswer, CommandError> {
        self.shared.with(|frontend| {
            std::mem::take(&mut self.buffer).replay(frontend);
            frontend.ask_host_settings_recovery(prompt)
        })
    }
}
