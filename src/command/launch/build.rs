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

/// What a frontend presents about one agent launch.
pub trait LaunchReportFrontend:
    UserMessageSink + crate::command::commands::agent_setup::AgentLaunchFrontend
{
    /// The launch's workspace is mounted read-only. Called once, only for a
    /// read-only launch, after the `Info` message [`build_agent`] writes.
    /// `step` names a workflow step.
    fn report_workspace_access(&mut self, _access: WorkspaceAccess, _step: Option<&str>) {}

    /// The resolved native start mode, mount access and transport (WI 0070).
    /// Presentation only: the decision is already made.
    fn report_agent_policy(&mut self, _policy: ResolvedAgentPolicy, _step: Option<&str>) {}
}

/// One resolved launch, ready to build.
pub(crate) struct BuildRequest<'a> {
    pub agent: &'a AgentName,
    pub run_opts: &'a AgentRunOptions,
    pub resolved: ResolvedAgentOptions,
    /// Reported before the build. `None` for a launch whose native mode is
    /// fixed rather than resolved (the dynamic leader).
    pub policy: Option<&'a ResolvedAgentPolicy>,
    pub access: WorkspaceAccess,
    /// The workflow step that names messages and reports.
    pub step: Option<&'a str>,
    /// What was launched. Reported only once the instance exists.
    pub facts: LaunchFacts,
    /// A squad-generated run stamps its task's container identity.
    pub squad: Option<&'a crate::engine::squad::launcher::SquadContainerIdentity>,
}

/// Report, build, then report what was built.
pub(crate) fn build_agent(
    engines: &Engines,
    request: BuildRequest<'_>,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<Box<dyn AgentInstance>, EngineError> {
    let BuildRequest {
        agent,
        run_opts,
        resolved,
        policy,
        access,
        step,
        facts,
        squad,
    } = request;
    let resolved = match squad {
        Some(identity) => identity.stamp(resolved)?,
        None => resolved,
    };
    for note in LaunchPolicy::launch_notices(agent, run_opts) {
        frontend.write_message(match step {
            Some(step) => UserMessage {
                level: note.level,
                text: format!("workflow step '{step}': {}", note.text),
            },
            None => note,
        });
    }
    if access.is_read_only() {
        frontend.write_message(crate::command::commands::workspace_access::read_only_message(step));
        frontend.report_workspace_access(access, step);
    }
    if let Some(policy) = policy {
        if let Some(message) = LaunchPolicy::native_mode_message(agent, policy, step) {
            frontend.write_message(message);
        }
        frontend.report_agent_policy(*policy, step);
    }
    let instance = engines.runtime.build(resolved)?;
    frontend.report_launch(facts);
    Ok(instance)
}
