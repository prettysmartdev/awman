//! Shared init/ready audit run. The init and ready engines own the audit
//! phase; how its agent is launched is the command layer's (design.md "Agent
//! launch pipeline"), handed down as an [`AuditLauncher`]. No host-agent
//! execution occurs here.
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::{AgentImageFrontend, AgentRunOptions};
use crate::{
    data::{
        launch_metadata::LaunchFacts,
        session::{AgentName, Session},
        step_status::StepStatus,
    },
    engine::{agent_runtime::AgentInstance, error::EngineError},
};

/// Launches an audit agent with the command layer's shared steps: the policy
/// step (the definition's `auto` mode, so the agent can edit its Dockerfile;
/// never yolo), credentials, resolve and build. Layer 1 cannot name those
/// steps, so Layer 2 passes this down through the engine options, as it does
/// the image builder.
#[async_trait::async_trait]
pub trait AuditLauncher: Send + Sync {
    async fn build(
        &self,
        session: &Session,
        agent: &AgentName,
        options: &AgentRunOptions,
        frontend: &mut dyn AgentImageFrontend,
    ) -> Result<BuiltAudit, EngineError>;
}

/// A built audit agent, not yet started, and the facts of what was built.
pub struct BuiltAudit {
    pub instance: Box<dyn AgentInstance>,
    pub facts: LaunchFacts,
}

impl std::fmt::Debug for dyn AuditLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuditLauncher")
    }
}

/// Why an audit did not complete, kept apart so callers report a launch
/// failure (bootstrap image, options, container start) distinctly from the
/// agent's own failure and from a cancellation.
#[derive(Debug, Clone)]
pub enum AuditRunFailure {
    /// The audit agent never started.
    Launch(Arc<EngineError>),
    /// The agent ran and exited non-zero.
    Exited(i32),
    /// The agent ran and its execution was lost.
    Lost(Arc<EngineError>),
    /// The audit was cancelled before or while the agent ran.
    Cancelled,
}

impl AuditRunFailure {
    /// A launch failure from a plain reason (an image that could not be
    /// prepared, say).
    pub fn launch(reason: impl Into<String>) -> Self {
        Self::Launch(Arc::new(EngineError::Other(reason.into())))
    }

    /// The failure's detail, without saying which kind it is.
    pub fn reason(&self) -> String {
        match self {
            Self::Launch(error) | Self::Lost(error) => error.to_string(),
            Self::Exited(code) => format!("exited with code {code}"),
            Self::Cancelled => "cancelled".into(),
        }
    }

    /// The audit step's status for this failure: the one mapping init and
    /// ready both report.
    pub fn status(&self) -> StepStatus {
        StepStatus::Failed(self.to_string())
    }
}

impl std::fmt::Display for AuditRunFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(error) => write!(f, "the audit agent could not be launched: {error}"),
            Self::Exited(code) => write!(f, "the audit agent exited with code {code}"),
            Self::Lost(error) => write!(f, "the audit agent failed: {error}"),
            Self::Cancelled => f.write_str("the audit was cancelled"),
        }
    }
}

/// `runtime` is the invocation's own runtime handle (a daemon command's
/// command-owned runtime), never the agent engine's base runtime: the audit
/// container must be named, cancelled and cleaned up like every launch.
pub(crate) async fn run(
    launcher: &dyn AuditLauncher,
    runtime: &Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>,
    session: &Session,
    agent: &AgentName,
    options: &AgentRunOptions,
    cancel: &CancellationToken,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<(), AuditRunFailure> {
    if cancel.is_cancelled() {
        return Err(AuditRunFailure::Cancelled);
    }
    let built = launcher
        .build(session, agent, options, frontend)
        .await
        .map_err(|error| AuditRunFailure::Launch(Arc::new(error)))?;
    if cancel.is_cancelled() {
        return Err(AuditRunFailure::Cancelled);
    }
    let io = frontend.audit_frontend(built.facts);
    let outcome = crate::engine::agent_runtime::session::run(
        built.instance,
        runtime.clone(),
        io,
        cancel.cancelled(),
        &mut AuditSessionFrontend(frontend),
    )
    .await
    .map_err(|error| AuditRunFailure::Launch(Arc::new(error)))?;
    if outcome.cancelled {
        return Err(AuditRunFailure::Cancelled);
    }
    match outcome.exit {
        Ok(exit) if exit.exit_code == 0 => Ok(()),
        Ok(exit) => Err(AuditRunFailure::Exited(exit.exit_code)),
        Err(error) => Err(AuditRunFailure::Lost(Arc::new(error))),
    }
}

struct AuditSessionFrontend<'a>(&'a mut dyn AgentImageFrontend);

impl crate::engine::agent_runtime::session::SessionFrontend for AuditSessionFrontend<'_> {
    fn started(&mut self, execution: &crate::engine::agent_runtime::AgentExecution) {
        self.0.audit_started(execution);
    }

    fn stop_failed(&mut self, error: &EngineError) {
        self.0.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Warning,
            text: format!("audit: stopping the cancelled agent failed: {error}"),
        });
    }

    fn drain_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.0.drain_audit_output()
    }

    fn finished(&mut self, exit_code: i32) {
        self.0.audit_finished(exit_code);
    }
}

/// Report an audit that could not be launched (its image could not be
/// prepared, its scope or options were refused, or its container did not
/// start) and return the audit step's status. Init and ready report every
/// such case through this.
pub(crate) fn report_launch_failure(
    frontend: &mut dyn AgentImageFrontend,
    failure: &AuditRunFailure,
) -> StepStatus {
    frontend.write_message(crate::data::message::UserMessage {
        level: crate::data::message::MessageLevel::Warning,
        text: format!("skipping audit: {}", failure.reason()),
    });
    failure.status()
}
