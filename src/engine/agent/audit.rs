//! Shared init/ready audit run. The init and ready engines own the audit
//! phase; how its agent is launched is the command layer's (design.md "Agent
//! launch pipeline"), handed down as an [`AuditLauncher`]. No host-agent
//! execution occurs here.
use super::{AgentImageFrontend, AgentRunOptions};
use crate::{
    data::{
        launch_metadata::LaunchFacts,
        session::{AgentName, Session},
    },
    engine::{agent_runtime::AgentInstance, error::EngineError, init::AuditRunFailure},
};

/// Launches an audit agent with the command layer's shared steps: the policy
/// step (the definition's `auto` mode, so the agent can edit its Dockerfile;
/// never yolo by default), credentials, resolve and build. Layer 1 cannot
/// name those steps, so Layer 2 passes this down through the engine options,
/// as it does the image builder.
pub trait AuditLauncher: Send + Sync {
    fn build(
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
    /// Whether the agent runs headless (no terminal of its own).
    pub non_interactive: bool,
}

impl std::fmt::Debug for dyn AuditLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuditLauncher")
    }
}

/// `runtime` is the invocation's own runtime handle (a daemon command's
/// command-owned runtime), never the agent engine's base runtime: the audit
/// container must be named, cancelled and cleaned up like every launch.
pub(crate) async fn run(
    launcher: &dyn AuditLauncher,
    runtime: &std::sync::Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>,
    session: &Session,
    agent: &AgentName,
    options: &AgentRunOptions,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<(), AuditRunFailure> {
    let cancel = frontend.audit_cancellation().unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(AuditRunFailure::Launch("refresh cancelled".into()));
    }
    let built = launcher
        .build(session, agent, options, frontend)
        .map_err(|error| AuditRunFailure::Launch(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(AuditRunFailure::Launch("refresh cancelled".into()));
    }
    let io = frontend.audit_frontend(built.facts, !built.non_interactive);
    let outcome = crate::engine::agent_runtime::session::run(
        built.instance,
        runtime.clone(),
        io,
        cancel.cancelled(),
        &mut AuditSessionFrontend(frontend),
    )
    .await
    .map_err(|error| AuditRunFailure::Launch(error.to_string()))?;
    if outcome.cancelled {
        return Err(AuditRunFailure::Audit("refresh cancelled".into()));
    }
    match outcome.exit {
        Ok(exit) if exit.exit_code == 0 => Ok(()),
        Ok(exit) => Err(AuditRunFailure::Audit(format!(
            "audit exited with code {}",
            exit.exit_code
        ))),
        Err(error) => Err(AuditRunFailure::Audit(error.to_string())),
    }
}

struct AuditSessionFrontend<'a>(&'a mut dyn AgentImageFrontend);

impl crate::engine::agent_runtime::session::SessionFrontend for AuditSessionFrontend<'_> {
    fn started(&mut self, execution: &crate::engine::agent_runtime::AgentExecution) {
        self.0.audit_started(execution);
    }

    fn stop_failed(&mut self, error: &crate::engine::error::EngineError) {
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
