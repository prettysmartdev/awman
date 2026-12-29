//! `awman agents kill` (`rm`) — stop and remove one running agent.
//!
//! Only agents in awman's own listing can be targeted, so this can never
//! stop a non-awman container. Stopped-agent cleanup stays `awman clean`'s
//! job.

use std::sync::Arc;

use async_trait::async_trait;
use awman_time::Utc;
use serde::Serialize;

use crate::command::commands::agents::resolve::{map_action_error, resolve_agent, ResolveScope};
use crate::command::commands::agents::snapshot::AgentSnapshot;
use crate::command::commands::agents::AgentsCommandFrontend;
use crate::command::commands::Command;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::agent_runtime::session::remove_stopped_agent;
use crate::engine::agent_runtime::{AgentHandle, AgentRuntimeEngine, StopOutcome, StopRequest};
use crate::engine::error::EngineError;

/// The answer to the kill confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillChoice {
    Kill,
    Keep,
}

#[derive(Debug, Clone, Default)]
pub struct AgentsKillFlags {
    /// Skip the confirmation prompt.
    pub yes: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentsKillOutcome {
    pub id: String,
    pub short_id: String,
    pub name: String,
    /// False only when the agent stopped but its removal failed.
    pub removed: bool,
}

pub struct AgentsKillCommand {
    reference: String,
    flags: AgentsKillFlags,
    runtime: Arc<dyn AgentRuntimeEngine>,
}

impl AgentsKillCommand {
    pub fn new(
        reference: String,
        flags: AgentsKillFlags,
        runtime: Arc<dyn AgentRuntimeEngine>,
    ) -> Self {
        Self {
            reference,
            flags,
            runtime,
        }
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        Ok(Self::new(
            ctx.args.require("id")?,
            AgentsKillFlags {
                yes: ctx.flags.bool("yes"),
            },
            ctx.engines.runtime.clone(),
        ))
    }

    pub fn flags(&self) -> &AgentsKillFlags {
        &self.flags
    }

    /// Stop the agent. One that no longer runs but is still there counts:
    /// [`Self::remove`] then tries again, and reports what it left.
    fn stop(runtime: &dyn AgentRuntimeEngine, handle: &AgentHandle) -> Result<(), EngineError> {
        let outcome = runtime.stop(handle, &StopRequest::graceful())?;
        let is_stopped = || {
            let listed = |agents: Vec<AgentHandle>| agents.iter().any(|h| h.id == handle.id);
            Ok::<_, EngineError>(
                !listed(runtime.list_running_all()?) && listed(runtime.list_stopped()?),
            )
        };
        match outcome {
            StopOutcome::NotConfirmed { .. } if is_stopped().unwrap_or(false) => Ok(()),
            outcome => outcome.into_result(),
        }
    }

    /// Best-effort removal after a successful stop; see [`remove_stopped_agent`].
    fn remove(&self, frontend: &mut dyn AgentsCommandFrontend, snapshot: &AgentSnapshot) -> bool {
        match remove_stopped_agent(self.runtime.as_ref(), &snapshot.id) {
            Ok(()) => true,
            Err(e) => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "agent {} stopped but could not be removed: {e}; `awman clean` can remove it",
                        snapshot.name
                    ),
                });
                false
            }
        }
    }
}

#[async_trait]
impl Command for AgentsKillCommand {
    type Frontend = Box<dyn AgentsCommandFrontend>;
    type Outcome = AgentsKillOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let runtime = self.runtime.as_ref();
        let resolved = resolve_agent(runtime, &self.reference, ResolveScope::RunningOnly)?;
        let mut snapshot = AgentSnapshot::from_handle(&resolved.handle, resolved.state, Utc::now());
        snapshot.apply_tui_context(frontend.tui_context().as_ref());

        if !self.flags.yes {
            let prompt = crate::command::prompts::agents_kill_confirm(&snapshot);
            if frontend.confirm_kill(&prompt)? == KillChoice::Keep {
                return Err(CommandError::Aborted);
            }
        }

        // The stop waits through the runtime's grace period: off the executor.
        let (stopping, handle) = (self.runtime.clone(), resolved.handle.clone());
        let stopped =
            tokio::task::spawn_blocking(move || Self::stop(stopping.as_ref(), &handle)).await;
        let stopped = stopped.map_err(|e| EngineError::Other(format!("the stop task failed: {e}")));
        stopped.and_then(|stopped| stopped).map_err(|e| match e {
            // Never stop the newer sandbox that reused the name.
            EngineError::BuiltinAgentReplaced { .. } => CommandError::AgentReplaced {
                reference: self.reference.clone(),
            },
            other => map_action_error(runtime, &resolved.handle, other.into()),
        })?;
        let removed = self.remove(frontend.as_mut(), &snapshot);

        let outcome = AgentsKillOutcome {
            id: snapshot.id,
            short_id: snapshot.short_id,
            name: snapshot.name,
            removed,
        };
        frontend.show_kill_result(&outcome);
        Ok(outcome)
    }
}
