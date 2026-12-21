//! `WorkflowFrontend` impl for the TUI.

use std::time::Duration;

use crate::command::instance::feeds::{ContainerSlotEvent, StepViewStatus, WorkflowStepKind};
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::command::prompts;
use crate::data::dialog::DialogRequest;
use crate::data::message::UserMessageSink;
use crate::data::program_status::{EffectiveStatus, ProgramState};
use crate::data::prompt::Prompt;
use crate::data::workflow_definition::WorkflowStep;
use crate::data::workflow_state::{PhaseKind, WorkflowState};
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, CountdownKind, NextAction, ParallelGroupDecision, ResumeMismatch, StepOutput,
    WorkflowOutcome, WorkflowStepProgressInfo, WorkflowStepStatus, YoloTickOutcome,
};
use crate::engine::workflow::frontend::WorkflowFrontend;

impl WorkflowFrontend for InstanceCommandFrontend {
    fn set_container_source(
        &mut self,
        source: Option<crate::engine::workflow::frontend::ContainerSource>,
    ) {
        if let Some(recorder) = &self.worker_events {
            recorder.container_source(source);
        }
    }
    fn report_pull_request_created(&mut self, url: &str) {
        if let Some(recorder) = &self.worker_events {
            recorder.writer.record_pull_request(url);
        }
    }
    fn report_workflow_state(&mut self, state: &WorkflowState) {
        let projected = crate::command::instance::feeds::workflow_state_to_view_state(state);
        self.workflow.update_view(|guard| {
            let Some(view) = guard.as_mut() else {
                *guard = Some(projected);
                return;
            };
            // Main-step callbacks carry resolved labels and live presentation
            // metadata. Phase rows come from the complete ordered engine state,
            // including pending steps and repeated descriptions.
            view.steps
                .retain(|step| step.kind == WorkflowStepKind::Agent);
            let (setup, teardown): (Vec<_>, Vec<_>) = projected
                .steps
                .into_iter()
                .filter(|step| step.kind != WorkflowStepKind::Agent)
                .partition(|step| step.kind == WorkflowStepKind::Setup);
            view.steps.splice(..0, setup);
            view.steps.extend(teardown);
        });
        if let Some(recorder) = &self.worker_events {
            recorder.state(state);
        }
    }
    fn show_workflow_control_board(
        &mut self,
        _state: &WorkflowState,
        available: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            if self.preset.is_none() || !available.requested_by_user {
                return Ok(defaults.workflow_next_action(available));
            }
            let board = prompts::workflow_control_board(
                available.focused_step_label(),
                available,
                available
                    .reported_status
                    .as_ref()
                    .map(|s| self.presentation.status_line(s)),
            );
            let response = self.ask_user_board(DialogRequest::WorkflowControlBoard(board))?;
            if response == crate::data::dialog::DialogResponse::Dismissed && !available.can_dismiss
            {
                return Ok(defaults.workflow_next_action(available));
            }
            return Ok(prompts::board_action(response, available));
        }
        // Which step the board is about, and whether this is the plain
        // "advance to the next step?" case, are the engine's answers (F-18).
        // The TUI used to scan `WorkflowState::step_states` for both.
        let step_name = available.focused_step_label().to_string();
        let reported_done = available
            .reported_status
            .as_ref()
            .is_some_and(|s| matches!(s.state, ProgramState::Done | ProgramState::Idle));
        // Active-tab suppression: an idle/done report on the tab the user is
        // typing in must not pop the confirmation over their keystrokes.
        if reported_done && available.opened_by_report {
            let seen_done = !self.agent_resumed(&step_name);
            self.wait_for_quiet_user(&step_name);
            // The agent resumed while the board was held back: it is stale,
            // so it is never shown (the step keeps running).
            let working = self
                .signals
                .step_status(&step_name)
                .unwrap_or_else(|| self.signals.status())
                .is_some_and(|s| s.state == ProgramState::Working);
            if available.can_dismiss && (working || (seen_done && self.agent_resumed(&step_name))) {
                return Ok(NextAction::Dismiss);
            }
        }
        let from_report = available.opened_by_report;
        let presentation = self.presentation.clone();
        let ask = |request: DialogRequest| {
            if from_report {
                self.ask_report_dialog(&step_name, request)
            } else {
                self.ask_dialog(request)
            }
        };

        let board = || {
            prompts::workflow_control_board(
                &step_name,
                available,
                available
                    .reported_status
                    .as_ref()
                    .map(|s| presentation.status_line(s)),
            )
        };
        if let Some(advance) = &available.simple_advance {
            let response = ask(DialogRequest::WorkflowStepConfirm(
                prompts::workflow_step_confirm(
                    advance.completed_step.clone(),
                    advance.next_step.clone(),
                ),
            ))?;
            if let Some(action) = prompts::step_confirm_action(&response, available) {
                return Ok(action);
            }
            let response = self.ask_dialog(DialogRequest::WorkflowControlBoard(board()))?;
            return Ok(prompts::board_action(response, available));
        }

        let response = ask(DialogRequest::WorkflowControlBoard(board()))?;
        Ok(prompts::board_action(response, available))
    }

    /// The engine's follow-up about a running parallel group. Its wording,
    /// choices and dismissal answer are all `prompt`'s; this only draws it.
    fn ask_parallel_group(
        &mut self,
        prompt: &Prompt<ParallelGroupDecision>,
    ) -> Result<ParallelGroupDecision, EngineError> {
        if self.preset_answers().is_some() {
            return Ok(ParallelGroupDecision::KeepRunning);
        }
        Ok(self.pick_from_keyed_prompt(prompt)?)
    }

    fn yolo_countdown_tick(
        &mut self,
        step_name: &str,
        remaining: Duration,
        _total: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        if let Ok(mut guard) = self.yolo_state.lock() {
            if self
                .yolo_cancel_flag
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                *guard = None;
                return Ok(YoloTickOutcome::Cancel);
            }
            *guard = Some(crate::command::instance::feeds::YoloState {
                generation: self.countdown_generation,
                step_name: step_name.to_string(),
                remaining_secs: remaining.as_secs(),
                kind: self.countdown_kind,
            });
        }
        Ok(YoloTickOutcome::Continue)
    }

    fn yolo_countdown_started(&mut self, _step_name: &str, kind: CountdownKind) {
        // State is set by yolo_countdown_tick; remember why it runs so the
        // dialog can say so.
        self.countdown_kind = kind;
        self.countdown_generation = super::super::feeds::next_countdown_generation();
        if let Ok(mut state) = self.yolo_state.lock() {
            *state = None;
        }
        // A new countdown belongs to the current execution only: an Esc
        // left over from an earlier countdown (pressed as it ended, or for
        // an earlier attempt) must not cancel this one.
        self.yolo_cancel_flag
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Active-tab suppression is an input to the engine, which defers the
    /// start of an `AgentDone` countdown while this is true (and keeps
    /// processing exits and reports); a countdown already shown is never
    /// held. Never blocks.
    fn user_interacting_with(&self, step_name: &str) -> bool {
        self.should_defer_for_step(step_name)
    }

    fn report_agent_status(&mut self, step_name: &str, status: Option<&EffectiveStatus>) {
        self.signals.set_step_status(step_name, status.cloned());
        if self.parallel_group_active {
            self.push_step_event(step_name, |step_name, launch_id| {
                ContainerSlotEvent::Reported {
                    step_name,
                    launch_id,
                    status: status.cloned(),
                }
            });
        } else {
            self.container.push(ContainerSlotEvent::SequentialReported {
                launch_id: self.container.launch_id(),
                status: status.cloned(),
            });
        }
        let label = status
            .filter(|s| matches!(s.state, ProgramState::Blocked | ProgramState::Error))
            .map(|s| self.presentation.status_short_label(s));
        let step = step_name.to_string();
        self.workflow.update_view(|guard| {
            if let Some(view) = guard.as_mut() {
                match label {
                    Some(label) => {
                        view.reported.insert(step, label);
                    }
                    None => {
                        view.reported.remove(&step);
                    }
                }
            }
        });
    }

    fn yolo_countdown_finished(&mut self, _step_name: &str) {
        if let Ok(mut guard) = self.yolo_state.lock() {
            *guard = None;
        }
        self.yolo_cancel_flag
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn report_step_status(&mut self, step: &WorkflowStep, status: WorkflowStepStatus) {
        self.messages.info(format!(
            "workflow step '{}': {}",
            step.name,
            workflow_step_status_text(&status)
        ));
        self.workflow.update_view(|guard| {
            if let Some(view) = guard.as_mut() {
                let view_status = workflow_step_view_status(&status);
                if let Some(s) = view.steps.iter_mut().find(|s| s.name == step.name) {
                    s.status = view_status;
                }
                view.current_step = if matches!(status, WorkflowStepStatus::Running) {
                    Some(step.name.clone())
                } else if view
                    .current_step
                    .as_deref()
                    .map(|cur| cur == step.name.as_str())
                    .unwrap_or(false)
                {
                    None
                } else {
                    view.current_step.clone()
                };
            }
        });
    }

    fn report_step_output(&mut self, _step: &WorkflowStep, _output: StepOutput) {}

    fn report_workflow_completed(&mut self, outcome: &WorkflowOutcome) {
        if let Some(recorder) = &self.worker_events {
            recorder.completed(outcome);
        }
        if let Ok(mut g) = self.yolo_state.lock() {
            *g = None;
        }
        match outcome {
            WorkflowOutcome::Completed => self.messages.success("Workflow completed successfully"),
            WorkflowOutcome::CompletedTeardownFailed => {
                self.messages
                    .warning("Workflow completed but teardown failed");
            }
            WorkflowOutcome::Paused => self.messages.info("Workflow paused"),
            WorkflowOutcome::Aborted => self.messages.warning("Workflow aborted"),
            WorkflowOutcome::Cancelled => self.messages.warning("Workflow cancelled"),
            WorkflowOutcome::Failed {
                last_step,
                exit_code,
            } => {
                self.messages.error_msg(format!(
                    "Workflow failed at step '{}' (exit {})",
                    last_step, exit_code
                ));
            }
        }
    }

    fn report_workflow_progress(&mut self, steps: &[WorkflowStepProgressInfo]) {
        self.workflow.update_view(|guard| {
            let view = guard
                .get_or_insert_with(crate::command::instance::feeds::WorkflowViewState::default);
            let main_steps = steps.iter().map(|s| {
                // Only surface agent/model on the strip when the step itself
                // declares one — otherwise it inherits the project defaults
                // and gets no label (WI: workflow-strip agent/model labels).
                let (agent, model) = if s.has_step_override {
                    (Some(s.agent.clone()), s.model.clone())
                } else {
                    (None, None)
                };
                crate::command::instance::feeds::WorkflowStepView {
                    name: s.name.clone(),
                    status: workflow_step_view_status(&s.status),
                    agent,
                    model,
                    depends_on: s.depends_on.clone(),
                    kind: crate::command::instance::feeds::WorkflowStepKind::Agent,
                }
            });
            // This callback only knows about the main phase, so replacing
            // `view.steps` wholesale would wipe out any setup/teardown
            // rows published by `report_workflow_state` — splice the new
            // main steps back between them.
            use crate::command::instance::feeds::WorkflowStepKind;
            let setup: Vec<_> = view
                .steps
                .iter()
                .filter(|s| s.kind == WorkflowStepKind::Setup)
                .cloned()
                .collect();
            let teardown: Vec<_> = view
                .steps
                .iter()
                .filter(|s| s.kind == WorkflowStepKind::Teardown)
                .cloned()
                .collect();
            view.steps = setup
                .into_iter()
                .chain(main_steps)
                .chain(teardown)
                .collect();
            view.current_step = steps
                .iter()
                .find(|s| matches!(s.status, WorkflowStepStatus::Running))
                .map(|s| s.name.clone());
            view.max_concurrent = steps.first().and_then(|s| s.max_concurrent);
        });
    }

    fn report_step_interactive_launch(
        &mut self,
        step: &WorkflowStep,
        agent: &str,
        _model: Option<&str>,
    ) {
        if let Ok(mut guard) = self.yolo_state.lock() {
            *guard = None;
        }
        // An `on_failure` agent takes the window over from a streamed phase
        // step; a retry of that step readies it again.
        self.phase_stream_open = false;

        // Only the I/O is prepared here. The launch is announced with the
        // facts its factory publishes (`report_launch`) just before the
        // container is built, so identity and I/O replace the previous
        // launch's together.
        if self.parallel_group_active {
            // Parallel steps get their own fresh slot (with a fresh parser)
            // via the Launched event — no PTY reset, which would wipe the
            // currently-focused group slot's live content.
            self.prepare_step_launch(&step.name);
        } else {
            self.prepare_sequential_launch();
        }

        self.messages
            .info(format!("Launching agent '{}' in new container...", agent));
    }

    fn report_container_exited(&mut self, exit_code: i32) {
        self.container.exited(exit_code);
    }

    fn confirm_resume(&mut self, mismatch: &ResumeMismatch) -> Result<bool, EngineError> {
        if let Some(defaults) = self.preset_answers() {
            return Ok(defaults.confirm_resume());
        }
        Ok(self.pick_from_keyed_prompt(&prompts::confirm_resume(mismatch))?)
    }

    /// Explicit headless/JSON mode cannot open an interactive repair dialog.
    fn supports_interactive_recovery(&self) -> bool {
        self.preset_answers().is_none()
    }

    fn on_phase_step_started(&mut self, kind: PhaseKind, description: &str) {
        if let Some(logs) = &mut self.logs {
            logs.begin(kind, description);
        }
        self.messages
            .info(format!("{}: {description}", kind.label()));
        // Titles the window if the step streams output; the step's factory
        // replaces these facts with its runtime before the step starts.
        self.publish_launch(crate::data::launch_metadata::LaunchFacts::phase_step(
            kind,
            description,
        ));
        self.phase_stream_open = false;
    }

    /// Only steps on the filtered background stream (those holding a token
    /// grant) report output line by line; a PTY step's output is already in
    /// the container window. The lines arrive redacted and are written into
    /// the container window the same way a PTY step's bytes are, so phase
    /// step output never lands in the outer status log.
    fn on_phase_step_output(&mut self, _kind: PhaseKind, line: &str) {
        if let Some(logs) = &self.logs {
            logs.line(line);
        }
        if !self.phase_stream_open {
            self.phase_stream_open = true;
            self.open_phase_stream();
        }
        let _ = self.stdout_tx.send(format!("{line}\r\n").into_bytes());
    }

    fn on_phase_step_completed(&mut self, kind: PhaseKind, description: &str) {
        if let Some(logs) = &mut self.logs {
            logs.finish();
        }
        self.close_phase_stream(0);
        self.messages
            .success(format!("{}: {description}", kind.label()));
    }

    /// A failed attempt is about to be remediated: its streamed window ends
    /// now, before the `on_failure` agent's launch replaces it, so the
    /// agent never inherits a still-open shell view.
    fn on_phase_step_attempt_failed(
        &mut self,
        _kind: PhaseKind,
        _description: &str,
        exit_code: i32,
    ) {
        self.close_phase_stream(exit_code);
    }

    fn on_phase_step_fixing(
        &mut self,
        _kind: PhaseKind,
        _description: &str,
        attempt: u32,
        of: u32,
    ) {
        if let Some(logs) = &self.logs {
            logs.line(&format!("# on_failure remediation attempt {attempt}/{of}"));
        }
    }

    fn on_phase_step_failed(
        &mut self,
        kind: PhaseKind,
        description: &str,
        exit_code: i32,
        stderr: &str,
    ) {
        self.close_phase_stream(exit_code);
        if let Some(logs) = &mut self.logs {
            if !stderr.is_empty() {
                logs.line(stderr);
            }
            logs.finish();
        }
        let label = kind.label();
        let msg = if stderr.is_empty() {
            format!("{label} failed: {description} (exit {exit_code})")
        } else {
            format!("{label} failed: {description} (exit {exit_code}): {stderr}")
        };
        self.messages.error_msg(msg);
    }

    /// The TUI routes Ctrl-W through the engine's request channel and colours
    /// the tab from the stuck channel, so it keeps both. Per-parallel-step
    /// handovers (`handles.step.is_some()`) are ignored here exactly as the
    /// old `set_parallel_step_*` no-op defaults ignored them: the parallel
    /// view has its own wiring.
    fn attach_engine(&mut self, handles: crate::engine::workflow::frontend::EngineHandles) {
        self.container.attach_engine(handles);
    }

    // ── Parallel group callbacks (WI-0096) ───────────────────────────────
    // These publish lifecycle events into the shared queue; the TUI event
    // loop drains it and maintains `Tab::container_slots`. Layer discipline:
    // the frontend never inspects `active_steps` or makes scheduling
    // decisions — it only reacts to these engine callbacks.

    fn report_parallel_group_started(&mut self, _step_names: &[String]) {
        self.parallel_group_active = true;
        self.launches.reset_steps();
        // Tell the TUI to stash the sequential backbone slot while the
        // group's per-step slots own the display.
        self.push_container_slot_event(ContainerSlotEvent::GroupStarted);
    }

    fn report_parallel_step_launched(&mut self, step_name: &str, agent: &str, model: Option<&str>) {
        self.open_step_slot(step_name, agent, model);
    }

    fn report_parallel_step_dequeued(&mut self, step_name: &str, agent: &str, model: Option<&str>) {
        // A queued step took a freed slot — same visual as a launch.
        self.open_step_slot(step_name, agent, model);
    }

    fn report_parallel_step_container(&mut self, step_name: &str, container_name: &str) {
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::ContainerName {
                step_name,
                launch_id,
                container_name: container_name.to_string(),
            }
        });
    }

    fn report_parallel_step_exited(&mut self, step_name: &str, _exit_code: i32) {
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::Exited {
                step_name,
                launch_id: Some(launch_id),
            }
        });
    }

    fn report_parallel_group_finished(&mut self) {
        self.parallel_group_active = false;
        self.launches.reset_steps();
        self.push_container_slot_event(ContainerSlotEvent::GroupFinished);
    }

    fn report_parallel_step_stuck(&mut self, step_name: &str) {
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::Stuck {
                step_name,
                launch_id,
            }
        });
    }

    fn report_parallel_step_unstuck(&mut self, step_name: &str) {
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::Unstuck {
                step_name,
                launch_id,
            }
        });
    }

    fn parallel_step_countdown_started(&mut self, step_name: &str, kind: CountdownKind) {
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::CountdownKind {
                step_name,
                launch_id,
                kind,
            }
        });
        self.parallel_step_yolo_countdown_started(step_name);
    }

    fn parallel_step_yolo_countdown_started(&mut self, step_name: &str) {
        let cancel_flag: crate::command::instance::feeds::SharedYoloCancelFlag =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.pending_parallel_yolo_cancel
            .insert(step_name.to_string(), cancel_flag.clone());
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::YoloStarted {
                step_name,
                launch_id,
                cancel_flag,
            }
        });
    }

    fn parallel_step_yolo_countdown_tick(
        &mut self,
        step_name: &str,
        remaining: Duration,
        _total: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        if let Some(flag) = self.pending_parallel_yolo_cancel.get(step_name) {
            if flag.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return Ok(YoloTickOutcome::Cancel);
            }
        }
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::YoloTick {
                step_name,
                launch_id,
                remaining_secs: remaining.as_secs(),
            }
        });
        Ok(YoloTickOutcome::Continue)
    }

    fn parallel_step_yolo_countdown_finished(&mut self, step_name: &str) {
        self.pending_parallel_yolo_cancel.remove(step_name);
        self.push_step_event(step_name, |step_name, launch_id| {
            ContainerSlotEvent::YoloFinished {
                step_name,
                launch_id,
            }
        });
    }
}

impl InstanceCommandFrontend {
    /// Close the container window a streamed phase step readied, the same
    /// way a container exit closes a PTY step's window. Facts the step never
    /// used (it wrote nothing) are dropped.
    fn close_phase_stream(&mut self, exit_code: i32) {
        self.drop_pending_phase();
        if std::mem::take(&mut self.phase_stream_open) {
            self.container.exited(exit_code);
        }
    }
}

/// How an engine step status reads in the Workflow Overview. The third such
/// conversion, alongside `StepViewStatus::of_step_state` /
/// `of_phase_step_status`; all three are exhaustive (WI 0114 F-22).
fn workflow_step_view_status(status: &WorkflowStepStatus) -> StepViewStatus {
    match status {
        WorkflowStepStatus::Pending => StepViewStatus::Pending,
        WorkflowStepStatus::Running => StepViewStatus::Running,
        WorkflowStepStatus::Succeeded => StepViewStatus::Done,
        WorkflowStepStatus::Failed { .. } => StepViewStatus::Error,
        WorkflowStepStatus::Cancelled => StepViewStatus::Cancelled,
        WorkflowStepStatus::Skipped => StepViewStatus::Skipped,
    }
}

/// How a step status reads in a user message.
fn workflow_step_status_text(status: &WorkflowStepStatus) -> String {
    match status {
        WorkflowStepStatus::Pending => "pending".into(),
        WorkflowStepStatus::Running => "running".into(),
        WorkflowStepStatus::Succeeded => "succeeded".into(),
        WorkflowStepStatus::Failed { exit_code } => format!("failed (exit code {exit_code})"),
        WorkflowStepStatus::Cancelled => "cancelled".into(),
        WorkflowStepStatus::Skipped => "skipped".into(),
    }
}

#[cfg(test)]
mod control_board_contracts {
    use super::*;
    use crate::command::prompts::board_action as wcb_response_to_action;
    use crate::data::dialog::{DialogResponse, WorkflowChoice, WorkflowControlBoardState};

    /// The board the instance frontend sends for `available`.
    fn control_board_state_with(
        step_name: &str,
        available: &AvailableActions,
        presentation: &dyn crate::command::instance::frontend::InstancePresentation,
    ) -> WorkflowControlBoardState {
        prompts::workflow_control_board(
            step_name,
            available,
            available
                .reported_status
                .as_ref()
                .map(|s| presentation.status_line(s)),
        )
    }
    use crate::command::instance::frontend::PlainPresentation;
    use crate::data::program_status::BlockedKind;
    use crate::engine::workflow::actions::StepFailureContext;

    #[test]
    fn final_review_dismissal_keeps_the_workflow_active_across_the_daemon_wire() {
        let available = AvailableActions {
            can_dismiss: true,
            can_finish_workflow: true,
            can_pause: true,
            ..Default::default()
        };
        let board = control_board_state_with("final", &available, &PlainPresentation);
        let request = DialogRequest::WorkflowControlBoard(board);
        let decoded: DialogRequest =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        let DialogRequest::WorkflowControlBoard(board) = decoded else {
            panic!("expected final review");
        };
        assert!(board.can_dismiss);
        assert!(board.offers(WorkflowChoice::FinishWorkflow));
        assert!(!board.offers(WorkflowChoice::LaunchNext));
        assert_eq!(board.dismiss_label, "Dismiss");
        for (response, expected) in [
            (DialogResponse::Dismissed, NextAction::Dismiss),
            (
                DialogResponse::Workflow(WorkflowChoice::Pause),
                NextAction::Pause,
            ),
            (
                DialogResponse::Workflow(WorkflowChoice::FinishWorkflow),
                NextAction::FinishWorkflow,
            ),
        ] {
            let decoded = serde_json::from_slice(&serde_json::to_vec(&response).unwrap()).unwrap();
            assert_eq!(wcb_response_to_action(decoded, &available), expected);
        }
    }

    #[test]
    fn reports_remain_status_information_across_the_daemon_wire() {
        for (state, kind) in [
            (ProgramState::Working, None),
            (ProgramState::Idle, None),
            (ProgramState::Done, None),
            (ProgramState::Error, None),
            (ProgramState::Blocked, None),
            (ProgramState::Blocked, Some(BlockedKind::Permission)),
            (ProgramState::Blocked, Some(BlockedKind::Question)),
            (ProgramState::Blocked, Some(BlockedKind::Auth)),
        ] {
            for can_dismiss in [false, true] {
                for parallel in [false, true] {
                    let available = AvailableActions {
                        can_dismiss,
                        acts_on_parallel_group: parallel,
                        reported_status: Some(EffectiveStatus {
                            state,
                            kind,
                            progress: None,
                            msg: Some("agent message".into()),
                            app: None,
                            id: None,
                        }),
                        ..Default::default()
                    };
                    let board = control_board_state_with("build", &available, &PlainPresentation);
                    let request = DialogRequest::WorkflowControlBoard(board.clone());
                    let decoded: DialogRequest =
                        serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
                    assert_eq!(decoded, request);
                    assert!(board.failure_lines.is_empty(), "{state:?}");
                    assert!(board.status_line.unwrap().contains("agent message"));
                }
            }
        }
    }

    #[test]
    fn failure_details_and_peer_recovery_stay_separate_from_live_status() {
        let mut available = AvailableActions {
            can_dismiss: true,
            retry_failed_step: Some("peer".into()),
            ..Default::default()
        };
        let board = control_board_state_with("build", &available, &PlainPresentation);
        assert!(board.failure_lines.is_empty());
        assert!(board.status_line.is_none());
        assert_eq!(
            board.option(WorkflowChoice::RetryFailedStep).unwrap().label,
            "Retry failed step 'peer'"
        );
        assert!(!board.failed);

        available.can_dismiss = false;
        available.step_failure = Some(StepFailureContext {
            detail_lines: vec!["Exit code: 1".into(), "Ran for 12s".into()],
            ..Default::default()
        });
        let board = control_board_state_with("build", &available, &PlainPresentation);
        assert_eq!(board.failure_lines, ["Exit code: 1", "Ran for 12s"]);
        assert!(!board.can_dismiss);
        assert!(board.failed);
        assert_eq!(board.title, "Workflow Control — step failed");
        assert_eq!(board.dismiss_label, "Pause");
    }

    #[test]
    fn stream_failure_recovery_survives_the_daemon_dialog_wire() {
        let available = AvailableActions {
            can_restart_current_step: true,
            can_pause: true,
            can_abort: true,
            step_failure: Some(StepFailureContext {
                step_name: "build".into(),
                exit_code: -1,
                detail_lines: vec![
                    "Exit status unavailable".into(),
                    "Reason: guest exec channel closed".into(),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let request = DialogRequest::WorkflowControlBoard(control_board_state_with(
            "build",
            &available,
            &PlainPresentation,
        ));
        let decoded: DialogRequest =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        let DialogRequest::WorkflowControlBoard(board) = decoded else {
            unreachable!()
        };
        assert!(board.offers(WorkflowChoice::RestartCurrent));
        assert_eq!(
            board.option(WorkflowChoice::RestartCurrent).unwrap().label,
            "Restart failed step"
        );
        assert!(!board.can_dismiss);
        assert!(!board.offers(WorkflowChoice::FinishWorkflow));
        assert_eq!(board.failure_lines[0], "Exit status unavailable");
        let response = DialogResponse::Workflow(WorkflowChoice::RestartCurrent);
        let decoded = serde_json::from_slice(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert_eq!(
            wcb_response_to_action(decoded, &available),
            NextAction::RestartCurrentStep
        );
    }

    /// The keys the CLI prints for a board are Layer 2's: each one, typed
    /// back, decodes to the action its label names, and the host accepts it.
    #[test]
    fn every_keyed_board_choice_decodes_to_its_action() {
        use crate::data::dialog::workflow_choice_for_key;
        let available = AvailableActions {
            can_launch_next: true,
            can_continue_in_current_container: true,
            can_restart_current_step: true,
            can_cancel_to_previous_step: true,
            can_finish_workflow: true,
            can_dismiss: true,
            continue_prompt: Some("go on".into()),
            retry_failed_step: Some("peer".into()),
            ..Default::default()
        };
        let board = control_board_state_with("build", &available, &PlainPresentation);
        let request = DialogRequest::WorkflowControlBoard(board.clone());
        let choices = board.choices.clone();
        let expected = [
            ('>', NextAction::LaunchNext),
            (
                'v',
                NextAction::ContinueInCurrentContainer {
                    prompt: "go on".into(),
                },
            ),
            ('^', NextAction::RestartCurrentStep),
            ('<', NextAction::CancelToPreviousStep),
            ('f', NextAction::FinishWorkflow),
            (
                'r',
                NextAction::RetryFailedStep {
                    step_name: "peer".into(),
                },
            ),
            ('p', NextAction::Pause),
            ('a', NextAction::Abort),
        ];
        assert_eq!(
            choices.iter().filter(|o| o.available).count(),
            expected.len()
        );
        for (key, action) in expected {
            let choice = workflow_choice_for_key(&choices, key)
                .unwrap_or_else(|| panic!("the board offers no choice for {key:?}"));
            let response = DialogResponse::Workflow(choice);
            assert!(request.accepts(&response), "{key:?}");
            let decoded = serde_json::from_slice(&serde_json::to_vec(&response).unwrap()).unwrap();
            assert_eq!(
                wcb_response_to_action(decoded, &available),
                action,
                "{key:?}"
            );
        }
        // A key the board does not offer is not an answer.
        assert_eq!(workflow_choice_for_key(&choices, 'n'), None);
        let bare = DialogRequest::WorkflowControlBoard(control_board_state_with(
            "build",
            &AvailableActions::default(),
            &PlainPresentation,
        ));
        assert!(!bare.accepts(&DialogResponse::Workflow(WorkflowChoice::LaunchNext)));
        assert!(!bare.accepts(&DialogResponse::Char('n')));

        let confirm = prompts::workflow_step_confirm("plan", "build");
        let confirm_choices = confirm.choices.clone();
        let confirm = DialogRequest::WorkflowStepConfirm(confirm);
        for (key, choice) in [
            ('>', WorkflowChoice::LaunchNext),
            ('W', WorkflowChoice::OpenControlBoard),
        ] {
            assert_eq!(workflow_choice_for_key(&confirm_choices, key), Some(choice));
            assert!(confirm.accepts(&DialogResponse::Workflow(choice)));
        }
        assert!(!confirm.accepts(&DialogResponse::Workflow(WorkflowChoice::Pause)));
    }
}
