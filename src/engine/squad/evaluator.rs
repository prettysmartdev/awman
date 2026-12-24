//! The task-evaluation delegation seam.
//!
//! [`TaskEvaluator`] is defined here, at Layer 1, but implemented at
//! Layer 2 (`command::commands::squad::LocalTaskEvaluator`). This is the
//! same pattern `WorkflowEngine` uses to reach higher layers: a lower layer
//! that needs a higher layer's capability accepts a trait the higher layer
//! provides, rather than importing it directly (grand-architecture Tenet 1).
//!
//! The scheduler owns the run's lifecycle in the store — it writes the
//! `squad_runs` row before calling [`TaskEvaluator::evaluate`] and records
//! the terminal status afterwards. The evaluator therefore never touches the
//! store; it is a pure function from an [`EvaluationRequest`] to an
//! [`EvaluationOutcome`], which keeps Layer-1 store ownership intact and makes
//! the scheduler trivially testable against a mocked evaluator.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::data::fs::{RunId, Task};

/// The evaluator's one write-back into the run row, called the moment the
/// generated workflow starts executing.
///
/// The scheduler still owns the run's lifecycle; this narrow seam exists only so
/// the daemon's `GET /v1/tasks/{name}/workflow` route can read a live
/// workflow's state while the run is still in flight, instead of waiting for the
/// terminal `finish_run`.
pub trait RunProgress: Send + Sync {
    /// The workflow validated and is about to run. `state_path` is the engine's
    /// own `WorkflowStateStore` file for it — never a re-derived filename.
    fn workflow_started(&self, run_id: &RunId, workflow_path: &Path, state_path: &Path);

    /// The evaluator has resolved which agent and model this run's leader
    /// will use. Reported rather than re-derived: before F-46 the scheduler
    /// re-parsed `defaultLeader` (`agent::model`) and `agentsToModels`
    /// itself, duplicating a Layer 2 policy it could only approximate.
    ///
    /// Default no-op: a caller with no run row to update ignores it.
    fn leader_resolved(&self, _task: &str, _agent: &str, _model: Option<&str>) {}

    /// Image preparation for a directory task's run (WI 0105). See
    /// [`ImagePreparationEvent`] for exactly when each event is sent.
    ///
    /// Default no-op: a caller with no run row to update ignores it.
    fn image_preparation(&self, _run_id: &RunId, _event: ImagePreparationEvent) {}
}

/// What a run's image preparation reports through
/// [`RunProgress::image_preparation`].
///
/// * `BuildStarted` — an actual build of `image` is starting: the build lease
///   is held and the image was re-inspected under it and still needs
///   building. Never sent for a reused image, nor while only waiting for
///   another process's lease (that process's build is reused afterwards).
/// * `Stale` — a refresh of `image` failed and the previously installed
///   image is kept for this run (the WI 0163 fallback). It is never fresh.
/// * `PreparationFinished` — sent exactly once per preparation that began,
///   after the last build, on success, failure and cancellation alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImagePreparationEvent {
    BuildStarted { image: String },
    Stale { image: String, reason: String },
    PreparationFinished,
}

/// A `RunProgress` that records nothing. Used by tests and by any caller with no
/// run row to update.
pub struct NoRunProgress;

impl RunProgress for NoRunProgress {
    fn workflow_started(&self, _run_id: &RunId, _workflow_path: &Path, _state_path: &Path) {}
}

/// Everything the Layer-2 evaluator needs to evaluate one due task.
///
/// `guidance` is read from the squad config *at the top of the tick that
/// produced this request*, so a config edit takes effect on the next tick
/// without a daemon restart. The evaluator uses the captured task file when
/// assembling the task's session and resolving its leader and pool.
pub struct EvaluationRequest {
    /// The due task, exactly as selected by `due_for_evaluation`.
    pub task: Task,
    /// Task file captured with the definition under the definition lock.
    pub task_config: Box<crate::data::config::ConfigFile>,
    /// The run row the scheduler already opened for this evaluation.
    pub run_id: RunId,
    /// The task's persistent context directory
    /// (`<squad_root>/tasks/<name>/workspace`), resolved and validated by the
    /// scheduler. The launcher seeds it; the leader writes `workflow.toml` here.
    pub task_dir: PathBuf,
    /// Per-run directory for container output. The scheduler creates it
    /// synchronously after reserving `run_id`, before it dispatches this
    /// evaluation. Each container writes `<container-name>.log` beneath it.
    pub run_log_dir: PathBuf,
    /// `workflows.dynamic.guidance` (the global file's, then the task's),
    /// always additive to the leader prompt, never overridden by a task.
    pub guidance: Option<Vec<String>>,
    /// Where the evaluator reports that the generated workflow has started.
    pub progress: Arc<dyn RunProgress>,
    /// Shared cancellation token for the evaluation and its workflow command.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// The terminal result of evaluating one task. The scheduler maps each
/// variant onto a [`RunStatus`](crate::data::fs::RunStatus) and, for
/// [`Failed`](EvaluationOutcome::Failed), grows the task's backoff.
pub enum EvaluationOutcome {
    /// The agent read the task as not met (or was uncertain — the leader
    /// defaults to "not triggered" on a low-confidence read). No workflow was
    /// generated or executed.
    NotTriggered {
        /// The `reason` from the leader's verdict file, recorded on the run row.
        reason: Option<String>,
    },
    /// The task was met, a valid `workflow.toml` was produced, and the
    /// workflow ran.
    WorkflowExecuted {
        /// The `reason` from the leader's verdict file, recorded on the run row.
        reason: Option<String>,
        /// The validated `workflow.toml` the leader produced.
        workflow_path: PathBuf,
        /// The engine's persisted `WorkflowState` file, recorded on the run row
        /// so the daemon route can read it back without re-deriving the name.
        workflow_state_path: Option<PathBuf>,
        /// The workflow's exit code; `None` when it paused before finishing
        /// (recorded as a failed run, since a scheduled run is never resumed).
        exit_code: Option<i32>,
    },
    /// Evaluation failed — the agent could not run, workflow generation
    /// exhausted its repair attempts, or execution errored. The scheduler
    /// records the error and grows an exponential backoff.
    Failed {
        error: String,
        /// The `reason` from the leader's verdict file when the leader wrote
        /// one before the run failed, recorded on the run row.
        reason: Option<String>,
    },
}

/// The seam the scheduler calls for every due task. Layer 2 provides the
/// implementation; Layer 1 only ever calls it.
#[async_trait]
pub trait TaskEvaluator: Send + Sync {
    /// Implementations that stop through their command's cancellation policy.
    fn cooperative_cancellation(&self) -> bool {
        false
    }

    /// Evaluate one task. Implementations must never panic on a bad
    /// task — every failure path returns [`EvaluationOutcome::Failed`] so
    /// the scheduler can record it and back the task off.
    async fn evaluate(&self, request: EvaluationRequest) -> EvaluationOutcome;
}
