//! The build step every agent launch shares: prompted sessions, workflow
//! steps (including retries and `on_failure` agents) and the dynamic leader.
//!
//! Callers prepare their own run options, because what they mount genuinely
//! differs. What happens between resolved options and a built instance does
//! not: the same notices, the same read-only and native-mode reports, the
//! build, and only then the launch facts, which describe what was built.

use std::sync::Arc;

use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::launch_metadata::LaunchFacts;
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::skill_warning::SkillReport;
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::{AgentEngine, AgentRunOptions, ResolvedAgent};
use crate::engine::agent_runtime::{AgentInstance, ResolvedAgentOptions};
use crate::engine::auth::AgentCredentials;
use crate::engine::error::EngineError;
use crate::engine::squad::launcher::SquadContainerIdentity;
use tokio_util::sync::CancellationToken;

use super::StartGate;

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

/// One resolved launch, ready to build. It owns its inputs, so the build can
/// run on the blocking pool.
pub(crate) struct BuildRequest {
    pub agent: AgentName,
    /// The definition admission judged (WI 0142): options resolve from it,
    /// never from the name again.
    pub definition: ResolvedAgent,
    pub run_opts: AgentRunOptions,
    /// The workspace session the agent runs in.
    pub session: Session,
    /// The agent engine enforcing the launch's workspace access.
    pub launch_engine: Arc<AgentEngine>,
    /// From the shared credentials step ([`super::credentials`]).
    pub credentials: AgentCredentials,
    /// The policy step's decision: reported before the build, and its
    /// mount access is the one the launch reports.
    pub policy: ResolvedAgentPolicy,
    /// The workflow step that names messages and reports.
    pub step: Option<String>,
    /// What was launched. Reported only once the instance exists.
    pub facts: LaunchFacts,
    /// A squad-generated run stamps its task's container identity.
    pub squad: Option<SquadContainerIdentity>,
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
pub(crate) async fn build_agent(
    engines: &Engines,
    request: BuildRequest,
    frontend: &mut dyn LaunchReports,
) -> Result<Box<dyn AgentInstance>, EngineError> {
    let (instance, facts) =
        build_unreported::<EngineError>(engines, request, |_, _| Ok(()), frontend).await?;
    frontend.report_launch(facts);
    Ok(instance)
}

/// [`build_agent`] for a launcher that owns an invocation `cancel`: the
/// build runs to completion, then the [`start_gate`](super::start_gate)
/// decides. A cancelled launch gets [`StartGate::Cancelled`] with the
/// instance already disposed, and its launch facts are never reported,
/// since nothing was launched.
pub(crate) async fn build_agent_gated(
    engines: &Engines,
    request: BuildRequest,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReports,
) -> Result<StartGate, EngineError> {
    build_agent_checked(engines, request, |_, _| Ok(()), cancel, frontend).await
}

/// [`build_agent_gated`] with a last check of the resolved options before
/// anything is reported or built (a queued project job re-verifies its
/// admission).
pub(crate) async fn build_agent_checked<E>(
    engines: &Engines,
    request: BuildRequest,
    check: impl FnOnce(&Engines, &ResolvedAgentOptions) -> Result<(), E> + Send + 'static,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReports,
) -> Result<StartGate, E>
where
    E: From<EngineError> + Send + 'static,
{
    let (instance, facts) = build_unreported(engines, request, check, frontend).await?;
    let gate = super::start_gate(instance, cancel).await;
    if matches!(gate, StartGate::Start(_)) {
        frontend.report_launch(facts);
    }
    Ok(gate)
}

/// Resolving the options inspects the image and stages settings files, and
/// the build talks to the runtime, so all of it runs on the blocking pool.
/// Its reports are held meanwhile and replayed into `frontend` afterwards,
/// in order, including those written before a failure. The build is never
/// raced against cancellation and its result is always awaited here, so a
/// built instance is never dropped unobserved on the blocking pool. The
/// facts come back for the caller to report once it decided to start.
async fn build_unreported<E>(
    engines: &Engines,
    request: BuildRequest,
    check: impl FnOnce(&Engines, &ResolvedAgentOptions) -> Result<(), E> + Send + 'static,
    frontend: &mut dyn LaunchReports,
) -> Result<(Box<dyn AgentInstance>, LaunchFacts), E>
where
    E: From<EngineError> + Send + 'static,
{
    let engines = engines.clone();
    let (reports, built) = tokio::task::spawn_blocking(move || {
        let mut reports = BufferedLaunchReports::default();
        let built = resolve_and_build(&engines, request, check, &mut reports);
        (reports, built)
    })
    .await
    .map_err(|e| {
        E::from(EngineError::Other(format!(
            "building the agent failed: {e}"
        )))
    })?;
    reports.replay(frontend);
    built
}

/// The blocking part of [`build_unreported`], up to the built instance.
/// The facts come back for the caller to report.
fn resolve_and_build<E: From<EngineError>>(
    engines: &Engines,
    request: BuildRequest,
    check: impl FnOnce(&Engines, &ResolvedAgentOptions) -> Result<(), E>,
    reports: &mut dyn LaunchReports,
) -> Result<(Box<dyn AgentInstance>, LaunchFacts), E> {
    let BuildRequest {
        agent,
        definition,
        run_opts,
        session,
        launch_engine,
        credentials,
        policy,
        step,
        facts,
        squad,
    } = request;
    let step = step.as_deref();
    let resolved = launch_engine.resolve_agent_options_for(
        &session,
        &agent,
        &definition,
        &run_opts,
        &credentials,
    )?;
    let resolved = match squad {
        Some(identity) => identity.stamp(resolved)?,
        None => resolved,
    };
    check(engines, &resolved)?;
    if let ResolvedAgentOptions::Container(options) = &resolved {
        // Advisory only: at most one aggregated collision report per launch,
        // never a refusal or a prompt.
        for message in SkillReport::partition(&options.skill_warnings).messages() {
            reports.write_message(message);
        }
    }
    if run_opts.allow_docker {
        reports.write_message(crate::command::commands::launch_policy::docker_warning(
            step,
        ));
    }
    for note in LaunchPolicy::launch_notices(&agent, &run_opts) {
        reports.write_message(match step {
            Some(step) => UserMessage {
                level: note.level,
                text: format!("workflow step '{step}': {}", note.text),
            },
            None => note,
        });
    }
    let access = policy.workspace_access;
    if access.is_read_only() {
        reports.write_message(crate::command::commands::workspace_access::read_only_message(step));
        reports.report_workspace_access(access, step);
    }
    if let Some(message) = LaunchPolicy::native_mode_message(&agent, &policy, step) {
        reports.write_message(message);
    }
    reports.report_agent_policy(policy, step);
    let instance = engines.runtime.build(resolved)?;
    Ok((instance, facts))
}

/// A launch's reports, held while it builds and replayed afterwards. The
/// build step holds its own; workflow launchers hold theirs too, so parallel
/// steps' output is never blocked behind another step's build.
#[derive(Default)]
pub(crate) struct BufferedLaunchReports(Vec<BufferedReport>);

enum BufferedReport {
    Message(UserMessage),
    WorkspaceAccess(WorkspaceAccess, Option<String>),
    AgentPolicy(ResolvedAgentPolicy, Option<String>),
    Launch(LaunchFacts),
}

impl BufferedLaunchReports {
    /// Replay every report into `frontend`, in order.
    pub(crate) fn replay(self, frontend: &mut dyn LaunchReports) {
        for report in self.0 {
            match report {
                BufferedReport::Message(m) => frontend.write_message(m),
                BufferedReport::WorkspaceAccess(access, step) => {
                    frontend.report_workspace_access(access, step.as_deref())
                }
                BufferedReport::AgentPolicy(policy, step) => {
                    frontend.report_agent_policy(policy, step.as_deref())
                }
                BufferedReport::Launch(facts) => frontend.report_launch(facts),
            }
        }
    }
}

impl UserMessageSink for BufferedLaunchReports {
    fn write_message(&mut self, message: UserMessage) {
        self.0.push(BufferedReport::Message(message));
    }
    fn replay_queued(&mut self) {}
}

impl LaunchReports for BufferedLaunchReports {
    fn report_workspace_access(&mut self, access: WorkspaceAccess, step: Option<&str>) {
        self.0.push(BufferedReport::WorkspaceAccess(
            access,
            step.map(str::to_owned),
        ));
    }
    fn report_agent_policy(&mut self, policy: ResolvedAgentPolicy, step: Option<&str>) {
        self.0
            .push(BufferedReport::AgentPolicy(policy, step.map(str::to_owned)));
    }
    fn report_launch(&mut self, facts: LaunchFacts) {
        self.0.push(BufferedReport::Launch(facts));
    }
}
