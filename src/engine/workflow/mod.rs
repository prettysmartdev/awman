//! `engine::workflow` — `WorkflowEngine`.
//!
//! Owns every workflow-execution concern: state, advance logic, yolo
//! countdowns, agent/model resolution, exit-code interpretation, persistence,
//! and per-step container lifecycle. Forbidden: rendering, direct user
//! input, knowledge of which frontend is on the other side of the trait,
//! worktree lifecycle management, direct container construction.
//!
//! The engine is the single source of truth for ALL workflow state.
//! No workflow execution state lives in the frontend — zero, none.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::data::config::effective::EffectiveConfig;
use crate::data::execution_event::{EventSource, EventSourcePhase};
use crate::data::program_status::EffectiveStatus;
use crate::data::prompt::Prompt;
use crate::data::session::{AgentHandle, AgentName, Session};
use crate::data::workflow_dag::WorkflowDag;
use crate::data::workflow_definition::{Workflow, WorkflowStep};
use crate::data::workflow_state::{
    PhaseKind, StepState, WorkflowState, WORKFLOW_STATE_SCHEMA_VERSION,
};
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::agent_runtime::background::AgentExec;
use crate::engine::agent_runtime::execution::{
    AgentExecution, AgentExitInfo, CancelHandle, StuckEvent, KILLED_EXIT_CODE,
};
use crate::engine::agent_runtime::output_tail::OutputTail;
use crate::engine::auth::{credential::SecretString, redaction::RedactionSet};
use crate::engine::container::options::OverlayPermission;
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, CountdownKind, GroupExit, NextAction, ParallelGroupDecision,
    ParallelGroupPrompts, ResumeMismatch, SimpleAdvance, StepFailureContext, StepOutcome,
    WorkflowOutcome, WorkflowStepProgressInfo, WorkflowStepStatus, YoloTickOutcome,
};
use crate::engine::workflow::factory::{AgentExecutionFactory, WorkflowRuntimeContext};
use crate::engine::workflow::frontend::{EngineHandles, WorkflowFrontend};
use crate::engine::workflow::step_commands::PhaseStepSpec;
use crate::engine::workflow::step_commands::StepCommandOptions;

pub mod actions;
pub mod context_files;
pub mod factory;
pub mod frontend;
pub mod poll_ci;
pub mod prerequisite_grants;
pub mod prerequisites;
pub mod program_status;
mod publication;
pub mod step_commands;
pub mod timing;

// The `WorkflowEngine` impl, split across five child modules (WI 0114 F-51).
// Private, so nothing outside `engine::workflow` can name them: the engine's
// public surface is unchanged, because every method still hangs off
// `WorkflowEngine`, which is declared here.
mod control;
mod parallel;
mod phases;
mod queries;
mod single_step;

/// Result of a mid-step yolo countdown (step is still running while
/// the countdown ticks). `T` is what the container's completion carries:
/// the finalized [`StepOutcome`] for a workflow step, or the raw wait result
/// inside `WorkflowEngine::drive_yolo_countdown`.
enum MidStepYoloResult<T = StepOutcome> {
    /// Step completed while the countdown was ticking.
    StepCompleted(T),
    /// Countdown expired or user pressed AdvanceNow.
    Advanced,
    /// User pressed Esc: cancel the countdown.
    Cancelled,
    /// User pressed Ctrl-W: show the WCB instead.
    ShowControlBoard,
    /// Container recovered (StepUnstuck received).
    Recovered,
    /// The agent sent an OSC 7501 report during a silence countdown (WI
    /// 0141). The countdown is over; the caller handles the report.
    Reported(Option<EffectiveStatus>),
}

/// Result of mid-step control board interaction.
enum MidStepOutcome {
    /// User dismissed the dialog — resume waiting on the step.
    Continue,
    /// Step completed while dialog was open; outcome is ready.
    StepCompleted(StepOutcome),
    /// User chose a workflow-level action (pause/abort/finish).
    WorkflowEnded(WorkflowOutcome),
    /// User chose an action that re-enters the loop (restart/advance/etc).
    LoopContinue,
}

/// Result of one iteration of the outer `run_to_completion` loop (either a
/// single-step iteration or a parallel-group run).
enum IterationOutcome {
    /// The iteration finished; re-evaluate the outer loop (find the next batch).
    Continue,
    /// A workflow-level action ended the run.
    Ended(WorkflowOutcome),
}

/// A dynamically-sized set of container-wait futures, one per launched
/// parallel step. Each future resolves to `(step_name, launch_id, exit_result)`
/// when its container terminates; `launch_id` tells a relaunched step's live
/// container apart from the one it replaced. Using `FuturesUnordered` (rather than a hand-rolled
/// `select!` array) lets the engine poll an arbitrary number of concurrent
/// containers.
type ParallelWaits = FuturesUnordered<
    std::pin::Pin<
        Box<
            dyn std::future::Future<Output = (String, u64, Result<AgentExitInfo, EngineError>)>
                + Send,
        >,
    >,
>;

/// Sender half of the unified stuck channel that fans every container's
/// per-step stuck broadcast into a single fixed-arity `select!` branch.
/// Each event carries the step name and the engine attempt id
/// (`ActiveParallelStep::launch_id`) of the execution that produced it, so a
/// report still queued from a restarted attempt is never taken as its
/// successor's.
type StuckFanIn = tokio::sync::mpsc::UnboundedSender<(String, u64, StuckEvent)>;

/// Result of `run_parallel_group`.
enum GroupOutcome {
    /// The whole group reached a terminal state. `failed` carries every
    /// non-abort step failure (name + exit code), in the order the containers
    /// exited, for the outer loop to walk through the failure recovery path;
    /// empty when every member succeeded/cancelled.
    ///
    /// Every failure is carried, not just the first: a step left `Failed` is
    /// not in `completed_steps`, so the DAG still reports it ready and the next
    /// iteration would relaunch it — silently, with no recovery board and no
    /// retry accounting (WI-0115 §1).
    Drained { failed: Vec<(String, i32)> },
    /// A workflow-level action ended the run (abort_on_failure, WCB abort/pause).
    Ended(WorkflowOutcome),
    /// The WCB reset the group (restart it, or go back before it): its
    /// containers are gone and the outer loop picks up whatever is ready now.
    Rewound,
}

/// What an `EngineRequest` received mid-parallel-group asks the group loop to do.
enum ParallelRequestOutcome {
    /// Nothing changes; the group keeps running.
    Continue,
    /// A WCB pause/abort ended the run.
    Ended(WorkflowOutcome),
    /// Restart this member of the group in a fresh container now (WCB
    /// "retry failed step", or restarting one agent of the group).
    RestartStep(String),
    /// The group was reset; end it and let the outer loop start over.
    Rewound,
}

/// Result of `step_once_interruptible`.
enum InterruptibleStepResult {
    /// Step completed (naturally or while dialog was open).
    StepCompleted(StepOutcome),
    /// Mid-step action ended the workflow.
    WorkflowEnded(WorkflowOutcome),
    /// Mid-step action requires the outer loop to continue (restart/advance).
    LoopContinue,
}

pub use actions::{
    StepOutput, StepOutputKind, WorkflowOutcome as Outcome, WorkflowStepStatus as Status,
};
pub use factory::{AgentExecutionFactory as Factory, WorkflowRuntimeContext as RuntimeContext};
pub use frontend::WorkflowFrontend as Frontend;

/// Request sent from the TUI event loop (via per-tab channel) to the engine.
///
/// The frontend detects stuck/unstuck state and routes user actions;
/// the engine decides the response.
#[derive(Debug, Clone)]
pub enum EngineRequest {
    /// User pressed Ctrl-W. Engine should show the WCB for `step_name`
    /// (the currently-focused container in a parallel group; the single
    /// running step otherwise).
    OpenControlBoard {
        step_name: String,
        /// The presenter launch that the user was looking at. Internal
        /// workflow decisions and requests between launches have no slot.
        launch_id: Option<crate::data::launch_metadata::LaunchId>,
    },
    /// Frontend detected that `step_name`'s container is stuck
    /// (no PTY output for STUCK_TIMEOUT). Engine responds: if --yolo,
    /// start yolo countdown; if not --yolo, open WCB when someone attends
    /// the run, else only warn and keep waiting.
    StepStuck { step_name: String },
    /// Frontend detected that `step_name`'s container is no longer stuck
    /// (new PTY output arrived). Engine cancels any active yolo countdown.
    StepUnstuck { step_name: String },
}

/// One running (or just-launched) container in a parallel group.
///
/// The engine owns all concurrency state; this is the per-slot record it keeps
/// while a step's container is alive. In the single-step path exactly one entry
/// exists (`active_steps[0]`, the "focused" step) and it retains its
/// `execution` for prompt injection / put-back. In the multi-step parallel
/// path each launched step gets its own entry; the `execution` is moved into a
/// background wait future, so the entry keeps only a `cancel_handle` for
/// engine-initiated kills (yolo expiry, abort_on_failure, WCB abort/pause).
struct ActiveParallelStep {
    step_name: String,
    /// Retained only by the single-step path (for inject / put-back after the
    /// wait task resolves). `None` in the multi-step path, where the execution
    /// lives inside the FuturesUnordered wait future.
    execution: Option<AgentExecution>,
    /// Standalone kill handle, extracted before the execution is moved into a
    /// wait future. Taken by the stop that uses it.
    cancel_handle: Option<CancelHandle>,
    /// The container's name, retained so a failure log can be named after it
    /// once the execution has been consumed by its wait future.
    container_name: String,
    /// The container's runtime handle, retained so the engine can stop it
    /// through the runtime (`AgentExecutionFactory::stop_agent`) after the
    /// execution has moved into its wait future.
    handle: AgentHandle,
    /// Rolling buffer of this container's recent combined stdout/stderr,
    /// extracted from the execution at launch so it outlives the wait future.
    /// `None` for an execution without a byte-stream bridge (a test double).
    output_tail: Option<Arc<OutputTail>>,
    /// Set when awman itself terminated this container (yolo auto-advance, WCB
    /// abort/pause/finish, stuck cancel, startup-grace kill, abort_on_failure
    /// peer kill). A non-zero exit on an awman-killed container is expected and
    /// must NOT produce a failure log.
    awman_killed: bool,
    /// Whether this step is currently marked stuck (non-yolo stuck handling).
    stuck: bool,
    /// When a per-step yolo countdown is running, the instant it expires.
    yolo_deadline: Option<Instant>,
    /// What the running countdown (`yolo_deadline`) is for: silence
    /// (`StuckStep`) or an OSC 7501 report (`AgentDone` / `AgentBlocked` /
    /// `AgentError`). Meaningless while `yolo_deadline` is `None`.
    countdown_kind: CountdownKind,
    /// An `AgentDone` countdown armed while the user was interacting with
    /// this agent (active-tab suppression): not shown to the frontend yet,
    /// and started at full length once the user is quiet. A countdown that
    /// is already shown is never held.
    countdown_deferred: bool,
    /// This execution's completion rule: whether `working` was observed
    /// (report-driven completion arms only after it) and which report
    /// transition's countdown the user dismissed (a repeat of it does not
    /// re-arm; the agent working again does). Created fresh with every
    /// launch, retry and replacement ([`program_status::CompletionArm`]).
    completion: program_status::CompletionArm,
    /// Watches for output during a parallel `AgentError` countdown.
    output_watch: Option<program_status::OutputWatch>,
    /// The agent's latest OSC 7501 status (WI 0141), shown on boards opened
    /// for this step. `None` before any report or after a clear.
    last_report: Option<EffectiveStatus>,
    /// Set while the agent's latest report is a problem (`blocked`/`error`);
    /// cleared by `working`, `done`, `idle` or a clear (output during an
    /// `AgentError` countdown only cancels the countdown). A step whose container ends while this is
    /// set is Failed with the agent's message, whatever its exit code.
    reported_problem: Option<EffectiveStatus>,
    /// The execution's OSC 7501 tracker, kept so the final status can be
    /// read when the container exits even after the execution moved into
    /// its wait future (a report queued or still debounced at exit counts).
    program_status:
        Option<crate::engine::agent_runtime::program_status::SharedProgramStatusTracker>,
    agent: AgentName,
    model: Option<String>,
    /// Which launch of this step the slot belongs to. The parallel path
    /// ignores a wait future whose id no longer matches (its container was
    /// killed and the step relaunched). Always `0` on the single-step path.
    launch_id: u64,
}

/// What a workflow run is: the definition, the work item it serves, and where
/// its state file lives.
///
/// Together with [`WorkflowEngineDeps`] this replaces the five- and
/// six-parameter `new` / `resume` / `resume_with_state_root` constructors
/// (F-34).
pub struct WorkflowSpec {
    pub project_run: Option<crate::data::workflow_state::ProjectWorkflowRun>,
    /// Invocation already allocated by a dynamic leader. Used only for a
    /// fresh run; a resumed run keeps its persisted invocation and scratch.
    pub invocation_id: Option<uuid::Uuid>,
    /// Explicitly granted credential for host CI polling. Never persisted.
    pub ci_token: Option<SecretString>,
    pub workflow: Workflow,
    pub work_item_context: Option<crate::data::workflow_prompt_template::WorkItemContext>,
    /// Root for the workflow-state file. `None` uses the session's git root,
    /// which is where `exec workflow` has always kept it.
    ///
    /// The state store creates, rewrites and deletes its file, so a caller
    /// whose session root must stay untouched between runs — a squad task
    /// bound to its durable workspace (WI 0106 §6a) — points this at a
    /// run-scoped directory instead.
    pub state_root: Option<std::path::PathBuf>,
}

impl WorkflowSpec {
    /// A spec for a session-rooted run of `workflow`.
    pub fn new(workflow: Workflow) -> Self {
        Self {
            invocation_id: None,
            project_run: None,
            workflow,
            work_item_context: None,
            state_root: None,
            ci_token: None,
        }
    }

    pub fn with_project_run(
        mut self,
        run: Option<crate::data::workflow_state::ProjectWorkflowRun>,
    ) -> Self {
        self.project_run = run;
        self
    }

    pub fn with_work_item_context(
        mut self,
        ctx: Option<crate::data::workflow_prompt_template::WorkItemContext>,
    ) -> Self {
        self.work_item_context = ctx;
        self
    }

    pub fn with_state_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.state_root = root;
        self
    }

    pub fn with_invocation_id(mut self, invocation_id: Option<uuid::Uuid>) -> Self {
        self.invocation_id = invocation_id;
        self
    }

    pub fn with_ci_token(mut self, token: Option<SecretString>) -> Self {
        self.ci_token = token;
        self
    }
}

/// The two Layer 2/3 collaborators a `WorkflowEngine` needs: somewhere to
/// report to and ask questions of, and something that turns a step into a
/// running agent.
pub struct WorkflowEngineDeps {
    pub frontend: Box<dyn WorkflowFrontend>,
    pub agent_factory: Box<dyn AgentExecutionFactory>,
}

pub struct WorkflowEngine {
    ci_token: Option<SecretString>,
    ci_destination: Option<String>,
    ci_refused_binaries: Vec<String>,
    redaction: RedactionSet,
    step_command_options: Vec<((PhaseKind, usize), StepCommandOptions)>,
    session: Session,
    workflow: Workflow,
    dag: WorkflowDag,
    state: WorkflowState,
    state_store: WorkflowStateStore,
    effective_config: EffectiveConfig,
    frontend: Box<dyn WorkflowFrontend>,
    agent_factory: std::sync::Arc<dyn AgentExecutionFactory>,
    /// Containers currently alive. The single-step path keeps exactly one
    /// entry (the focused step); the parallel path keeps up to `max_concurrent`.
    active_steps: Vec<ActiveParallelStep>,
    /// Resolved once at construction from `max_concurrent_steps()`.
    /// `None` means unlimited.
    max_concurrent: Option<usize>,
    current_step_name: Option<String>,
    last_launched_identity: Option<(AgentName, Option<String>)>,
    current_step_agent: Option<AgentName>,
    current_step_model: Option<String>,
    work_item_context: Option<crate::data::workflow_prompt_template::WorkItemContext>,
    workflow_context_permission: Option<OverlayPermission>,
    yolo: bool,
    non_interactive: bool,
    /// No teardown may run: an `abort_on_failure` step failed. A cancel
    /// clears it, so a cancelled run still tears down.
    abort_on_failure_triggered: bool,
    /// An agent could not be stopped and may still be changing the
    /// workspace: nothing else starts there, cancelled or not.
    agent_not_stopped: bool,
    /// The last save of `state` failed, so the checkpoint on disk is older.
    checkpoint_unsaved: bool,
    last_exit_info: Option<AgentExitInfo>,
    /// Automatic credential refresh/retry is permitted once per workflow step.
    /// Kept independently of an individual container slot so a relaunch cannot
    /// reset the guard.
    auth_retries_used: HashSet<String>,
    /// Steps the unattended failure path has already auto-retried once. Kept
    /// separate from `auth_retries_used` so a credential refresh and a failure
    /// retry cannot consume each other.
    auto_retried_steps: HashSet<String>,
    /// Source of `ActiveParallelStep::launch_id` for parallel launches.
    next_launch_id: u64,
    /// Copy for the follow-up questions a mid-group board choice raises,
    /// supplied by Layer 2. `None` means the engine cannot ask them, so the
    /// board does not offer restart, back or next while a group runs.
    parallel_group_prompts: Option<ParallelGroupPrompts>,
    engine_rx: Option<tokio::sync::mpsc::UnboundedReceiver<EngineRequest>>,
    /// Where to mirror this run's summary after every persist, so a session
    /// view can render the run without loading the state file (decision Q3,
    /// WI 0114 F-22). Set by the Layer 2 caller that owns the session handle;
    /// `None` for a run whose caller has no session to mirror into (the squad
    /// daemon's per-task runs, and every engine test).
    ///
    /// Layer 1 holds a Layer 0 `Session` either way — this is the *shared*
    /// handle rather than the engine's own clone, which is what makes the
    /// mirror visible to anyone else.
    session_mirror: Option<Arc<tokio::sync::RwLock<Session>>>,
    /// Monotonic time for decisions measured inside the engine (the
    /// `AgentError` output-settle window). [`crate::data::clock::system_clock`]
    /// unless a caller installs another with [`WorkflowEngine::with_clock`].
    clock: crate::data::clock::SharedClock,
    /// Fired by an external cancel request (the API's
    /// `POST /v1/worker/commands/{id}/cancel`). Never fired unless a caller installs
    /// one with [`WorkflowEngine::set_cancellation`].
    cancel: CancellationToken,
    // Declared last so active executions are dropped before this lease.
    _scratch_lease: std::fs::File,
}

impl WorkflowEngine {
    fn msg_info(&mut self, text: impl Into<String>) {
        self.frontend
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Info,
                text: text.into(),
            });
    }
    fn msg_warning(&mut self, text: impl Into<String>) {
        self.frontend
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: text.into(),
            });
    }
    fn msg_success(&mut self, text: impl Into<String>) {
        self.frontend
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Success,
                text: text.into(),
            });
    }
    fn msg_error(&mut self, text: impl Into<String>) {
        self.frontend
            .write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Error,
                text: text.into(),
            });
    }

    /// Persist a failed step container's buffered output to
    /// `~/.awman/logs/{workflow-id}-{step-name}-{container-name}.log` and point
    /// the user at the file. Called only when a step container exits non-zero
    /// on its own (awman did not kill it). Best-effort: a resolve/write failure
    /// downgrades to a warning rather than derailing the workflow.
    fn dump_container_failure_log(
        &mut self,
        step_name: &str,
        container_name: &str,
        tail: &OutputTail,
        exit_code: i32,
    ) {
        let reader = match tail.transcript_reader() {
            Ok(reader) => reader,
            Err(error) => {
                self.msg_warning(format!("could not read container transcript: {error}"));
                return;
            }
        };
        let mut contents =
            crate::engine::auth::redaction::RedactedReader::new(reader, self.redaction.clone());
        let paths = match crate::data::fs::WorkflowLogPaths::from_env(self.session.env()) {
            Ok(p) => p,
            Err(e) => {
                self.msg_warning(format!(
                    "Step '{step_name}' container '{container_name}' exited with code \
                     {exit_code}, but the log directory could not be resolved to save its \
                     output: {e}"
                ));
                return;
            }
        };
        match paths.write_container_log_from_reader(
            self.state.invocation_id,
            step_name,
            container_name,
            &mut contents,
        ) {
            Ok(path) => self.msg_error(format!(
                "Step '{step_name}' container '{container_name}' exited with code {exit_code}. \
                 Recent output saved to {}",
                path.display()
            )),
            Err(e) => self.msg_warning(format!(
                "Step '{step_name}' container '{container_name}' exited with code {exit_code}, \
                 but writing its output log failed: {e}"
            )),
        }
    }

    /// If a just-finished step container failed on its own (non-zero exit that
    /// awman did not cause) and a captured output tail exists, flush it to a
    /// failure log. Reads the slot for `step_name` if it is still present.
    fn maybe_dump_step_failure(&mut self, step_name: &str, exit_code: i32) {
        if exit_code == 0 {
            return;
        }
        let dump = self
            .active_steps
            .iter()
            .find(|s| s.step_name == step_name)
            .filter(|s| !s.awman_killed)
            .and_then(|s| {
                s.output_tail
                    .clone()
                    .map(|tail| (s.container_name.clone(), tail))
            });
        if let Some((container_name, tail)) = dump {
            self.dump_container_failure_log(step_name, &container_name, &tail, exit_code);
        }
    }

    /// Mark the focused (single-step) container as awman-killed so a subsequent
    /// non-zero exit is treated as expected and produces no failure log.
    fn mark_focused_killed(&mut self) {
        if let Some(s) = self.active_steps.first_mut() {
            s.awman_killed = true;
        }
    }

    /// Start a fresh run of `spec`, discarding any persisted state.
    pub fn new(
        session: &Session,
        spec: WorkflowSpec,
        deps: WorkflowEngineDeps,
    ) -> Result<Self, EngineError> {
        let WorkflowSpec {
            project_run,
            invocation_id,
            workflow,
            work_item_context,
            state_root,
            ci_token,
        } = spec;
        let dag = WorkflowDag::build(&workflow.steps).map_err(EngineError::Data)?;
        let workflow_hash = compute_workflow_hash(&workflow);
        let work_item_number = work_item_context.as_ref().and_then(|c| c.number);
        let mut state = WorkflowState::new(
            workflow_name_for(&workflow),
            &workflow.steps,
            workflow_hash,
            work_item_number,
        );
        state.project_run = project_run;
        state.work_item_snapshot = work_item_context
            .clone()
            .filter(|_| state.project_run.is_some());
        if let Some(invocation_id) = invocation_id {
            state.invocation_id = invocation_id;
        }
        if let Some(context) = &work_item_context {
            state.work_item_key = Some(context.key.clone());
            state.work_item_source_id = Some(context.source_id.clone());
            state.work_item_content_hash = Some(context.content_hash.clone());
        }
        Ok(Self::assemble(
            session,
            workflow,
            dag,
            state,
            state_store_for(session, state_root),
            work_item_context,
            deps,
        )?
        .with_ci_token(ci_token))
    }

    fn with_ci_token(mut self, token: Option<SecretString>) -> Self {
        self.set_ci_token(token);
        self
    }

    /// Replace the CI grant after a pre-teardown refresh. Keep both old and new
    /// credentials in the run's redaction set for buffered output.
    pub fn set_ci_token(&mut self, token: Option<SecretString>) {
        if let Some(secret) = &token {
            self.redaction.add(secret.clone());
        }
        self.ci_token = token;
    }
    pub fn set_ci_destination(&mut self, destination: Option<String>) {
        self.ci_destination = destination;
    }
    pub fn set_ci_host_binaries(&mut self, binaries: Vec<String>) {
        self.ci_refused_binaries = binaries;
    }

    pub fn set_redaction(&mut self, redaction: RedactionSet) {
        if let Some(token) = &self.ci_token {
            redaction.add(token.clone());
        }
        self.redaction = redaction;
    }

    /// Accepts a map or a sequence; PhaseKind need not gain data-layer Hash semantics.
    pub fn set_phase_step_command_options(
        &mut self,
        options: impl IntoIterator<Item = ((PhaseKind, usize), StepCommandOptions)>,
    ) {
        self.step_command_options = options.into_iter().collect();
    }

    /// An agent could not be stopped and may still be changing the workspace.
    pub fn agent_not_stopped(&self) -> bool {
        self.agent_not_stopped
    }

    pub fn abort_on_failure_triggered(&self) -> bool {
        self.abort_on_failure_triggered || self.agent_not_stopped
    }

    /// The resolved per-workflow concurrency cap (`None` = unlimited). Resolved
    /// once at construction from `max_concurrent_steps()`. Frontends
    /// read this to size the Workflow Overview / parallel UX.
    pub fn max_concurrent(&self) -> Option<usize> {
        self.max_concurrent
    }

    pub fn set_yolo(&mut self, yolo: bool) {
        self.yolo = yolo;
    }

    /// Explicit unattended execution bypasses final review even on a frontend
    /// that normally supports interaction.
    pub fn set_non_interactive(&mut self, non_interactive: bool) {
        self.non_interactive = non_interactive;
    }

    /// Whether a person attends this run and can answer a control board.
    fn attended(&self) -> bool {
        !self.non_interactive && self.frontend.supports_interactive_recovery()
    }

    fn requires_final_review(&self) -> bool {
        self.attended()
    }

    fn is_final_review_step(&self, name: &str) -> bool {
        self.requires_final_review()
            && self
                .workflow
                .steps
                .iter()
                .all(|step| step.name == name || self.state.completed_steps.contains(&step.name))
    }

    /// Install the Layer 2 copy for the questions asked about a running
    /// parallel group (restart scope, which agent, cancel the group).
    pub fn set_parallel_group_prompts(&mut self, prompts: ParallelGroupPrompts) {
        self.parallel_group_prompts = Some(prompts);
    }

    /// Override the active workflow-context overlay permission after the command
    /// layer has merged config/env/CLI/workflow overlay sources.
    pub fn set_workflow_context_permission(&mut self, permission: Option<OverlayPermission>) {
        self.workflow_context_permission = permission;
    }

    /// The focused step's live execution (the single running step, or the first
    /// parallel slot). `None` while a wait future owns it or between
    /// launch/finalize.
    fn focused_execution(&self) -> Option<&AgentExecution> {
        self.active_steps.first().and_then(|s| s.execution.as_ref())
    }

    /// Put an execution back into the focused slot after its wait future
    /// resolves (single-step path).
    fn set_focused_execution(&mut self, exec: AgentExecution) {
        if let Some(s) = self.active_steps.first_mut() {
            s.execution = Some(exec);
        }
    }

    /// Move the focused slot's execution out (single-step path spawns a wait
    /// task that owns it).
    fn take_focused_execution(&mut self) -> Option<AgentExecution> {
        self.active_steps
            .first_mut()
            .and_then(|s| s.execution.take())
    }

    /// Resume `spec` from persisted state. Calls `confirm_resume` on the
    /// frontend if the workflow hash has drifted.
    ///
    /// `WorkflowSpec::state_root` says where the state file lives; `None`
    /// keeps it under the session's git root, the same place `exec workflow`
    /// has always kept it. (`resume_with_state_root` is gone — the root is a
    /// field of the spec now, F-34.)
    pub async fn resume(
        session: &Session,
        spec: WorkflowSpec,
        deps: WorkflowEngineDeps,
    ) -> Result<Self, EngineError> {
        let WorkflowSpec {
            project_run,
            invocation_id,
            workflow,
            work_item_context,
            state_root,
            ci_token,
        } = spec;
        let WorkflowEngineDeps {
            mut frontend,
            agent_factory,
        } = deps;
        let dag = WorkflowDag::build(&workflow.steps).map_err(EngineError::Data)?;
        let store = state_store_for(session, state_root);
        let workflow_name = workflow_name_for(&workflow);
        let work_item_number = work_item_context.as_ref().and_then(|c| c.number);
        let saved = store.load_for_key(
            work_item_context.as_ref().map(|c| c.key.as_str()),
            &workflow_name,
        )?;

        let workflow_hash = compute_workflow_hash(&workflow);
        let fresh_work_item_design = saved.is_none();
        let mut state = match saved {
            Some(saved) => {
                match (&project_run, &saved.project_run) {
                    (Some(current), Some(previous)) => current.validate_saved(previous)?,
                    (None, None) if session.project().is_none() => {}
                    _ => return Err(EngineError::WorkflowResumeIncompatible(
                        "saved project admission is missing or differs; start a fresh workflow run"
                            .into(),
                    )),
                }
                if let Some(context) = &work_item_context {
                    context.validate_saved_identity(&saved)?;
                    // The design hash intentionally describes the item that
                    // generated the workflow. An explicit review can admit a
                    // newer execution snapshot without redesigning it. Retry
                    // and cancellation recovery must compare that snapshot,
                    // or they would reject the content already reviewed.
                    let admitted_content_hash = saved
                        .work_item_snapshot
                        .as_ref()
                        .map(|item| item.content_hash.as_str())
                        .or(saved.work_item_content_hash.as_deref());
                    if project_run.is_some()
                        && admitted_content_hash != Some(context.content_hash.as_str())
                        && !frontend.supports_interactive_recovery()
                    {
                        return Err(EngineError::WorkflowResumeIncompatible("work item content changed since the saved run; an interactive review or a fresh run is required".into()));
                    }
                } else if saved.work_item_source_id.is_some()
                    || saved.work_item_key.is_some()
                    || saved.work_item.is_some()
                {
                    return Err(EngineError::WorkflowResumeIncompatible(
                        "saved workflow belongs to a different work item".into(),
                    ));
                }
                if saved.schema_version > WORKFLOW_STATE_SCHEMA_VERSION {
                    return Err(EngineError::UnsupportedWorkflowSchemaVersion {
                        found: saved.schema_version,
                        supported: WORKFLOW_STATE_SCHEMA_VERSION,
                    });
                }
                if saved.workflow_hash != workflow_hash {
                    if project_run.is_some() && !frontend.supports_interactive_recovery() {
                        return Err(EngineError::WorkflowResumeIncompatible("project workflow or repository mount selection changed; an interactive review or a fresh run is required".into()));
                    }
                    let mismatch = ResumeMismatch {
                        workflow_name: workflow_name.clone(),
                        saved_hash: saved.workflow_hash.clone(),
                        current_hash: workflow_hash.clone(),
                        message: "workflow source has changed since the saved run".into(),
                    };
                    if !frontend.confirm_resume(&mismatch)? {
                        return Err(EngineError::WorkflowResumeIncompatible(
                            "user declined to resume against drifted workflow".into(),
                        ));
                    }
                }
                saved
            }
            None => WorkflowState::new(
                workflow_name,
                &workflow.steps,
                workflow_hash,
                work_item_number,
            ),
        };
        state.project_run = project_run;
        state.work_item_snapshot = work_item_context
            .clone()
            .filter(|_| state.project_run.is_some());

        if fresh_work_item_design {
            if let Some(invocation_id) = invocation_id {
                state.invocation_id = invocation_id;
            }
        }
        if let Some(context) = &work_item_context {
            state.work_item_key = Some(context.key.clone());
            state.work_item_source_id = Some(context.source_id.clone());
            if fresh_work_item_design {
                state.work_item_content_hash = Some(context.content_hash.clone());
            }
        }

        // Drop step entries the workflow no longer defines. A saved state is
        // matched to the workflow by hash, and the user may have accepted the
        // drift prompt above against a file that since lost or renamed a step.
        // Such an entry can never be launched — `next_ready` reads the DAG, not
        // `step_states` — but `is_complete()` reads `step_states`, so leaving a
        // non-terminal orphan behind means the run can never finish: it would
        // end on "no ready steps remaining" instead. Pruning is safe because
        // the DAG is the only thing that decides what actually runs.
        let orphans = state.retain_steps_in(&dag);
        // Accepted definition drift may add or reorder steps. The ordered
        // definition, including newly pending entries, is the index authority.
        state.steps = workflow
            .steps
            .iter()
            .map(|step| crate::data::workflow_state::WorkflowStepInfo {
                name: step.name.clone(),
                depends_on: step.depends_on.clone(),
                agent: step.agent.clone(),
                model: step.model.clone(),
            })
            .collect();
        for step in &state.steps {
            state
                .step_states
                .entry(step.name.clone())
                .or_insert(StepState::Pending);
        }
        if !orphans.is_empty() {
            frontend.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: format!(
                    "The saved run has steps this workflow no longer defines: {}. Dropping them.",
                    orphans.join(", "),
                ),
            });
        }

        let interrupted = state.interrupted_running_steps();
        if !interrupted.is_empty() {
            frontend.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: format!(
                    "Interrupted steps detected (prior crash?): {}. Resetting to Pending.",
                    interrupted.join(", "),
                ),
            });
            for name in &interrupted {
                state.set_status(name, StepState::Pending);
            }
        }

        // Steps the saved run left `Failed` or `Cancelled` are reset the same
        // way, for the same reason: they are terminal but not *done*.
        //
        // A run that ended on a failure — or was aborted, which cancels every
        // remaining step — saves a state in which every step is terminal.
        // `is_complete()` reads that as finished, so resuming it without this
        // reset would report instant success and run nothing (WI-0115 §2).
        // Succeeded and Skipped steps are untouched, so a resume still picks up
        // where the previous run genuinely got to.
        let unrecovered = state.unrecovered_steps();
        if !unrecovered.is_empty() {
            frontend.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: format!(
                    "Previous run left these steps unfinished: {}. Resetting to Pending.",
                    unrecovered.join(", "),
                ),
            });
            for name in &unrecovered {
                state.set_status(name, StepState::Pending);
            }
        }

        Ok(Self::assemble(
            session,
            workflow,
            dag,
            state,
            store,
            work_item_context,
            WorkflowEngineDeps {
                frontend,
                agent_factory,
            },
        )?
        .with_ci_token(ci_token))
    }

    /// The struct literal `new` and `resume` share. Both had their own copy
    /// before F-34, and a field added to one could silently miss the other.
    fn assemble(
        session: &Session,
        workflow: Workflow,
        dag: WorkflowDag,
        state: WorkflowState,
        state_store: WorkflowStateStore,
        work_item_context: Option<crate::data::workflow_prompt_template::WorkItemContext>,
        deps: WorkflowEngineDeps,
    ) -> Result<Self, EngineError> {
        let scratch_lease =
            crate::data::fs::context_dirs::ContextDirResolver::from_env(session.env())
                .and_then(|resolver| resolver.workflow_lease(state.invocation_id))
                .map_err(|error| {
                    tracing::warn!(%error, "workflow scratch lease is unavailable");
                    if crate::data::storage_full::is_storage_full(&error) {
                        return EngineError::Data(error);
                    }
                    EngineError::Data(crate::data::error::DataError::Other(
                        "workflow scratch is unavailable".into(),
                    ))
                })?;
        record_run_location(session, &state, &state_store);
        let WorkflowEngineDeps {
            mut frontend,
            agent_factory,
        } = deps;
        let workflow_context_permission =
            workflow_context_permission_from_overlay_strings(workflow.overlays.as_deref());
        let effective_config = session.effective_config();
        let max_concurrent = effective_config.max_concurrent_steps();
        tracing::debug!(
            ?max_concurrent,
            "workflow_engine resolved max_concurrent_agents"
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        frontend.attach_engine(EngineHandles::requests(tx));
        Ok(Self {
            session: session.clone(),
            ci_token: None,
            ci_destination: None,
            ci_refused_binaries: vec![],
            redaction: RedactionSet::new(),
            step_command_options: Vec::new(),
            workflow,
            dag,
            state,
            state_store,
            effective_config,
            frontend,
            agent_factory: agent_factory.into(),
            active_steps: Vec::new(),
            max_concurrent,
            current_step_name: None,
            last_launched_identity: None,
            current_step_agent: None,
            current_step_model: None,
            work_item_context,
            workflow_context_permission,
            yolo: false,
            non_interactive: false,
            abort_on_failure_triggered: false,
            agent_not_stopped: false,
            checkpoint_unsaved: false,
            last_exit_info: None,
            auth_retries_used: HashSet::new(),
            auto_retried_steps: HashSet::new(),
            next_launch_id: 0,
            parallel_group_prompts: None,
            engine_rx: Some(rx),
            session_mirror: None,
            clock: crate::data::clock::system_clock(),
            cancel: CancellationToken::new(),
            _scratch_lease: scratch_lease,
        })
    }

    /// Use `clock` for time the engine measures itself (default: the system
    /// clock). Tests pass a `ManualClock` to step over the settle window.
    pub fn with_clock(mut self, clock: crate::data::clock::SharedClock) -> Self {
        self.clock = clock;
        self
    }

    /// Mirror this run's summary into `session`'s `SessionState` after every
    /// persist. See [`WorkflowEngine::session_mirror`].
    pub fn mirror_into_session(mut self, session: Arc<tokio::sync::RwLock<Session>>) -> Self {
        self.session_mirror = Some(session);
        self
    }

    pub fn state(&self) -> &WorkflowState {
        &self.state
    }

    /// Observe `token`: once it fires the run stops at the next observation
    /// point with [`WorkflowOutcome::Cancelled`] (see [`WorkflowEngine::cancel_run`]).
    pub fn set_cancellation(&mut self, token: CancellationToken) {
        self.cancel = token;
    }

    pub fn cancel_requested(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Stop every live container, mark every unfinished step `Cancelled`, stamp
    /// `state.cancelled_at`, persist, report `WorkflowOutcome::Cancelled`.
    ///
    /// Like `handle_abort` but reported as a cancel, and it never sets
    /// `abort_on_failure_triggered`, so the command layer still runs teardown
    /// in its cancelled mode. Idempotent: a second call finds no live
    /// containers and only re-reports.
    pub async fn cancel_run(&mut self) -> Result<WorkflowOutcome, EngineError> {
        self.stop_active_steps(None).await;
        self.active_steps.clear();
        self.abort_on_failure_triggered = false;
        self.msg_warning("Workflow cancelled");
        for s in &self.workflow.steps {
            if !self.state.completed_steps.contains(&s.name) {
                self.state.set_status(&s.name, StepState::Cancelled);
            }
        }
        if self.state.cancelled_at.is_none() {
            self.state.cancelled_at = Some(chrono::Utc::now());
        }
        // The run is over whether or not that can be recorded.
        if let Err(error) = self.persist() {
            let error = self.redaction.redact(&error.to_string());
            self.msg_warning(format!("cancel: the workflow state was not saved: {error}"));
        }
        let outcome = WorkflowOutcome::Cancelled;
        self.frontend.report_workflow_completed(&outcome);
        Ok(outcome)
    }

    /// Stop the container of `step`, or of every active step, ending its
    /// countdown. The slots stay for the caller to finalise or drop. One
    /// result per stopped slot, in slot order.
    async fn stop_active_steps(&mut self, step: Option<&str>) -> Vec<Result<(), EngineError>> {
        let mut agents = Vec::new();
        for slot in &mut self.active_steps {
            if step.is_some_and(|name| name != slot.step_name) {
                continue;
            }
            // Marked before the stop, so the exit it causes is an expected
            // kill and writes no failure log.
            slot.awman_killed = true;
            if slot.yolo_deadline.take().is_some() {
                self.frontend
                    .parallel_step_yolo_countdown_finished(&slot.step_name);
            }
            agents.push((
                format!("step '{}'", slot.step_name),
                slot.handle.clone(),
                slot.cancel_handle.take(),
            ));
        }
        self.stop_agents(agents).await
    }

    /// Stop `agents` (what each is, its handle and its interrupt) at the same
    /// time, by the factory's one stop sequence. Each failure is shown to the
    /// user and returned: that agent may still be changing the workspace, so
    /// the caller must not start anything else there.
    async fn stop_agents(
        &mut self,
        agents: Vec<(String, AgentHandle, Option<CancelHandle>)>,
    ) -> Vec<Result<(), EngineError>> {
        let factory = &self.agent_factory;
        let (labels, stops): (Vec<_>, Vec<_>) = agents
            .into_iter()
            .map(|(what, handle, interrupt)| {
                (format!("{what} ({})", handle.name), async move {
                    factory.stop_agent(&handle, interrupt).await
                })
            })
            .unzip();
        let results = futures_util::future::join_all(stops).await;
        let cancelled = self.cancel_requested();
        for (label, result) in labels.iter().zip(&results) {
            if let Err(e) = result {
                let error = self.redaction.redact(&e.to_string());
                let prefix = if cancelled { "cancel: " } else { "" };
                self.msg_warning(format!(
                    "{prefix}stopping {label} failed; it may still be running: {error}"
                ));
                self.agent_not_stopped = true;
            }
        }
        results
    }

    /// Drive every step until the workflow finishes, the user pauses, or a
    /// step fails terminally. When the run's state can no longer be saved, or
    /// the disk is full, the run ends with that error and no container left.
    pub async fn run_to_completion(&mut self) -> Result<WorkflowOutcome, EngineError> {
        let result = self.drive_to_completion().await;
        if let Err(error) = &result {
            if self.checkpoint_unsaved || error.is_storage_full() {
                self.end_unsaved_run(error).await;
            }
        }
        result
    }

    /// `error` ends the run early: stop what still runs and record why. The
    /// save is tried once more, because stopping may have freed some space; if
    /// it fails too, the last good checkpoint is what a resume starts from.
    async fn end_unsaved_run(&mut self, error: &EngineError) {
        self.stop_active_steps(None).await;
        self.active_steps.clear();
        let reason = self.redaction.redact(&format!("step stopped: {error}"));
        for step in self.workflow.steps.clone() {
            if !matches!(
                self.state.status_of(&step.name),
                Some(StepState::Running { .. })
            ) {
                continue;
            }
            self.state.set_status(
                &step.name,
                StepState::Failed {
                    exit_code: -1,
                    error_message: Some(reason.clone()),
                },
            );
            self.frontend
                .report_step_status(&step, WorkflowStepStatus::Failed { exit_code: -1 });
        }
        if let Err(save_error) = self.persist() {
            tracing::error!(error = %self.redaction.redact(&save_error.to_string()),
                "could not save the state of a workflow that ended early");
        }
    }

    async fn drive_to_completion(&mut self) -> Result<WorkflowOutcome, EngineError> {
        let completed_count = self.state.completed_steps.len();
        let total_count = self.workflow.steps.len();
        if completed_count > 0 {
            self.msg_info(format!(
                "Resuming workflow '{}' ({}/{} steps completed)",
                self.state.workflow_name, completed_count, total_count,
            ));
        } else {
            self.msg_info(format!(
                "Starting workflow '{}' ({} steps)",
                self.state.workflow_name, total_count,
            ));
        }

        let initial_progress = self.workflow_progress_info();
        self.frontend.report_workflow_progress(&initial_progress);

        loop {
            if self.cancel_requested() {
                return self.cancel_run().await;
            }
            if self.state.is_complete() && self.requires_final_review() {
                match self.review_completed_workflow().await? {
                    IterationOutcome::Ended(outcome) => return Ok(outcome),
                    IterationOutcome::Continue => continue,
                }
            }
            if self.state.is_complete() {
                let progress = self.workflow_progress_info();
                self.frontend.report_workflow_progress(&progress);
                self.msg_success(format!(
                    "Workflow '{}' completed successfully",
                    self.state.workflow_name,
                ));
                let outcome = WorkflowOutcome::Completed;
                self.frontend.report_workflow_completed(&outcome);
                return Ok(outcome);
            }

            // Determine the current parallel group: every step whose
            // dependencies are already satisfied (source-file order). A cap
            // of 1 uses the single-step path except for the interactive final
            // group, whose members must stay alive together for review.
            let ready = self.next_ready_steps()?;
            let final_review_group = self.is_final_review_group(&ready);
            let use_parallel =
                ready.len() > 1 && (self.max_concurrent != Some(1) || final_review_group);

            if use_parallel {
                let group = match self.run_parallel_group(ready).await {
                    Ok(group) => group,
                    Err(error) => {
                        // The members' waits are gone, so nobody else would
                        // stop a container that still runs.
                        self.close_failed_parallel_group().await;
                        return Err(error);
                    }
                };
                match group {
                    GroupOutcome::Ended(wo) => return Ok(wo),
                    GroupOutcome::Rewound => continue,
                    GroupOutcome::Drained { failed } => {
                        // One board (or one unattended retry) per failed step,
                        // in exit order. Recovering the first failure must not
                        // leave its peers to be silently relaunched.
                        for (name, exit_code) in failed {
                            match self.handle_group_step_failure(&name, exit_code).await? {
                                IterationOutcome::Continue => {}
                                IterationOutcome::Ended(wo) => return Ok(wo),
                            }
                        }
                        continue;
                    }
                }
            }

            match self.run_single_step_iteration().await? {
                IterationOutcome::Continue => continue,
                IterationOutcome::Ended(wo) => return Ok(wo),
            }
        }
    }
}

/// Container path where the failure file is visible when a writable
/// `context(workflow)` overlay is active (already mounted read-write).
const PHASE_FAILURE_OVERLAY_CONTAINER_PATH: &str = "/awman/context/workflow";
/// Container path for the one-off read-only remediation mount used when no
/// writable `context(workflow)` overlay is active.
const PHASE_FAILURE_EPHEMERAL_CONTAINER_PATH: &str = "/awman/remediation";
/// Per-stream truncation cap (~100 KB). Only the tail is retained since the
/// most recent output is the most relevant to a failure.
const TEARDOWN_STREAM_TRUNCATE_BYTES: usize = 100 * 1024;

/// What a whole shell phase did: whether an `abort_on_failure` step stopped
/// it, and whether any step failed at all.
///
/// This was teardown's `(bool, bool)` return before F-34 — setup returned
/// `Result<(), _>` and signalled an abort with an `Err`. One phase runner,
/// one outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhaseOutcome {
    /// An `abort_on_failure` step failed and stopped the phase.
    pub aborted: bool,
    /// At least one step failed, whether or not it aborted the phase.
    pub any_failed: bool,
    /// A secondary repository's explicit publication failed or was declined.
    /// Outcomes are per binding: it never counts as `any_failed`, never aborts
    /// the phase and never changes the primary's finalization; the repository
    /// summary reports it.
    pub secondary_publication_failed: bool,
    /// An external cancel stopped the phase, or it ran in cancelled mode
    /// ([`WorkflowEngine::run_teardown_cancelled`]).
    pub cancelled: bool,
}

/// How `run_phase_with` runs one phase: the public `run_phase` and
/// `run_teardown_cancelled` differ only in these.
#[derive(Debug, Clone, Default)]
struct PhaseRunOptions {
    /// Keep completed teardown entries when recovering an interrupted cancel.
    resume: bool,
    /// Per step: record it `Skipped` instead of running it. Missing entries
    /// run.
    skip: Vec<bool>,
    /// Whether a failed step may launch its `on_failure` agent.
    allow_remediation: bool,
    /// Whether a cancel stops the phase before its next step.
    observe_cancel: bool,
}

/// The setup/teardown step a phase container is being asked for. Handed to
/// the caller's per-step container factory so it can say which step a
/// container runs (for example, to title a foreground container) without
/// re-deriving the engine's step description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseStepRef {
    pub kind: PhaseKind,
    /// Position of the step within its phase.
    pub index: usize,
    /// The step's description, with work-item variables substituted — the
    /// same string `on_phase_step_started` carried.
    pub description: String,
}

/// One agent run outside the step DAG: an `on_failure` remediation, or the
/// merge-fix agent after a failed worktree merge-back. The prompt is final
/// (already rendered).
#[derive(Debug, Clone)]
pub struct RemediationAgentSpec {
    /// Shown in countdown and log lines, e.g. `on_failure: <step>` or
    /// `merge-fix: <branch>`.
    pub label: String,
    pub prompt: String,
    pub agent: AgentName,
    pub model: Option<String>,
    /// Extra `host:container[:ro]` overlays for this run only.
    pub extra_overlays: Option<Vec<String>>,
    /// Engine-authored mounts retained outside user overlay parsing.
    pub command_mounts: Vec<crate::data::config::overlays::DirectorySpec>,
    /// Named projects: the working-directory repository of the entry being
    /// repaired (`None` = the primary). An `on_failure` agent gets exactly the
    /// scope of its entry, never more.
    pub repo: Option<String>,
    /// Named projects: the repositories mounted for that entry (`None` = all).
    pub repos: Option<Vec<String>>,
}

/// Why [`WorkflowEngine::run_remediation_agent`] produced no exit code.
#[derive(Debug, thiserror::Error)]
pub enum RemediationAgentError {
    /// The agent factory could not build or start the container.
    #[error("failed to launch agent: {0}")]
    Launch(EngineError),
    /// The container started but waiting on it failed.
    #[error("agent execution error: {0}")]
    Execution(EngineError),
}

/// Outcome of one phase shell step: whether it failed, the command's exit
/// code when it ran to one, plus the captured stdout/stderr (populated on
/// failure, fed to the remediation agent's failure file). Kept deliberately
/// narrow rather than storing a full `ExecOutput` in `PhaseStepStatus`.
struct PhaseStepOutcome {
    failed: bool,
    /// `None` when the step failed without a command exit code: the
    /// container could not start, or a native `poll_ci` step failed.
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    /// Names of the CI jobs a failed `poll_ci` saw fail, for the fix commit
    /// message. Empty for every other step.
    ci_failed_jobs: Vec<String>,
    full_transcript: Option<std::path::PathBuf>,
}

/// Exit code reported for a phase step that failed without one of its own
/// (see [`PhaseStepOutcome::exit_code`]).
const PHASE_STEP_FAILED_WITHOUT_EXIT_CODE: i32 = 1;

impl PhaseStepOutcome {
    fn succeeded() -> Self {
        Self {
            failed: false,
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            ci_failed_jobs: Vec::new(),
            full_transcript: None,
        }
    }

    fn failed(stdout: String, stderr: String) -> Self {
        Self {
            failed: true,
            exit_code: None,
            stdout,
            stderr,
            ci_failed_jobs: Vec::new(),
            full_transcript: None,
        }
    }

    fn exited(exit_code: i32, stdout: String, stderr: String) -> Self {
        Self {
            failed: true,
            exit_code: Some(exit_code),
            stdout,
            stderr,
            ci_failed_jobs: Vec::new(),
            full_transcript: None,
        }
    }

    /// The exit code to report for a failed step.
    fn reported_exit_code(&self) -> i32 {
        self.exit_code
            .unwrap_or(PHASE_STEP_FAILED_WITHOUT_EXIT_CODE)
    }
}

/// The captured output of a failed phase command, passed into
/// `launch_on_failure_agent` so it can materialize the remediation failure
/// file. Carries the phase so the file is named for it — setup and teardown
/// share one run directory and may declare steps with the same name.
struct PhaseFailureContext<'a> {
    kind: PhaseKind,
    step_name: &'a str,
    stdout: &'a str,
    stderr: &'a str,
    full_transcript: Option<&'a std::path::Path>,
}

/// Resolved artifacts after successfully writing the phase-failure file.
struct PhaseFailureArtifacts {
    /// Container path of the directory holding the file.
    container_path: &'static str,
    /// The written file's name (`<setup|teardown>-failure-<sanitized>.txt`).
    filename: String,
    /// Which phase the failed step belongs to, for the prompt preamble.
    kind: PhaseKind,
    /// The original (unsanitized) step name, for the prompt preamble.
    step_name: String,
    /// A one-off `host:container:ro` overlay to add to the synthetic step, or
    /// `None` when the writable `context(workflow)` overlay already mounts it.
    extra_overlay: Option<crate::data::config::overlays::DirectorySpec>,
}

impl PhaseFailureArtifacts {
    /// Prepend the fixed system-prompt preamble pointing the agent at the
    /// failure file to the user's remediation prompt.
    fn prepend_preamble(&self, user_prompt: &str) -> String {
        format!(
            "The full output (stdout and stderr) of the failed {phase} step \"{step}\" has been\n\
             written to {path}/{file}.\n\
             Read that file first to understand the failure before attempting a fix.\n\
             \n\
             ---\n\
             \n\
             {user_prompt}",
            phase = self.kind.label(),
            step = self.step_name,
            path = self.container_path,
            file = self.filename,
        )
    }
}

fn workflow_context_permission_from_overlay_strings(
    overlays: Option<&[String]>,
) -> Option<OverlayPermission> {
    let overlays = overlays?;
    for entry in overlays {
        for token in entry.split(',') {
            let token = token.trim();
            let Some(inner) = token
                .strip_prefix("context(")
                .and_then(|s| s.strip_suffix(')'))
            else {
                continue;
            };
            let mut parts = inner.splitn(2, ':');
            let scope = parts.next().unwrap_or("").trim();
            if scope != "workflow" {
                continue;
            }
            return match parts.next().map(str::trim).unwrap_or("rw") {
                "ro" => Some(OverlayPermission::ReadOnly),
                _ => Some(OverlayPermission::ReadWrite),
            };
        }
    }
    None
}

/// Sanitize a step name into a safe filename component: non-alphanumeric
/// characters (including `/`, `\`, `..`, spaces, and shell metacharacters)
/// become `-`, and the result is truncated to 64 characters.
fn sanitize_step_name_for_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    out.truncate(64);
    if out.is_empty() {
        out.push_str("step");
    }
    out
}

/// Retain the last [`TEARDOWN_STREAM_TRUNCATE_BYTES`] of a stream, prefixing a
/// truncation notice when content was dropped. Truncation respects UTF-8
/// character boundaries.
fn truncate_stream(content: &str) -> String {
    if content.len() <= TEARDOWN_STREAM_TRUNCATE_BYTES {
        return content.to_string();
    }
    let start = content.len() - TEARDOWN_STREAM_TRUNCATE_BYTES;
    // Advance to the next char boundary so we never slice mid-codepoint.
    let start = (start..content.len())
        .find(|&i| content.is_char_boundary(i))
        .unwrap_or(content.len());
    format!(
        "[... output truncated, showing last {} KB ...]\n{}",
        TEARDOWN_STREAM_TRUNCATE_BYTES / 1024,
        &content[start..]
    )
}

/// Format the teardown-failure file body in the fixed Feature B layout,
/// substituting `(empty)` for blank streams and truncating oversized output.
fn format_phase_failure_file(step_name: &str, stdout: &str, stderr: &str) -> String {
    let render = |s: &str| -> String {
        if s.is_empty() {
            "(empty)".to_string()
        } else {
            truncate_stream(s)
        }
    };
    format!(
        "=== FAILED COMMAND: {step_name} ===\n\
         \n\
         --- STDOUT ---\n\
         {stdout}\n\
         \n\
         --- STDERR ---\n\
         {stderr}\n",
        step_name = step_name,
        stdout = render(stdout),
        stderr = render(stderr),
    )
}

/// The state store for a run: rooted at `state_root` when the caller named
/// one, otherwise at the session's git root.
fn state_store_for(
    session: &Session,
    state_root: Option<std::path::PathBuf>,
) -> WorkflowStateStore {
    match state_root {
        Some(root) => WorkflowStateStore::at_git_root(root),
        None => WorkflowStateStore::new(session),
    }
}
/// Hash a workflow's steps + title to detect drift.
fn compute_workflow_hash(workflow: &Workflow) -> String {
    let json = serde_json::to_string(workflow).unwrap_or_default();
    let h = ring::digest::digest(&ring::digest::SHA256, json.as_bytes());
    let mut s = String::with_capacity(64);
    for b in h.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn workflow_name_for(workflow: &Workflow) -> String {
    workflow.title.as_deref().unwrap_or("workflow").to_string()
}

/// Remember where this run keeps its state, so `awman clean` can later tell a
/// finished or abandoned run's scratch from a resumable one. Without a record
/// the scratch is only ever kept, so a failure does not stop the run.
fn record_run_location(session: &Session, state: &WorkflowState, store: &WorkflowStateStore) {
    use crate::data::context::WorkflowRunRecord;
    let recorded = store.path_for(state).and_then(|path| {
        crate::data::fs::context_dirs::ContextDirResolver::from_env(session.env())?
            .record_workflow_run(&WorkflowRunRecord::new(
                state.invocation_id,
                store.git_root().to_path_buf(),
                path,
            ))
    });
    if let Err(error) = recorded {
        tracing::warn!(%error, "could not record where the workflow run keeps its state");
    }
}

#[cfg(test)]
mod contracts;
