//! The build step every agent launch shares: prompted sessions, workflow
//! steps (including retries and `on_failure` agents) and the dynamic leader.
//!
//! Callers prepare their own run options, because what they mount genuinely
//! differs. What happens between resolved options and a built instance does
//! not: the same notices, the same read-only and native-mode reports, the
//! build, and only then the launch facts, which describe what was built.

use std::{collections::HashSet, sync::Arc};

use super::host_settings_recovery::{
    describe_adjustment, CancelFlag, HostSettingsDecisions, HostSettingsRecovery, RecoveryContext,
};
use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::host_settings_recovery::{HostSettingsRecoveryAnswer, HostSettingsRecoveryPrompt};
use crate::data::host_settings_report::HostSettingsBudgetExceeded;
use crate::data::launch_metadata::LaunchFacts;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::skill_warning::SkillReport;
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::{AgentEngine, AgentRunOptions, ResolvedAgent};
use crate::engine::agent_runtime::AgentInstance;
use crate::engine::auth::AgentCredentials;
use crate::engine::container::options::ResolvedContainerOptions;
use crate::engine::error::EngineError;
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

    /// Ask one stage of host-settings budget recovery (WI 0165). Layer 2
    /// (`host_settings_recovery`) words every stage, validates every answer
    /// and loops; a frontend only renders the stage and returns the typed
    /// answer. The default cannot ask: every unattended launcher (the API,
    /// squad logs, audits, buffered reports) refuses without code of its own.
    /// Only a frontend with a person at it overrides this.
    fn ask_host_settings_recovery(
        &mut self,
        _prompt: &HostSettingsRecoveryPrompt,
    ) -> Result<HostSettingsRecoveryAnswer, CommandError> {
        Ok(HostSettingsRecoveryAnswer::Unavailable)
    }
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

/// A caller's stable naming prefix and attribution labels for its launches.
#[derive(Debug, Clone)]
pub struct ContainerIdentity {
    pub name_prefix: String,
    pub labels: Vec<(String, String)>,
}

impl ContainerIdentity {
    fn stamp(&self, mut options: ResolvedContainerOptions) -> ResolvedContainerOptions {
        let unique = uuid::Uuid::new_v4().simple().to_string();
        options.name = Some(crate::engine::container::options::ContainerName::new(
            format!("{}-{}", self.name_prefix, &unique[..8]),
        ));
        options.labels.extend(self.labels.clone());
        options
    }
}

/// One resolved launch, ready to build. It owns its inputs, so the build can
/// run on the blocking pool.
/// It is cloned for each attempt, so a host-settings budget recovery can
/// retry preparation without losing anything.
#[derive(Clone)]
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
    /// The visible step or role. A leader has a role but no policy step,
    /// and a remediation's synthetic step must never name a parallel slot.
    pub window_step: Option<String>,
    /// Optional caller-supplied container naming and attribution.
    pub identity: Option<ContainerIdentity>,
    /// The invocation's host-settings decisions (WI 0165): the copy policy
    /// is resolved through them for every attempt. Shared by admission and
    /// every launch of the invocation (a workflow's steps).
    pub host_settings: HostSettingsDecisions,
    /// Who may be asked, what may be saved, and the command path remediation
    /// repeats when a copy exceeds its budget.
    pub recovery: RecoveryContext,
}

/// Every agent window describes the same options used to build its instance.
pub(crate) fn launch_facts(
    agent: &AgentName,
    run_opts: &AgentRunOptions,
    runtime: Option<crate::data::config::runtime::RuntimeKind>,
    window_step: Option<String>,
) -> LaunchFacts {
    let mut facts = LaunchFacts::agent(agent.clone(), run_opts.model.clone())
        .on_runtime(runtime)
        .via(run_opts.launch_mode);
    facts.step = window_step;
    facts
}

/// Resolve, report, build, then report what was built.
pub(crate) async fn build_agent(
    engines: &Engines,
    request: BuildRequest,
    frontend: &mut dyn LaunchReports,
) -> Result<Box<dyn AgentInstance>, EngineError> {
    let (instance, facts) =
        build_unreported::<EngineError, _>(engines, request, |_, _| Ok(()), None, frontend).await?;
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

/// Workflow leaders and steps share delivery verification. Only the step
/// factory has a pre-step ping. Leaders can wait for their live lease's
/// normal tick after build, before any prompt reaches the process.
pub(crate) async fn build_workflow_agent(
    engines: &Engines,
    request: BuildRequest,
    unattended: bool,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReports,
) -> Result<
    (
        StartGate,
        Option<crate::engine::auth::credential::CredentialFingerprint>,
    ),
    EngineError,
> {
    use super::credentials;
    let leader = request.step.is_none();
    let threshold = request.session.effective_config().auth_refresh().threshold;
    let agent = request.agent.clone();
    let required = unattended
        && engines.credential_monitor.is_some()
        && matches!(
            request.credentials.delivery,
            crate::engine::auth::CredentialDelivery::File(_)
        )
        && !credentials::provider_env(&request.session, &agent, &request.run_opts);
    if let Some(monitor) = &engines.credential_monitor {
        // The launch options only name guest paths, and the host ping refuses
        // to run when none of the checkouts it must avoid exists.
        monitor.add_checkout_roots(credentials::ping_excluded_roots(&request.session, None));
    }
    let staged = Arc::new(std::sync::OnceLock::new());
    let capture = staged.clone();
    let (instance, facts) = build_unreported::<EngineError, _>(
        engines,
        request,
        move |_, options| {
            if let Some(file) = options
                .refreshable_credentials
                .iter()
                .find(|file| file.agent == agent)
            {
                let _ = capture.set(file.clone());
            } else if required {
                return Err(credentials::auth_error(
                    &agent,
                    "no readable host OAuth credential",
                ));
            }
            Ok(())
        },
        Some(cancel),
        frontend,
    )
    .await?;
    let mut fingerprint = None;
    if let (Some(monitor), Some(file)) = (&engines.credential_monitor, staged.get()) {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            status = credentials::check_staged(monitor, file, leader, threshold, frontend) => {
                match status {
                    Ok(value) => fingerprint = Some(value),
                    Err(error) => {
                        let _ = tokio::task::spawn_blocking(move || drop(instance)).await;
                        return Err(error);
                    }
                }
            }
        }
    }
    let gate = super::start_gate(instance, cancel).await;
    if matches!(gate, StartGate::Start(_)) {
        frontend.report_launch(facts);
    }
    Ok((gate, fingerprint))
}

/// [`build_agent_gated`] with a last check of the resolved options before
/// anything is reported or built (a queued project job re-verifies its
/// admission). The check runs once per attempt.
pub(crate) async fn build_agent_checked<E>(
    engines: &Engines,
    request: BuildRequest,
    check: impl Fn(&Engines, &ResolvedContainerOptions) -> Result<(), E> + Send + Sync + 'static,
    cancel: &CancellationToken,
    frontend: &mut dyn LaunchReports,
) -> Result<StartGate, E>
where
    E: From<EngineError> + From<CommandError> + Send + 'static,
{
    let (instance, facts) =
        build_unreported(engines, request, check, Some(cancel), frontend).await?;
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
///
/// This is the shared prelaunch boundary of host-settings budget recovery
/// (WI 0165). Each attempt resolves the copy policy through the
/// invocation's [`HostSettingsDecisions`] and stages under it, with the
/// invocation's cancellation reaching the copy. An attempt over its budget
/// has already dropped (and so removed) everything it staged; only that
/// typed failure goes to [`HostSettingsRecovery`], and a decision to retry
/// runs this step again. Admission and preparation are never repeated, and
/// nothing has been built, so no agent starts and no task is delivered
/// twice.
pub(super) async fn build_unreported<E, C>(
    engines: &Engines,
    request: BuildRequest,
    check: C,
    cancel: Option<&CancellationToken>,
    frontend: &mut dyn LaunchReports,
) -> Result<(Box<dyn AgentInstance>, LaunchFacts), E>
where
    E: From<EngineError> + From<CommandError> + Send + 'static,
    C: Fn(&Engines, &ResolvedContainerOptions) -> Result<(), E> + Send + Sync + 'static,
{
    // Resolve again after recovery, but keep conflict delivery scoped to
    // the whole launch rather than replaying it on each internal attempt.
    let resolve = || {
        let (engine, session, agent, options) = (
            request.launch_engine.clone(),
            request.session.clone(),
            request.agent.clone(),
            request.run_opts.clone(),
        );
        async move {
            tokio::task::spawn_blocking(move || {
                engine.agent_workspace_exclusions(&session, &agent, &options)
            })
            .await
            .map_err(|e| {
                EngineError::Other(format!("resolving workspace exclusions failed: {e}"))
            })?
        }
    };
    let resolution = resolve().await.map_err(E::from)?;
    let mut reported = HashSet::new();
    report_workspace_warnings(&resolution, &mut reported, frontend);
    request
        .launch_engine
        .require_workspace_exclusions(&resolution)
        .map_err(E::from)?;
    let check = Arc::new(check);
    let definition = request.definition.definition();
    let profiled = request.run_opts.profile_state.is_some()
        && !definition
            .profile_state
            .as_ref()
            .is_some_and(|s| s.fresh_settings());
    let mut recovered = request.run_opts.host_copy.is_some();
    let mut policy = if profiled {
        None
    } else if recovered {
        request.run_opts.host_copy.clone()
    } else {
        Some(
            request
                .host_settings
                .policy_for(engines, &request.session, &request.agent, &definition)
                .map_err(E::from)?,
        )
    };
    let mut first_attempt = true;
    loop {
        if !first_attempt {
            let resolution = resolve().await.map_err(E::from)?;
            report_workspace_warnings(&resolution, &mut reported, frontend);
            request
                .launch_engine
                .require_workspace_exclusions(&resolution)
                .map_err(E::from)?;
        }
        first_attempt = false;
        let mut attempt = request.clone();
        let staging = CancelFlag::linked(cancel);
        attempt.run_opts.host_copy = policy.clone();
        attempt.run_opts.staging_cancel = staging.flag.clone();
        let (engines_for, check_for) = (engines.clone(), check.clone());
        let (reports, built) = tokio::task::spawn_blocking(move || {
            let mut reports = BufferedLaunchReports::default();
            let built = resolve_and_build(&engines_for, attempt, check_for.as_ref(), &mut reports);
            (reports, built)
        })
        .await
        .map_err(|e| {
            E::from(EngineError::Other(format!(
                "building the agent failed: {e}"
            )))
        })?;
        drop(staging);
        reports.replay(frontend);
        match built {
            Attempt::Built(instance, facts) => {
                if let Some(policy) = policy {
                    report_copy_policy(frontend, &request, &policy, recovered);
                }
                return Ok((instance, facts));
            }
            Attempt::Failed(error) => return Err(error),
            Attempt::OverBudget(report) => {
                let recovery = HostSettingsRecovery {
                    engines,
                    session: &request.session,
                    agent: &request.agent,
                    definition: definition.clone(),
                    decisions: &request.host_settings,
                    context: request.recovery,
                    cancel,
                    after_retry: recovered,
                };
                // Boxed: the recovery flow is rare and large; inlining it would
                // grow every launcher's future (and stack) by its size.
                policy = Some(
                    Box::pin(recovery.resolve(*report, frontend))
                        .await
                        .map_err(E::from)?,
                );
                recovered = true;
            }
        }
    }
}

fn report_workspace_warnings(
    resolution: &crate::data::workspace::WorkspaceExclusionResolution,
    reported: &mut HashSet<String>,
    sink: &mut dyn UserMessageSink,
) {
    resolution.report_warnings(&mut WorkspaceWarnings { reported, sink });
}

struct WorkspaceWarnings<'a> {
    reported: &'a mut HashSet<String>,
    sink: &'a mut dyn UserMessageSink,
}

impl UserMessageSink for WorkspaceWarnings<'_> {
    fn write_message(&mut self, message: UserMessage) {
        if self.reported.insert(message.text.clone()) {
            self.sink.write_message(message);
        }
    }
    fn replay_queued(&mut self) {
        self.sink.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.sink.report_image_stale(warning);
    }
}

/// The one line a launch shows about its copy policy: after a recovery,
/// what the retry changed; otherwise, when paths are left out, how many and
/// by which key (cli.md: launch output never lists excluded paths).
fn report_copy_policy(
    frontend: &mut dyn LaunchReports,
    request: &BuildRequest,
    policy: &crate::data::config::host_settings::HostCopyPolicy,
    recovered: bool,
) {
    let agent = request.agent.as_str();
    let text = if recovered {
        format!(
            "{agent} host settings copied with {}",
            describe_adjustment(policy)
        )
    } else if !policy.exclude().value.is_empty() {
        format!(
            "{agent} host settings: {} left out ({}, {})",
            crate::command::prompts::paths_text(policy.exclude().value.len()),
            policy.exclude().key,
            policy.exclude().source
        )
    } else {
        return;
    };
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: match request.step.as_deref() {
            Some(step) => format!("workflow step '{step}': {text}"),
            None => text,
        },
    });
}

/// One attempt's result. A budget failure is split out before conversion to
/// the caller's error type, by its type: it alone may be recovered.
enum Attempt<E> {
    Built(Box<dyn AgentInstance>, LaunchFacts),
    OverBudget(Box<HostSettingsBudgetExceeded>),
    Failed(E),
}

/// The blocking part of [`build_unreported`], up to the built instance.
/// The facts come back for the caller to report.
fn resolve_and_build<E: From<EngineError>>(
    engines: &Engines,
    request: BuildRequest,
    check: &dyn Fn(&Engines, &ResolvedContainerOptions) -> Result<(), E>,
    reports: &mut dyn LaunchReports,
) -> Attempt<E> {
    let resolved = match request.launch_engine.resolve_agent_options_for(
        &request.session,
        &request.agent,
        &request.definition,
        &request.run_opts,
        &request.credentials,
    ) {
        Ok(resolved) => resolved,
        Err(EngineError::HostSettingsBudget(report)) => return Attempt::OverBudget(report),
        Err(error) => return Attempt::Failed(error.into()),
    };
    let facts = launch_facts(
        &request.agent,
        &request.run_opts,
        engines.runtime.runtime_kind(),
        request.window_step.clone(),
    );
    match build_resolved(engines, request, resolved, check, reports) {
        Ok(instance) => Attempt::Built(instance, facts),
        Err(error) => Attempt::Failed(error),
    }
}

/// Stamp, check, report and build resolved options.
fn build_resolved<E: From<EngineError>>(
    engines: &Engines,
    request: BuildRequest,
    resolved: ResolvedContainerOptions,
    check: &dyn Fn(&Engines, &ResolvedContainerOptions) -> Result<(), E>,
    reports: &mut dyn LaunchReports,
) -> Result<Box<dyn AgentInstance>, E> {
    let BuildRequest {
        agent,
        run_opts,
        policy,
        step,
        identity,
        ..
    } = request;
    let step = step.as_deref();
    let resolved = match identity {
        Some(identity) => identity.stamp(resolved),
        None => resolved,
    };
    check(engines, &resolved)?;
    // Advisory only: at most one aggregated collision report per launch,
    // never a refusal or a prompt.
    for message in SkillReport::partition(&resolved.skill_warnings).messages() {
        reports.write_message(message);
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
    Ok(engines.runtime.build(resolved)?)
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

#[cfg(test)]
mod workspace_warning_tests {
    use super::*;
    use crate::data::config::overlays::{
        DirectorySpec, OverlayOrigin, OverlayPermission, OverlaySource, SourcedOverlay,
        TypedOverlay,
    };
    use crate::data::config::{effective::ConfigLayers, ConfigFile, FileKind};
    use crate::data::workspace::{
        resolve_workspace_exclusions, WorkspaceExclusionDeclarations, WorkspaceExclusionMount,
        WorkspaceExclusionRequest,
    };
    use awman_test_support::{TestCase, TestSandbox};

    #[test]
    fn retries_report_new_conflicts_but_never_replay_an_existing_decision() {
        let s = TestSandbox::for_test(TestCase::component("command::launch::build::workspace_warning_tests::retries_report_new_conflicts_but_never_replay_an_existing_decision"));
        let root = s.work().canonicalize().unwrap();
        let layers = ConfigLayers {
            global: ConfigFile::from_value(
                serde_json::json!({"workspace":{"excludedDirs":["node_modules"]}}),
                FileKind::Global,
            )
            .unwrap(),
            ..Default::default()
        };
        let declarations =
            WorkspaceExclusionDeclarations::from_layers(&layers, None, Some(&root)).unwrap();
        let mounts = [WorkspaceExclusionMount::default_mount(
            &root,
            "/workspace",
            WorkspaceAccess::ReadWrite,
        )];
        let mapping = |guest: &str| SourcedOverlay {
            overlay: TypedOverlay::Directory(DirectorySpec {
                host: root.join("node_modules").to_string_lossy().into_owned(),
                container: guest.into(),
                permission: OverlayPermission::ReadWrite,
            }),
            sources: vec![OverlayOrigin {
                source: OverlaySource::GlobalConfig,
                binding: None,
                file: None,
            }],
        };
        let resolve = |overlays: &[SourcedOverlay]| {
            resolve_workspace_exclusions(WorkspaceExclusionRequest {
                declarations: &declarations,
                mounts: &mounts,
                overlays,
                invoking_cwd: &root,
            })
            .unwrap()
        };
        let mut reported = HashSet::new();
        let mut sink = crate::data::message::RecordingMessageSink::new();
        report_workspace_warnings(&resolve(&[mapping("/alias")]), &mut reported, &mut sink);
        assert!(
            sink.all().is_empty(),
            "an unmatched global entry stays silent"
        );
        // The target appears while recovery is waiting for the user.
        std::fs::create_dir(root.join("node_modules")).unwrap();
        let retry = resolve(&[mapping("/alias")]);
        report_workspace_warnings(&retry, &mut reported, &mut sink);
        report_workspace_warnings(&retry, &mut reported, &mut sink);
        assert_eq!(sink.all().len(), 1);
        report_workspace_warnings(
            &resolve(&[mapping("/alias"), mapping("/another")]),
            &mut reported,
            &mut sink,
        );
        assert_eq!(
            sink.all().len(),
            2,
            "a distinct conflict still reaches the launch sink"
        );
        assert!(sink
            .all()
            .iter()
            .all(|message| message.level == MessageLevel::Warning));
        s.finish();
    }
}
