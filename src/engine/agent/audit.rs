//! Shared init/ready audit launch. No host-agent execution occurs here.
use super::{AgentEngine, AgentImageFrontend, AgentRunOptions};
use crate::{
    data::{
        launch_metadata::LaunchFacts,
        session::{AgentName, Session},
    },
    engine::{auth::AuthEngine, init::AuditRunFailure},
};

/// `runtime` is the invocation's own runtime handle (a daemon command's
/// command-owned runtime), never the agent engine's base runtime: the audit
/// container must be named, cancelled and cleaned up like every launch.
pub(crate) async fn run(
    engine: &AgentEngine,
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
    let launch_error =
        |error: crate::engine::error::EngineError| AuditRunFailure::Launch(error.to_string());
    // Resolve at launch time, after preparation/pings, from the invocation's
    // private environment. The preview-only build_options has no credentials.
    let auth = AuthEngine::new(session).map_err(launch_error)?;
    let credentials = engine
        .resolve_launch_credentials(&auth, session, agent)
        .map_err(launch_error)?;
    let mut options = options.clone();
    // An audit must edit its Dockerfile. Use the definition's supported edit
    // mode rather than inheriting a provider default (Codex's read-only
    // default also rejects --add-dir). Never substitute yolo for an agent
    // without auto support; runtime mounts still enforce repository access.
    let definition = engine
        .resolve_definition(session, agent)
        .map_err(launch_error)?;
    if !definition.auto_flags.is_empty()
        && options.auto.is_none()
        && options.yolo.is_none()
        && options.plan.is_none()
    {
        options.auto = Some(crate::engine::container::options::AutoMode::Enabled);
    }
    let resolved = engine
        .resolve_agent_options(session, agent, &options, &credentials)
        .map_err(launch_error)?;
    let instance = runtime.build(resolved).map_err(launch_error)?;
    if cancel.is_cancelled() {
        return Err(AuditRunFailure::Launch("refresh cancelled".into()));
    }
    let facts = LaunchFacts::agent(agent.clone(), options.model.clone())
        .on_runtime(runtime.runtime_kind())
        .via(options.launch_mode);
    let io = frontend.audit_frontend(facts, !options.non_interactive);
    let outcome = crate::engine::agent_runtime::session::run(
        instance,
        runtime.clone(),
        io,
        cancel.cancelled(),
        &mut AuditSessionFrontend(frontend),
    )
    .await
    .map_err(launch_error)?;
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
