//! `AgentExecutionFactory` — wired by Layer 2 to bridge the workflow
//! engine and the agent runtime without leaking option lists or frontend
//! types into engine internals.

use std::path::PathBuf;

use crate::data::execution_event::EventSource;
use crate::data::session::{AgentHandle, AgentName, Session, SessionId};
use crate::data::workflow_definition::WorkflowStep;
use crate::engine::agent_runtime::execution::AgentExecution;
use crate::engine::context_prompt::WorkflowStepInfo;
use crate::engine::error::EngineError;

/// Resolved per-step runtime context (agent, model, working dir, session id).
#[derive(Debug, Clone)]
pub struct WorkflowRuntimeContext {
    /// Engine-authored mounts (e.g. the private failure transcript), never user overlays.
    pub command_mounts: Vec<crate::data::config::overlays::DirectorySpec>,
    pub step_agent: AgentName,
    pub step_model: Option<String>,
    pub git_root: PathBuf,
    pub session_id: SessionId,
    /// Workflow invocation UUID, used to key `context(workflow)` directories
    /// so resumed runs reuse the same directory.
    pub workflow_invocation_id: uuid::Uuid,
    /// Step progression info for building the workflow context prompt.
    pub workflow_step_info: Option<WorkflowStepInfo>,
    /// Who the step container's events are attributed to (WI 0137 §5): the
    /// phase, and for a main step its name, definition index and
    /// `step_attempt`. The frontend adds the container name once it runs.
    pub source: EventSource,
}

/// Both attempted outcomes consume the step's one recovery allowance.
pub enum AuthRecovery {
    NotApplicable,
    Unchanged,
    Retry,
}

/// Trait implemented by Layer 2: produce a fresh `AgentExecution` for a
/// step, or inject a prompt into an already-running container.
#[async_trait::async_trait]
pub trait AgentExecutionFactory: Send + Sync {
    /// Command-owned settings scopes must agree before another workflow step
    /// can inherit an already-running execution.
    fn settings_scope_matches(&self, _current: &WorkflowStep, _next: &WorkflowStep) -> bool {
        true
    }

    /// The runtime wait and its output readers have ended. The command layer
    /// can now reconcile any private state owned by this execution;
    /// `successful_exit` is whether the agent exited 0.
    fn execution_finished(
        &self,
        _handle: AgentHandle,
        _successful_exit: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    /// Launch a step. Async so a factory can keep its blocking launch work
    /// (image inspection, staging, the build) off the executor.
    async fn execution_for_step(
        &self,
        step: &WorkflowStep,
        session: &Session,
        runtime: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError>;

    /// Launch an already rendered prompt. Template-rendering factories must
    /// override this so diagnostic data is never interpreted as a template.
    async fn execution_for_rendered_step(
        &self,
        step: &WorkflowStep,
        session: &Session,
        runtime: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        self.execution_for_step(step, session, runtime).await
    }

    /// Inject an additional prompt into a running container rather than
    /// launching a new one. Returns `Ok(None)` when the runtime backend does
    /// not support prompt injection (engine then falls back to a fresh
    /// container).
    fn inject_prompt(
        &self,
        execution: &AgentExecution,
        prompt: &str,
    ) -> Result<Option<()>, EngineError>;

    /// Give the command layer a chance to recover a descriptor-recognised
    /// authentication failure. The default deliberately does nothing so the
    /// workflow engine remains agent-agnostic and existing factories retain
    /// their current behaviour. Async: a recovery may wait on a bounded host
    /// credential refresh, which must not block the executor.
    async fn recover_auth_failure(
        &self,
        _step_name: &str,
        _agent: &AgentName,
        _output_tail: &str,
    ) -> Result<AuthRecovery, EngineError> {
        Ok(AuthRecovery::NotApplicable)
    }

    /// Stop an agent the engine is cancelling or ending: its `interrupt`
    /// (the execution's `CancelHandle`, which may only end the local client),
    /// then stop and remove its runtime resource, by the one sequence every
    /// cancellation uses (`agent_runtime::session::stop_cancelled_agent`).
    /// An error means the agent may still be running; the engine shows it to
    /// the user. No default: a factory that silently did nothing would leave
    /// the agent running.
    async fn stop_agent(
        &self,
        handle: &AgentHandle,
        interrupt: Option<crate::engine::agent_runtime::execution::CancelHandle>,
    ) -> Result<(), EngineError>;
}

/// Whether an agent wait ended in a successful exit, for
/// [`AgentExecutionFactory::execution_finished`].
pub(crate) fn succeeded(
    result: &Result<crate::engine::agent_runtime::AgentExitInfo, EngineError>,
) -> bool {
    matches!(result, Ok(exit) if exit.exit_code == 0)
}
