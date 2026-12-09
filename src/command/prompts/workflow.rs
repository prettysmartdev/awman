//! The workflow engine's questions: the Workflow Control Board, the
//! step-complete question, the yolo countdown's keys, and the questions
//! about a saved run.
//!
//! The board and the step-complete question are tables (choices with
//! availability and reasons) rather than `Prompt<D>`s; the functions here
//! build them and decode an answer into the engine's `NextAction`, so every
//! frontend (the TUI, the web, a relayed CLI and the local CLI) shows the
//! same choices and acts on them the same way.

use crate::command::commands::exec_workflow::{WorkflowResumeDecision, WorkflowResumePrompt};
use crate::data::dialog::{
    DialogResponse, WorkflowChoice, WorkflowChoiceOption, WorkflowControlBoardState,
    WorkflowStepConfirmState,
};
use crate::data::program_status::ProgramState;
use crate::data::prompt::{Choice, Prompt};
use crate::engine::workflow::actions::{
    AvailableActions, NextAction, ResumeMismatch, YoloTickOutcome,
};

/// The Workflow Control Board for `available`. `status_line` is the
/// presenter's one-line rendering of the focused agent's report, when it
/// has one.
pub fn workflow_control_board(
    step_name: &str,
    available: &AvailableActions,
    status_line: Option<String>,
) -> WorkflowControlBoardState {
    use WorkflowChoice as C;
    use WorkflowChoiceOption as O;
    let failure_lines = available
        .step_failure
        .as_ref()
        .map(|f| f.detail_lines.clone())
        .unwrap_or_default();
    // A failure board belongs to an exited container; a dismissible board's
    // step is still live, whatever its report says.
    let failed = available.step_failure.is_some() && !available.can_dismiss;
    let group = available.acts_on_parallel_group;
    let mut choices = vec![
        O::when(
            C::LaunchNext,
            available
                .launch_next_label
                .clone()
                .unwrap_or_else(|| match group {
                    true => "Next (cancel group)".into(),
                    false => "Next: new container".into(),
                }),
            available.can_launch_next,
            None,
        ),
        O::when(
            C::ContinueCurrent,
            "Next: same container",
            available.can_continue_in_current_container,
            available.continue_unavailable_reason.clone(),
        ),
        O::when(
            C::RestartCurrent,
            match (failed, group) {
                (true, _) => "Restart failed step",
                (false, true) => "Restart group / agent",
                (false, false) => "Restart current step",
            },
            available.can_restart_current_step && available.restart_unavailable_reason.is_none(),
            available.restart_unavailable_reason.clone(),
        ),
        O::when(
            C::CancelToPrevious,
            match group {
                true => "Back (cancel group)",
                false => "Cancel to previous step",
            },
            available.can_cancel_to_previous_step,
            available.cancel_to_previous_unavailable_reason.clone(),
        ),
        O::when(
            C::FinishWorkflow,
            "Finish workflow",
            available.can_finish_workflow,
            available.finish_workflow_unavailable_reason.clone(),
        ),
    ];
    if let Some(step) = &available.retry_failed_step {
        choices.push(O::offered(
            C::RetryFailedStep,
            format!("Retry failed step '{step}'"),
        ));
    }
    choices.push(O::offered(C::Pause, "Pause"));
    choices.push(O::offered(
        C::Abort,
        if failed { "Cancel workflow" } else { "Abort" },
    ));
    WorkflowControlBoardState {
        title: if failed {
            "Workflow Control — step failed".into()
        } else {
            "Workflow Control".into()
        },
        step_name: step_name.to_string(),
        failed,
        choices,
        can_dismiss: available.can_dismiss,
        dismiss_label: if available.can_dismiss {
            "Dismiss".into()
        } else {
            "Pause".into()
        },
        focused_step_name: step_name.to_string(),
        parallel_peer_count: available.parallel_peer_count,
        parallel_peers_running: available.parallel_peers_running,
        failure_lines,
        status_line,
        in_parallel_group: group,
    }
}

/// The engine action a board answer means. A dismissal keeps a running step
/// running when the board allows it and pauses otherwise; any other answer
/// the board did not offer pauses.
pub fn board_action(response: DialogResponse, available: &AvailableActions) -> NextAction {
    use WorkflowChoice as C;
    match response {
        DialogResponse::Workflow(C::LaunchNext) => NextAction::LaunchNext,
        DialogResponse::Workflow(C::ContinueCurrent) => {
            let prompt = available.continue_prompt.clone().unwrap_or_default();
            NextAction::ContinueInCurrentContainer { prompt }
        }
        DialogResponse::Workflow(C::RestartCurrent) => NextAction::RestartCurrentStep,
        DialogResponse::Workflow(C::CancelToPrevious) => NextAction::CancelToPreviousStep,
        DialogResponse::Workflow(C::FinishWorkflow) if available.can_finish_workflow => {
            NextAction::FinishWorkflow
        }
        DialogResponse::Workflow(C::Abort) => NextAction::Abort,
        DialogResponse::Workflow(C::RetryFailedStep) => match &available.retry_failed_step {
            Some(step_name) => NextAction::RetryFailedStep {
                step_name: step_name.clone(),
            },
            None => NextAction::Pause,
        },
        DialogResponse::Dismissed if available.can_dismiss => NextAction::Dismiss,
        _ => NextAction::Pause,
    }
}

/// The lighter question asked when a step completes and the next one is
/// known (`AvailableActions::simple_advance`).
pub fn workflow_step_confirm(
    completed_step: impl Into<String>,
    next_step: impl Into<String>,
) -> WorkflowStepConfirmState {
    let (completed_step, next_step) = (completed_step.into(), next_step.into());
    WorkflowStepConfirmState {
        title: "Step Complete".into(),
        question: format!("Step '{completed_step}' done. Advance to '{next_step}'?"),
        choices: vec![
            WorkflowChoiceOption::offered(
                WorkflowChoice::LaunchNext,
                format!("Advance to '{next_step}'"),
            ),
            WorkflowChoiceOption::offered(
                WorkflowChoice::OpenControlBoard,
                "Workflow control board",
            ),
        ],
        dismiss_label: "Pause".into(),
        completed_step,
        next_step,
    }
}

/// What a step-complete answer means: an engine action, or `None` to open
/// the full board. Esc on a question opened by the agent's own done/idle
/// report keeps the agent running instead of pausing.
pub fn step_confirm_action(
    response: &DialogResponse,
    available: &AvailableActions,
) -> Option<NextAction> {
    let reported_done = available
        .reported_status
        .as_ref()
        .is_some_and(|s| matches!(s.state, ProgramState::Done | ProgramState::Idle));
    match response {
        DialogResponse::Workflow(WorkflowChoice::LaunchNext) => Some(NextAction::LaunchNext),
        DialogResponse::Workflow(WorkflowChoice::OpenControlBoard) => None,
        DialogResponse::Dismissed if reported_done && available.can_dismiss => {
            Some(NextAction::Dismiss)
        }
        _ => Some(NextAction::Pause),
    }
}

/// The keys a line-oriented frontend accepts while a yolo countdown runs.
/// Nothing typed lets it run on.
pub fn yolo_countdown() -> Prompt<YoloTickOutcome> {
    Prompt::new(
        "Countdown",
        "",
        vec![
            Choice::new('n', "advance now", YoloTickOutcome::AdvanceNow),
            Choice::new('c', "cancel the countdown", YoloTickOutcome::Cancel),
        ],
        Some(YoloTickOutcome::Continue),
    )
}

/// Resume a saved run whose workflow file changed since. `default_on_dismiss`
/// is `false`: walking away does not run a changed workflow on old state.
pub fn confirm_resume(mismatch: &ResumeMismatch) -> Prompt<bool> {
    Prompt::new(
        "Resume workflow?",
        format!(
            "Workflow '{}' has changed since last run.\n{}\n\nResume anyway?",
            mismatch.workflow_name, mismatch.message
        ),
        vec![
            Choice::new('y', "Resume anyway", true),
            Choice::new('n', "Do not resume", false),
        ],
        Some(false),
    )
}

/// A previous run left resumable state. Keys `1`..`3` resume from the
/// offered steps in order, `f` starts over and `q` cancels.
/// `default_on_dismiss` is `Cancel`: starting over deletes the previous run's
/// progress (and, in dynamic mode, its leader design), which is far too
/// destructive to be what walking away means.
pub fn workflow_resume(prompt: &WorkflowResumePrompt) -> Prompt<WorkflowResumeDecision> {
    let mut choices: Vec<Choice<WorkflowResumeDecision>> = prompt
        .start_points
        .iter()
        .zip(prompt.choice_labels())
        .zip('1'..='9')
        .map(|((point, label), key)| {
            Choice::new(
                key,
                label,
                WorkflowResumeDecision::ResumeFrom(point.name.clone()),
            )
        })
        .collect();
    choices.push(Choice::new(
        'f',
        prompt.fresh_label.clone(),
        WorkflowResumeDecision::Fresh,
    ));
    choices.push(Choice::new(
        'q',
        "Cancel — leave the saved run alone and do nothing",
        WorkflowResumeDecision::Cancel,
    ));
    Prompt::new(
        prompt.title.clone(),
        prompt.body.clone(),
        choices,
        Some(WorkflowResumeDecision::Cancel),
    )
}

/// The previous dynamic run cannot be resumed; acknowledging it starts a
/// fresh one. Dismissing it continues too: there is nothing else to do.
pub fn dynamic_resume_unavailable(work_item: &str, reason: &str) -> Prompt<()> {
    Prompt::new(
        "Cannot resume previous workflow",
        format!(
            "The worktree for work item {work_item} is still on disk, but the previous dynamic \
             workflow cannot be resumed:\n\n{reason}\n\nA fresh dynamic workflow will be designed \
             instead."
        ),
        vec![Choice::new(
            'c',
            "Continue — start a fresh dynamic workflow",
            (),
        )],
        Some(()),
    )
}
