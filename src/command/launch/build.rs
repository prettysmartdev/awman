//! The build step every agent launch shares: prompted sessions, workflow
//! steps (including retries and `on_failure` agents) and the dynamic leader.
//!
//! Callers prepare their own run options, because what they mount genuinely
//! differs. What happens between resolved options and a built instance does
//! not: the same notices, the same read-only and native-mode reports, the
//! build, and only then the launch facts, which describe what was built.

use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::launch_metadata::LaunchFacts;
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::session::AgentName;
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::AgentRunOptions;
use crate::engine::agent_runtime::{AgentInstance, ResolvedAgentOptions};
use crate::engine::error::EngineError;

/// What a frontend presents about one agent launch: messages and the three
/// launch reports. Every launcher reports through this, including those with
/// no agent terminal of their own (the squad daemon's log, setup audits).
pub trait LaunchReports: UserMessageSink {
    /// The launch's workspace is mounted read-only. Called once, only for a
    /// read-only launch, after the `Info` message [`build_agent`] writes.
    /// `step` names a workflow step.
    fn report_workspace_access(&mut self, _access: WorkspaceAccess, _step: Option<&str>) {}

    /// The resolved native start mode, mount access and transport (WI 0070).
    /// Presentation only: the decision is already made.
    fn report_agent_policy(&mut self, _policy: ResolvedAgentPolicy, _step: Option<&str>) {}

    /// The launch that was built (WI 0113): the agent under its configured
    /// name (or a setup/teardown step's title), its runtime, transport and
    /// workflow step. Called once per launch, after the build. A frontend
    /// with agent windows pairs the facts with the launch's I/O; frontends
    /// without windows keep the no-op default.
    fn report_launch(&mut self, _facts: LaunchFacts) {}
}

/// A frontend that reports a launch and also hosts the agent's terminal.
pub trait LaunchReportFrontend:
    LaunchReports + crate::command::commands::agent_setup::AgentLaunchFrontend
{
}

impl<T> LaunchReportFrontend for T where
    T: LaunchReports + crate::command::commands::agent_setup::AgentLaunchFrontend + ?Sized
{
}

/// One resolved launch, ready to build.
pub(crate) struct BuildRequest<'a> {
    pub agent: &'a AgentName,
    pub run_opts: &'a AgentRunOptions,
    /// The workspace session the agent runs in.
    pub session: &'a crate::data::session::Session,
    /// The agent engine enforcing the launch's workspace access.
    pub launch_engine: &'a crate::engine::agent::AgentEngine,
    /// From the shared credentials step ([`super::credentials`]).
    pub credentials: &'a crate::engine::auth::AgentCredentials,
    /// The policy step's decision: reported before the build, and its
    /// mount access is the one the launch reports.
    pub policy: &'a ResolvedAgentPolicy,
    /// The workflow step that names messages and reports.
    pub step: Option<&'a str>,
    /// What was launched. Reported only once the instance exists.
    pub facts: LaunchFacts,
    /// A squad-generated run stamps its task's container identity.
    pub squad: Option<&'a crate::engine::squad::launcher::SquadContainerIdentity>,
}

/// The facts of an ordinary (non-step) launch of `agent` with `run_opts` on
/// the active runtime.
pub(crate) fn launch_facts(
    engines: &Engines,
    agent: &AgentName,
    run_opts: &AgentRunOptions,
) -> LaunchFacts {
    LaunchFacts::agent(agent.clone(), run_opts.model.clone())
        .on_runtime(engines.runtime.runtime_kind())
        .via(run_opts.launch_mode)
}

/// Resolve, report, build, then report what was built.
pub(crate) fn build_agent(
    engines: &Engines,
    request: BuildRequest<'_>,
    frontend: &mut dyn LaunchReports,
) -> Result<Box<dyn AgentInstance>, EngineError> {
    build_agent_checked(engines, request, |_| Ok(()), frontend)
}

/// [`build_agent`] with a last check of the resolved options before anything
/// is reported or built (a queued project job re-verifies its admission).
pub(crate) fn build_agent_checked<E: From<EngineError>>(
    engines: &Engines,
    request: BuildRequest<'_>,
    check: impl FnOnce(&ResolvedAgentOptions) -> Result<(), E>,
    frontend: &mut dyn LaunchReports,
) -> Result<Box<dyn AgentInstance>, E> {
    let BuildRequest {
        agent,
        run_opts,
        session,
        launch_engine,
        credentials,
        policy,
        step,
        facts,
        squad,
    } = request;
    let resolved = launch_engine.resolve_agent_options(session, agent, run_opts, credentials)?;
    let resolved = match squad {
        Some(identity) => identity.stamp(resolved)?,
        None => resolved,
    };
    check(&resolved)?;
    for note in LaunchPolicy::launch_notices(agent, run_opts) {
        frontend.write_message(match step {
            Some(step) => UserMessage {
                level: note.level,
                text: format!("workflow step '{step}': {}", note.text),
            },
            None => note,
        });
    }
    let access = policy.workspace_access;
    if access.is_read_only() {
        frontend.write_message(crate::command::commands::workspace_access::read_only_message(step));
        frontend.report_workspace_access(access, step);
    }
    if let Some(message) = LaunchPolicy::native_mode_message(agent, policy, step) {
        frontend.write_message(message);
    }
    frontend.report_agent_policy(*policy, step);
    let instance = engines.runtime.build(resolved)?;
    frontend.report_launch(facts);
    Ok(instance)
}
