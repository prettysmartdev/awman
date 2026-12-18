//! `CliParallelFrontend` — lightweight multi-agent chrome for the CLI
//! (WI-0096 §7).
//!
//! Wraps a [`CliFrontend`] and delegates every single-container
//! `WorkflowFrontend` method to it unchanged. The only new behavior is a
//! two-row status bar reserved at the bottom of the terminal (via crossterm
//! ANSI cursor addressing, no Ratatui) whenever more than one parallel step
//! is actually running and stdout is a TTY. When at most one step is
//! running, or stdout is not a TTY, this frontend is behaviorally identical
//! to plain `CliFrontend` passthrough.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyModifiers};

use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::workflow_definition::WorkflowStep;
use crate::data::workflow_state::{PhaseKind, WorkflowState};
use crate::engine::agent_runtime::frontend::AgentIo;
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, CountdownKind, NextAction, ResumeMismatch, StepOutput, WorkflowOutcome,
    WorkflowStepProgressInfo, WorkflowStepStatus, YoloTickOutcome,
};
use crate::engine::workflow::frontend::{EngineHandles, WorkflowFrontend};

use crate::command::commands::exec_workflow::{
    ExecWorkflowCommandFrontend, WorkflowResumeDecision, WorkflowResumePrompt, WorkflowSummary,
};
use crate::command::commands::mount_scope::{MountScopeDecision, MountScopeFrontend};
use crate::command::commands::worktree_lifecycle::{
    DirtyMergeTargetDecision, ExistingWorktreeDecision, MergeFailure, PostWorkflowWorktreeAction,
    PostWorkflowWorktreePrompt, PreWorktreeDecision, WorktreeLifecycleFrontend, WorktreeMergeMode,
};
use crate::command::error::CommandError;
use crate::engine::agent_runtime::frontend::{AgentFrontend, AgentProgress, AgentStatus};
use crate::frontend::cli::command_frontend::CliFrontend;

/// One currently-running (or just-dequeued) parallel step, as tracked for
/// status-bar rendering. Purely a presentation-layer mirror of what the
/// engine has reported via `WorkflowFrontend` callbacks — never read from
/// engine state directly.
struct ParallelStepInfo {
    step_name: String,
    stuck: bool,
}

struct ChromeState {
    running: Vec<ParallelStepInfo>,
    focused: usize,
}

/// Background thread that watches for Ctrl-S while the chrome is active and
/// advances the focused step. Signalled to stop whenever the chrome
/// deactivates (group finished, or the running count drops back to <= 1).
///
/// The thread is detached rather than joined: on a cooked (non-raw) terminal
/// crossterm can block inside `event::poll` on a blocking `/dev/tty` read
/// until more input arrives, so joining it could hang the workflow
/// indefinitely. The thread exits on its own once that read returns.
struct CtrlSWatcher {
    stop: Arc<AtomicBool>,
}

pub struct CliParallelFrontend {
    inner: CliFrontend,
    is_terminal: bool,
    state: Arc<Mutex<ChromeState>>,
    chrome_active: bool,
    watcher: Option<CtrlSWatcher>,
}

impl CliParallelFrontend {
    pub fn new(inner: CliFrontend) -> Self {
        Self {
            inner,
            is_terminal: std::io::stdout().is_terminal(),
            state: Arc::new(Mutex::new(ChromeState {
                running: Vec::new(),
                focused: 0,
            })),
            chrome_active: false,
            watcher: None,
        }
    }

    fn add_running(&mut self, step_name: &str) {
        let mut st = self.state.lock().unwrap();
        st.running.push(ParallelStepInfo {
            step_name: step_name.to_string(),
            stuck: false,
        });
    }

    fn remove_running(&mut self, step_name: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(pos) = st.running.iter().position(|s| s.step_name == step_name) {
            st.running.remove(pos);
            if st.running.is_empty() {
                st.focused = 0;
            } else if st.focused >= st.running.len() {
                st.focused = st.running.len() - 1;
            }
        }
    }

    fn set_stuck(&mut self, step_name: &str, stuck: bool) {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.running.iter_mut().find(|s| s.step_name == step_name) {
            entry.stuck = stuck;
        }
    }

    fn is_focused(&self, step_name: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.running
            .get(st.focused)
            .map(|s| s.step_name == step_name)
            .unwrap_or(false)
    }

    /// Reconciles chrome on/off state with the current running count and
    /// redraws the status bar when the chrome stays active. Called after
    /// every add/remove/stuck-flag mutation.
    fn sync_chrome(&mut self) {
        let running_count = self.state.lock().unwrap().running.len();
        let want_active = self.is_terminal && running_count > 1;
        if want_active && !self.chrome_active {
            self.activate_chrome();
        } else if !want_active && self.chrome_active {
            self.deactivate_chrome();
        } else if self.chrome_active {
            redraw_status_bar(&self.state);
        }
    }

    fn activate_chrome(&mut self) {
        if self.chrome_active {
            return;
        }
        self.chrome_active = true;
        if let Ok((_, rows)) = crossterm::terminal::size() {
            let body_bottom = rows.saturating_sub(2).max(1);
            let mut out = std::io::stdout().lock();
            // Shrink the scrolling region so container passthrough output
            // scrolls only above the reserved chrome rows.
            let _ = write!(out, "\x1b[1;{body_bottom}r\x1b[{rows};1H");
            let _ = out.flush();
        }
        self.spawn_ctrl_s_watcher();
        redraw_status_bar(&self.state);
    }

    fn deactivate_chrome(&mut self) {
        if !self.chrome_active {
            return;
        }
        self.chrome_active = false;
        self.stop_ctrl_s_watcher();
        if let Ok((_, rows)) = crossterm::terminal::size() {
            let mut out = std::io::stdout().lock();
            // Restore the full-screen scrolling region and clear the bar.
            let _ = write!(out, "\x1b[r\x1b[{rows};1H\x1b[2K");
            let _ = out.flush();
        }
    }

    /// Spawn the background Ctrl-S watcher. Known limitation: this reads
    /// terminal input concurrently with whatever single-container stdin
    /// forwarding the active step's `AgentIo` owns (the engine does not yet
    /// call `set_parallel_step_io` per step — see the implement-engine and
    /// implement-tui notes — so there is no per-step input channel to
    /// arbitrate against). Only Ctrl-S is consumed here; every other key is
    /// left alone.
    fn spawn_ctrl_s_watcher(&mut self) {
        if self.watcher.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || {
            while !stop_for_thread.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(150)) {
                    // Stopped while blocked in `poll`: leave the input for
                    // whoever reads the terminal next.
                    Ok(true) if stop_for_thread.load(Ordering::Relaxed) => return,
                    Ok(true) => {
                        if let Ok(Event::Key(key)) = event::read() {
                            if key.modifiers.contains(KeyModifiers::CONTROL)
                                && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
                            {
                                let mut st = state.lock().unwrap();
                                if !st.running.is_empty() {
                                    st.focused = (st.focused + 1) % st.running.len();
                                }
                                drop(st);
                                redraw_status_bar(&state);
                            }
                        }
                    }
                    Ok(false) => continue,
                    Err(_) => return,
                }
            }
        });
        self.watcher = Some(CtrlSWatcher { stop });
    }

    fn stop_ctrl_s_watcher(&mut self) {
        if let Some(w) = self.watcher.take() {
            w.stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for CliParallelFrontend {
    fn drop(&mut self) {
        self.deactivate_chrome();
    }
}

/// Redraws the bottom status row: `[N agents running | showing: <step> |
/// Ctrl-S: switch]`, reverse-video, restoring the cursor position
/// afterward. No-op if the chrome's row can't be located (no terminal size).
fn redraw_status_bar(state: &Arc<Mutex<ChromeState>>) {
    let (n, showing) = {
        let st = state.lock().unwrap();
        if st.running.is_empty() {
            return;
        }
        let showing = st
            .running
            .get(st.focused)
            .map(|s| {
                if s.stuck {
                    format!("\u{26a0} {}", s.step_name)
                } else {
                    s.step_name.clone()
                }
            })
            .unwrap_or_else(|| "-".to_string());
        (st.running.len(), showing)
    };
    let plural = if n == 1 { "" } else { "s" };
    let mut label = format!(" [{n} agent{plural} running | showing: {showing} | Ctrl-S: switch] ");
    let Ok((cols, rows)) = crossterm::terminal::size() else {
        return;
    };
    if label.chars().count() > cols as usize {
        label = label.chars().take(cols as usize).collect();
    }
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b7\x1b[{rows};1H\x1b[2K\x1b[7m{label}\x1b[0m\x1b8");
    let _ = out.flush();
}

/// F-45: takes the default `command_started`, so the `$ git …` echo line
/// is byte-identical to the one `run_git_logged` composed before.
impl crate::engine::git::GitFrontend for CliParallelFrontend {}

impl UserMessageSink for CliParallelFrontend {
    fn write_message(&mut self, msg: UserMessage) {
        self.inner.write_message(msg);
    }

    fn replay_queued(&mut self) {
        self.inner.replay_queued();
    }
}

impl AgentFrontend for CliParallelFrontend {
    fn set_agent_output_format(
        &mut self,
        format: crate::data::agent_output_format::AgentOutputFormat,
    ) {
        self.inner.set_agent_output_format(format);
    }
    fn report_status(&mut self, status: AgentStatus) {
        self.inner.report_status(status);
    }

    fn report_progress(&mut self, progress: AgentProgress) {
        self.inner.report_progress(progress);
    }

    fn take_io(&mut self) -> AgentIo {
        self.inner.take_io()
    }

    fn grace_timeout(&self) -> Duration {
        self.inner.grace_timeout()
    }
    fn startup_timing(&self) -> crate::data::automation::StartupTiming {
        self.inner.startup_timing()
    }

    fn stuck_timeout(&self) -> Duration {
        self.inner.stuck_timeout()
    }
}

impl MountScopeFrontend for CliParallelFrontend {
    fn ask_mount_scope(
        &mut self,
        git_root: &Path,
        cwd: &Path,
    ) -> Result<MountScopeDecision, CommandError> {
        self.inner.ask_mount_scope(git_root, cwd)
    }
}

impl WorktreeLifecycleFrontend for CliParallelFrontend {
    fn ask_pre_worktree_uncommitted_files(
        &mut self,
        repository: &std::path::Path,
        files: &[String],
        suggested_message: &str,
    ) -> Result<PreWorktreeDecision, CommandError> {
        self.inner
            .ask_pre_worktree_uncommitted_files(repository, files, suggested_message)
    }

    fn ask_existing_worktree(
        &mut self,
        path: &Path,
        branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        self.inner.ask_existing_worktree(path, branch)
    }

    fn report_worktree_created(&mut self, path: &Path, branch: &str) {
        self.inner.report_worktree_created(path, branch);
    }

    fn report_worktree_resumed(&mut self, path: &Path, branch: &str) {
        self.inner.report_worktree_resumed(path, branch);
    }

    fn existing_worktree_after_resume(
        &mut self,
        path: &Path,
        branch: &str,
    ) -> Result<ExistingWorktreeDecision, CommandError> {
        self.inner.existing_worktree_after_resume(path, branch)
    }

    fn ask_post_workflow_action(
        &mut self,
        prompt: &PostWorkflowWorktreePrompt,
    ) -> Result<PostWorkflowWorktreeAction, CommandError> {
        self.inner.ask_post_workflow_action(prompt)
    }

    fn ask_worktree_commit_before_merge(
        &mut self,
        branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<Option<String>, CommandError> {
        self.inner
            .ask_worktree_commit_before_merge(branch, files, suggested_message)
    }

    fn ask_merge_mode(&mut self, branch: &str) -> Result<WorktreeMergeMode, CommandError> {
        self.inner.ask_merge_mode(branch)
    }

    fn ask_dirty_merge_target(
        &mut self,
        target_branch: &str,
        files: &[String],
        suggested_message: &str,
    ) -> Result<DirtyMergeTargetDecision, CommandError> {
        self.inner
            .ask_dirty_merge_target(target_branch, files, suggested_message)
    }

    fn ask_launch_merge_fix_agent(&mut self, failure: &MergeFailure) -> Result<bool, CommandError> {
        self.inner.ask_launch_merge_fix_agent(failure)
    }

    fn confirm_worktree_cleanup(
        &mut self,
        branch: &str,
        path: &Path,
    ) -> Result<bool, CommandError> {
        self.inner.confirm_worktree_cleanup(branch, path)
    }

    fn report_merge_conflict(&mut self, branch: &str, worktree_path: &Path, git_root: &Path) {
        self.inner
            .report_merge_conflict(branch, worktree_path, git_root);
    }

    fn report_worktree_discarded(&mut self, branch: &str) {
        self.inner.report_worktree_discarded(branch);
    }

    fn report_worktree_kept(&mut self, path: &Path, branch: &str) {
        self.inner.report_worktree_kept(path, branch);
    }
}

/// `CliParallelFrontend` wraps a `CliFrontend`; every agent-launch question
/// is answered by the wrapped frontend.
impl crate::command::commands::agent_setup::AgentLaunchFrontend for CliParallelFrontend {
    fn set_pty_active(&mut self, active: bool) {
        self.inner.set_pty_active(active);
    }

    fn automation_host(
        &self,
    ) -> Result<crate::command::automation::launch::AutomationHosting, CommandError> {
        self.inner.automation_host()
    }
}

impl crate::command::commands::agent_setup::HasAgentFrontend for CliParallelFrontend {
    fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
        self.inner.container_frontend()
    }

    fn container_frontend_for_pty(&mut self) -> Box<dyn AgentFrontend> {
        self.inner.container_frontend_for_pty()
    }
}

impl crate::command::launch::LaunchReports for CliParallelFrontend {
    fn ask_host_settings_recovery(
        &mut self,
        prompt: &crate::data::host_settings_recovery::HostSettingsRecoveryPrompt,
    ) -> Result<crate::data::host_settings_recovery::HostSettingsRecoveryAnswer, CommandError> {
        // Terminal availability only: do not compete with a running step's
        // input reader or the chrome watcher. Sequential prelaunch questions
        // have the same terminal and renderer as the plain CLI.
        if self.chrome_active
            || self.watcher.is_some()
            || self.inner.container_stdin_tx.is_some()
            || !self.state.lock().unwrap().running.is_empty()
        {
            return Ok(
                crate::data::host_settings_recovery::HostSettingsRecoveryAnswer::Unavailable,
            );
        }
        crate::command::launch::LaunchReports::ask_host_settings_recovery(&mut self.inner, prompt)
    }
}

impl ExecWorkflowCommandFrontend for CliParallelFrontend {
    fn report_workflow_summary(&mut self, summary: &WorkflowSummary) {
        self.inner.report_workflow_summary(summary);
    }

    fn report_phase_step_container_exited(&mut self, kind: PhaseKind, exit_code: i32) {
        self.inner
            .report_phase_step_container_exited(kind, exit_code);
    }

    fn ask_workflow_resume(
        &mut self,
        prompt: &WorkflowResumePrompt,
    ) -> Result<WorkflowResumeDecision, CommandError> {
        self.inner.ask_workflow_resume(prompt)
    }

    fn notify_dynamic_workflow_resume_unavailable(
        &mut self,
        work_item: &str,
        reason: &str,
    ) -> Result<(), CommandError> {
        self.inner
            .notify_dynamic_workflow_resume_unavailable(work_item, reason)
    }
}

impl WorkflowFrontend for CliParallelFrontend {
    fn set_container_source(
        &mut self,
        source: Option<crate::engine::workflow::frontend::ContainerSource>,
    ) {
        self.inner.set_container_source(source);
    }
    // === Single-container methods: delegate to the existing CLI workflow
    // frontend unchanged. ===

    fn show_workflow_control_board(
        &mut self,
        state: &WorkflowState,
        available: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        self.inner.show_workflow_control_board(state, available)
    }

    fn yolo_countdown_tick(
        &mut self,
        step_name: &str,
        remaining: Duration,
        total: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        self.inner.yolo_countdown_tick(step_name, remaining, total)
    }

    fn yolo_countdown_started(&mut self, step_name: &str, kind: CountdownKind) {
        self.inner.yolo_countdown_started(step_name, kind);
    }

    fn yolo_countdown_finished(&mut self, step_name: &str) {
        self.inner.yolo_countdown_finished(step_name);
    }

    fn report_step_status(&mut self, step: &WorkflowStep, status: WorkflowStepStatus) {
        self.inner.report_step_status(step, status);
    }

    fn report_workflow_state(&mut self, state: &WorkflowState) {
        self.inner.report_workflow_state(state);
    }

    fn report_step_output(&mut self, step: &WorkflowStep, output: StepOutput) {
        self.inner.report_step_output(step, output);
    }

    fn report_workflow_completed(&mut self, outcome: &WorkflowOutcome) {
        self.deactivate_chrome();
        self.inner.report_workflow_completed(outcome);
    }

    fn report_workflow_progress(&mut self, steps: &[WorkflowStepProgressInfo]) {
        self.inner.report_workflow_progress(steps);
    }

    fn report_step_interactive_launch(
        &mut self,
        step: &WorkflowStep,
        agent: &str,
        model: Option<&str>,
    ) {
        self.inner
            .report_step_interactive_launch(step, agent, model);
    }

    fn report_container_exited(&mut self, exit_code: i32) {
        self.inner.report_container_exited(exit_code);
    }

    fn confirm_resume(&mut self, mismatch: &ResumeMismatch) -> Result<bool, EngineError> {
        self.inner.confirm_resume(mismatch)
    }

    fn ask_parallel_group(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::engine::workflow::actions::ParallelGroupDecision,
        >,
    ) -> Result<crate::engine::workflow::actions::ParallelGroupDecision, EngineError> {
        self.inner.ask_parallel_group(prompt)
    }

    fn supports_interactive_recovery(&self) -> bool {
        self.inner.supports_interactive_recovery()
    }

    fn attach_engine(&mut self, handles: EngineHandles) {
        self.inner.attach_engine(handles);
    }

    fn on_phase_step_started(&mut self, kind: PhaseKind, description: &str) {
        self.inner.on_phase_step_started(kind, description);
    }

    fn on_phase_step_output(&mut self, kind: PhaseKind, line: &str) {
        self.inner.on_phase_step_output(kind, line);
    }

    fn on_phase_step_completed(&mut self, kind: PhaseKind, description: &str) {
        self.inner.on_phase_step_completed(kind, description);
    }

    fn on_phase_step_failed(
        &mut self,
        kind: PhaseKind,
        description: &str,
        exit_code: i32,
        stderr: &str,
    ) {
        self.inner
            .on_phase_step_failed(kind, description, exit_code, stderr);
    }

    fn on_phase_step_fixing(&mut self, kind: PhaseKind, description: &str, attempt: u32, of: u32) {
        self.inner
            .on_phase_step_fixing(kind, description, attempt, of);
    }

    // === Parallel-group methods: the actual WI-0096 §7 chrome. ===

    fn report_parallel_group_started(&mut self, step_names: &[String]) {
        {
            let mut st = self.state.lock().unwrap();
            st.running.clear();
            st.focused = 0;
        }
        if !self.is_terminal && step_names.len() > 1 {
            self.inner.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "{} agents are launching in parallel, but output merging is not \
                     supported in headless mode; step output will interleave \
                     without chrome",
                    step_names.len()
                ),
            });
        }
    }

    fn report_parallel_step_launched(
        &mut self,
        step_name: &str,
        _agent: &str,
        _model: Option<&str>,
    ) {
        self.add_running(step_name);
        self.sync_chrome();
    }

    fn report_parallel_step_exited(&mut self, step_name: &str, _exit_code: i32) {
        self.remove_running(step_name);
        self.sync_chrome();
    }

    fn report_parallel_step_dequeued(
        &mut self,
        step_name: &str,
        _agent: &str,
        _model: Option<&str>,
    ) {
        self.add_running(step_name);
        self.sync_chrome();
    }

    fn report_parallel_group_finished(&mut self) {
        {
            let mut st = self.state.lock().unwrap();
            st.running.clear();
            st.focused = 0;
        }
        self.deactivate_chrome();
    }

    fn report_agent_status(
        &mut self,
        step_name: &str,
        status: Option<&crate::data::program_status::EffectiveStatus>,
    ) {
        self.inner.report_agent_status(step_name, status);
    }

    fn report_parallel_step_stuck(&mut self, step_name: &str) {
        self.set_stuck(step_name, true);
        if self.chrome_active {
            redraw_status_bar(&self.state);
        }
    }

    fn report_parallel_step_unstuck(&mut self, step_name: &str) {
        self.set_stuck(step_name, false);
        if self.chrome_active {
            redraw_status_bar(&self.state);
        }
    }

    fn parallel_step_countdown_started(&mut self, step_name: &str, kind: CountdownKind) {
        if !self.chrome_active || self.is_focused(step_name) {
            self.inner.yolo_countdown_started(step_name, kind);
        }
    }

    fn parallel_step_yolo_countdown_started(&mut self, step_name: &str) {
        if !self.chrome_active || self.is_focused(step_name) {
            self.inner
                .yolo_countdown_started(step_name, CountdownKind::StuckStep);
        }
    }

    fn parallel_step_yolo_countdown_tick(
        &mut self,
        step_name: &str,
        remaining: Duration,
        total: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        // Only the currently-focused step's countdown is surfaced (it's the
        // only one with visible output above the chrome); background siblings
        // keep counting down silently rather than fighting over the terminal.
        if !self.chrome_active || self.is_focused(step_name) {
            return self.inner.yolo_countdown_tick(step_name, remaining, total);
        }
        Ok(YoloTickOutcome::Continue)
    }

    fn parallel_step_yolo_countdown_finished(&mut self, step_name: &str) {
        if !self.chrome_active || self.is_focused(step_name) {
            self.inner.yolo_countdown_finished(step_name);
        }
    }
}

/// Parallel workflow steps run after preflight has already reviewed every
/// agent, so this frontend never asks: it keeps the default refusal.
impl crate::command::commands::agent_trust::AgentTrustFrontend for CliParallelFrontend {}

/// Prerequisites are resolved before any step starts, so the parallel wrapper
/// only forwards to the frontend it wraps.
impl crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFrontend
    for CliParallelFrontend
{
    fn show_workflow_prerequisites(
        &mut self,
        report: &crate::data::workflow_prerequisites::WorkflowPrerequisiteReport,
        next: crate::command::commands::workflow_prerequisites::PrerequisiteReportNext,
    ) -> Result<crate::data::naming_review::PrerequisiteReviewDecision, CommandError> {
        self.inner.show_workflow_prerequisites(report, next)
    }

    fn edit_checkout_names(
        &mut self,
        request: &crate::data::naming_review::NamingEditorRequest,
    ) -> Result<crate::data::naming_review::NamingEditorAction, CommandError> {
        self.inner.edit_checkout_names(request)
    }

    fn report_workflow_prerequisites_recheck(
        &mut self,
        report: &crate::data::workflow_prerequisites::WorkflowPrerequisiteReport,
    ) {
        self.inner.report_workflow_prerequisites_recheck(report);
    }

    fn can_ask_prerequisites(&self) -> bool {
        self.inner.can_ask_prerequisites()
    }

    fn ask_prerequisite_identity(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::IdentityChoice,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::IdentityChoice, CommandError>
    {
        self.inner.ask_prerequisite_identity(prompt)
    }

    fn ask_prerequisite_identity_text(
        &mut self,
        prompt: &crate::data::prompt::TextPrompt,
    ) -> Result<Option<String>, CommandError> {
        self.inner.ask_prerequisite_identity_text(prompt)
    }

    fn ask_prerequisite_identity_persist(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::IdentityPersist,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::IdentityPersist, CommandError>
    {
        self.inner.ask_prerequisite_identity_persist(prompt)
    }

    fn ask_prerequisite_ssh(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::SshChoice,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::SshChoice, CommandError> {
        self.inner.ask_prerequisite_ssh(prompt)
    }

    fn ask_prerequisite_token_consent(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::TokenConsent,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::TokenConsent, CommandError> {
        self.inner.ask_prerequisite_token_consent(prompt)
    }

    fn ask_prerequisite_token_source(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::TokenSourceChoice,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::TokenSourceChoice, CommandError>
    {
        self.inner.ask_prerequisite_token_source(prompt)
    }

    fn ask_prerequisite_secret(
        &mut self,
        prompt: &crate::data::prompt::TextPrompt,
    ) -> Result<Option<crate::engine::auth::credential::SecretString>, CommandError> {
        self.inner.ask_prerequisite_secret(prompt)
    }

    fn ask_prerequisite_tool(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::ToolChoice,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::ToolChoice, CommandError> {
        self.inner.ask_prerequisite_tool(prompt)
    }

    fn ask_prerequisite_work_item(
        &mut self,
        prompt: &crate::data::prompt::Prompt<usize>,
    ) -> Result<usize, CommandError> {
        self.inner.ask_prerequisite_work_item(prompt)
    }

    fn ask_prerequisite_gap(
        &mut self,
        prompt: &crate::data::prompt::Prompt<
            crate::command::commands::workflow_prerequisites::GapChoice,
        >,
    ) -> Result<crate::command::commands::workflow_prerequisites::GapChoice, CommandError> {
        self.inner.ask_prerequisite_gap(prompt)
    }

    fn confirm_prerequisite_host_command(
        &mut self,
        review: &crate::engine::auth::host_secret_command::HostSecretCommandReview,
        prompt: &crate::data::prompt::Prompt<crate::command::commands::agent_trust::TrustDecision>,
    ) -> Result<crate::command::commands::agent_trust::TrustDecision, CommandError> {
        self.inner.confirm_prerequisite_host_command(review, prompt)
    }

    fn with_terminal_released(
        &mut self,
        title: &str,
        f: &mut dyn FnMut() -> Result<
            crate::engine::auth::host_secret_command::HostSecretOutput,
            crate::engine::auth::host_secret_command::HostSecretCommandError,
        >,
    ) -> Result<
        crate::engine::auth::host_secret_command::HostSecretOutput,
        crate::engine::auth::host_secret_command::HostSecretCommandError,
    > {
        self.inner.with_terminal_released(title, f)
    }
}

#[cfg(test)]
mod host_settings_contracts {
    use super::*;
    use crate::command::launch::LaunchReports;
    use crate::data::host_settings_recovery::{
        HostSettingsRecoveryAnswer as A, HostSettingsRecoveryPrompt as S, OverviewAction,
    };
    use crate::frontend::cli::per_command::{
        helpers::script::{line, ScriptedKeys},
        prompt_contracts::interactive_cli,
    };

    #[test]
    fn workflow_recovery_uses_the_local_adapter_only_while_the_terminal_is_free() {
        let mut cli = CliParallelFrontend::new(interactive_cli());
        let stage = crate::frontend::host_settings::fixtures::stages().remove(0);
        let keys = ScriptedKeys::install(line("s"));
        assert_eq!(
            cli.ask_host_settings_recovery(&stage).unwrap(),
            A::Overview(OverviewAction::ShowSizes)
        );
        drop(keys);
        cli.add_running("owns-terminal");
        assert_eq!(
            cli.ask_host_settings_recovery(&stage).unwrap(),
            A::Unavailable
        );
        cli.remove_running("owns-terminal");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        cli.inner.container_stdin_tx = Some(tx);
        assert_eq!(
            cli.ask_host_settings_recovery(&stage).unwrap(),
            A::Unavailable
        );
        cli.inner.container_stdin_tx = None;
        let keys = ScriptedKeys::install(line(""));
        let stage = S::Sizes(crate::frontend::host_settings::fixtures::sizes());
        assert_eq!(
            cli.ask_host_settings_recovery(&stage).unwrap(),
            A::Sizes(crate::data::host_settings_recovery::SizesAction::Done)
        );
        drop(keys);
    }
}
