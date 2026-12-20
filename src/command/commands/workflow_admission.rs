//! Workflow admission: every refusal a workflow can meet, decided before any
//! worktree, image, credential or container exists (design.md "Agent launch
//! pipeline"). A workflow launches several agents, so it admits each of them
//! up front by the same policy resolver `chat` and `exec prompt` use.
//!
//! Static workflows are admitted once before preparation. A dynamic run
//! admits its leader and every agent the leader may choose before the leader
//! runs, then admits the generated workflow inside the leader's repair loop,
//! so the leader can correct anything it got wrong. Squad evaluation admits
//! its leader and pool the same way.

use crate::command::commands::exec_workflow::project::{
    parse_cli_overlays, preflight_project_workflow, resolve_workflow_plan, workflow_launch_agents,
};
use crate::command::commands::exec_workflow::{
    workflow_effective_config, ExecWorkflowCommandFlags,
};
use crate::command::commands::launch_policy::{
    settings_profile, AgentPolicyOutcome, AgentPolicyRequest, LaunchModeDecision, LaunchPolicy,
    ModeRequest,
};
use crate::command::commands::workspace_access::admit_workspace_access;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::config::overlays::{CollectedOverlays, TypedOverlay};
use crate::data::config::EffectiveConfig;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::settings_profile::SettingsProfileName;
use crate::data::workflow_definition::{AgentSource, LaunchedAgent, Workflow, WorkflowStep};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::ResolvedAgent;
use crate::engine::error::EngineError;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

/// The agent definitions one admission check reads, resolved together on
/// the blocking pool ([`WorkflowAdmission::definitions`]): definition and
/// trust files are never read on the executor. A definition that failed to
/// resolve keeps its error until the check that needs it reports it.
pub(crate) struct AgentDefinitions(HashMap<AgentName, Result<ResolvedAgent, EngineError>>);

impl AgentDefinitions {
    /// Resolve `agents` against `session` on the blocking pool. Names that
    /// are not valid agent names are skipped: admission refuses them first.
    pub(crate) async fn resolve(
        engines: &Engines,
        session: &Session,
        agents: impl IntoIterator<Item = AgentName>,
    ) -> Result<Self, CommandError> {
        let mut names: Vec<AgentName> = agents.into_iter().collect();
        names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        names.dedup();
        let (engine, session) = (
            std::sync::Arc::clone(&engines.agent_engine),
            session.clone(),
        );
        crate::command::launch::off_executor(move || {
            Ok(Self(
                names
                    .into_iter()
                    .map(|agent| {
                        let resolved = engine.resolve_definition(&session, &agent);
                        (agent, resolved)
                    })
                    .collect(),
            ))
        })
        .await
    }

    /// `agent`'s definition, or the error resolving it gave. Each error is
    /// reported once: a check stops at its first refusal.
    pub(crate) fn take(&mut self, agent: &AgentName) -> Result<ResolvedAgent, CommandError> {
        match self.0.get(agent) {
            Some(Ok(resolved)) => Ok(resolved.clone()),
            Some(Err(_)) => match self.0.remove(agent) {
                Some(Err(error)) => Err(error.into()),
                _ => unreachable!("the entry was just read as an error"),
            },
            None => Err(CommandError::Other(format!(
                "agent '{agent}' was admitted without resolving its definition; report this \
                 error with the awman version"
            ))),
        }
    }
}

/// The definitions a workflow run's admission admitted, by agent (WI 0142):
/// what the step factory launches every step, retry and `on_failure`
/// remediation from, and the dynamic leader with, instead of reading the
/// definition files again mid-run. Cheap to clone and owned, so it moves
/// into blocking work.
#[derive(Debug, Clone, Default)]
pub(crate) struct AdmittedDefinitions(std::sync::Arc<HashMap<AgentName, ResolvedAgent>>);

impl AdmittedDefinitions {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&AgentName, &ResolvedAgent)> {
        self.0.iter()
    }

    /// Image-only prerequisites may name an agent the workflow never launches.
    /// Resolve only those here; admitted agents always retain their snapshot.
    pub(crate) async fn resolve_for(
        &self,
        engines: &Engines,
        session: &Session,
        agent: &AgentName,
    ) -> Result<ResolvedAgent, EngineError> {
        match self.get(agent) {
            Some(definition) => Ok(definition),
            None => {
                engines
                    .agent_engine
                    .resolve_definition_off_executor(session, agent)
                    .await
            }
        }
    }
    /// The definitions `agents` were admitted with
    /// ([`WorkflowAdmission::check`]); an agent without one is skipped.
    pub(crate) fn of(agents: &[WorkflowAgent]) -> Self {
        Self(std::sync::Arc::new(
            agents
                .iter()
                .filter_map(|a| Some((a.agent.clone(), a.definition.clone()?)))
                .collect(),
        ))
    }

    /// `agent`'s admitted definition, or `None` for an agent this run did
    /// not admit.
    pub(crate) fn get(&self, agent: &AgentName) -> Option<ResolvedAgent> {
        self.0.get(agent).cloned()
    }
}

/// Whether the caller may use owner-local settings profiles, and the
/// command's own profile when it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileScope<'a> {
    /// A caller that does not own the profiles (an API or remote client):
    /// any profile, the command's or a step's, is refused.
    Unowned,
    /// The local owner, with the command's `--settings-profile`, if any.
    Owner(Option<&'a SettingsProfileName>),
}

impl<'a> ProfileScope<'a> {
    /// The scope of a caller: an unowned caller that asked for a profile is
    /// refused here, before anything else.
    pub(crate) fn for_caller(
        owner: bool,
        requested: Option<&'a SettingsProfileName>,
    ) -> Result<Self, CommandError> {
        match (owner, requested) {
            (true, requested) => Ok(Self::Owner(requested)),
            (false, None) => Ok(Self::Unowned),
            (false, Some(_)) => Err(CommandError::ProfileOwnerRequired),
        }
    }

    /// The command's settings profile.
    pub(crate) fn command_profile(self) -> Option<&'a SettingsProfileName> {
        match self {
            Self::Unowned => None,
            Self::Owner(profile) => profile,
        }
    }
}

/// The access every agent of a run gets, decided once by admission and
/// handed to the step factory, so a step launches with exactly the access it
/// was admitted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkflowAccess {
    /// The command's effective access, already narrowed by a read-only
    /// lease engine.
    command: WorkspaceAccess,
    /// A named project's `--plan` makes every project mount read-only
    /// (§22.6).
    named_plan: bool,
}

impl WorkflowAccess {
    pub(crate) fn new(
        session: &Session,
        flags: &ExecWorkflowCommandFlags,
        command: WorkspaceAccess,
    ) -> Self {
        Self {
            command,
            named_plan: session.project_membership().is_some() && flags.plan,
        }
    }

    /// The command's access, before a step's own field narrows it.
    pub(crate) fn command(self) -> WorkspaceAccess {
        self.command
    }

    /// What a named project's plan is resolved with.
    pub(crate) fn plan(self) -> WorkspaceAccess {
        self.under_plan(self.command)
    }

    /// A step's agent: its own field and the command's access combine
    /// (read-only wins), then a named `--plan`.
    pub(crate) fn step(self, step: &WorkflowStep) -> WorkspaceAccess {
        self.under_plan(step.workspace_access(self.command))
    }

    /// A named `--plan` run narrows every repository and the setup mount to
    /// read-only (§22.6).
    fn under_plan(self, access: WorkspaceAccess) -> WorkspaceAccess {
        if self.named_plan {
            WorkspaceAccess::ReadOnly
        } else {
            access
        }
    }

    /// An agent with no access field of its own: an `on_failure`
    /// remediation (launched as a synthetic step), the dynamic leader, and
    /// the agents offered to it.
    pub(crate) fn agent(self) -> WorkspaceAccess {
        self.plan()
    }
}

/// One agent a workflow may launch.
#[derive(Debug, Clone)]
pub(crate) struct WorkflowAgent {
    /// What names it in a refusal (`workflow step 'x'`, `leader`).
    pub label: String,
    pub agent: AgentName,
    pub access: WorkspaceAccess,
    pub model_requested: bool,
    /// The settings profile it runs in.
    pub settings_profile: Option<SettingsProfileName>,
    /// The definition admission judged it by (WI 0142), set once the agent
    /// is admitted: every launch of it builds from this snapshot.
    pub definition: Option<ResolvedAgent>,
}

impl WorkflowAgent {
    /// An agent named outside a workflow file: a dynamic or squad leader (no
    /// settings profile), or an agent offered to it (the command's).
    pub(crate) fn named(
        label: impl Into<String>,
        agent: AgentName,
        access: WorkspaceAccess,
        model_requested: bool,
        settings_profile: Option<SettingsProfileName>,
    ) -> Self {
        Self {
            label: label.into(),
            agent,
            access,
            model_requested,
            settings_profile,
            definition: None,
        }
    }
}

/// What every workflow of one invocation is admitted against.
pub(crate) struct WorkflowAdmission<'a> {
    host_settings: crate::command::launch::HostSettingsDecisions,
    cancel: Option<&'a tokio_util::sync::CancellationToken>,
    recovery: crate::command::launch::RecoveryContext,
    session: &'a Session,
    flags: &'a ExecWorkflowCommandFlags,
    engines: &'a Engines,
    profiles: ProfileScope<'a>,
    access: WorkflowAccess,
    config: EffectiveConfig,
    /// The invocation's configured agent (`--agent`, then repo, then global).
    default_agent: Option<String>,
    /// The command's `--overlay`s, parsed once for admission and the run.
    overlays: Vec<TypedOverlay>,
    /// The command's overlays combined with every standing source, collected
    /// once on first use ([`collected_overlays`]).
    ///
    /// [`collected_overlays`]: Self::collected_overlays
    collected: OnceLock<CollectedOverlays>,
    /// The agents already warned that they fall back from ACP to stdio: the
    /// warning is shown once per agent per invocation, however many steps,
    /// offers or repair attempts admit it.
    acp_fallback_warned: Mutex<HashSet<AgentName>>,
    /// Every definition this admission admitted, by agent: the snapshot each
    /// launch of the run builds from ([`Self::admitted_definitions`]). A later
    /// admission of the same agent (a repaired generated workflow) reuses
    /// the original snapshot.
    admitted: Mutex<HashMap<AgentName, ResolvedAgent>>,
}

impl<'a> WorkflowAdmission<'a> {
    /// `access` is the command's effective access, already narrowed by a
    /// read-only lease engine.
    pub(crate) fn new(
        session: &'a Session,
        flags: &'a ExecWorkflowCommandFlags,
        engines: &'a Engines,
        profiles: ProfileScope<'a>,
        access: WorkspaceAccess,
    ) -> Result<Self, CommandError> {
        let config = workflow_effective_config(session, flags)?;
        Ok(Self {
            session,
            flags,
            engines,
            profiles,
            host_settings: Default::default(),
            cancel: None,
            recovery: crate::command::launch::RecoveryContext::workflow(
                session,
                flags.non_interactive,
            ),
            access: WorkflowAccess::new(session, flags, access),
            default_agent: config.agent(),
            overlays: parse_cli_overlays(session, &flags.overlay)?,
            config,
            collected: OnceLock::new(),
            acp_fallback_warned: Mutex::new(HashSet::new()),
            admitted: Mutex::new(HashMap::new()),
        })
    }

    /// The flags every workflow of the invocation runs with.
    pub(crate) fn flags(&self) -> &ExecWorkflowCommandFlags {
        self.flags
    }

    /// Every definition this admission has admitted so far: what the run's
    /// launches build from.
    pub(crate) fn admitted_definitions(&self) -> AdmittedDefinitions {
        AdmittedDefinitions(std::sync::Arc::new(
            self.admitted
                .lock()
                .expect("admitted definitions lock")
                .clone(),
        ))
    }

    /// The access every agent of the run is admitted and launched with.
    pub(crate) fn access(&self) -> WorkflowAccess {
        self.access
    }

    /// The command's `--overlay`s, parsed.
    pub(crate) fn overlays(&self) -> &[TypedOverlay] {
        &self.overlays
    }

    /// The command's overlays combined with the standing global, repo and
    /// environment sources, collected once: what a dynamic or squad run's
    /// context scopes are admitted against, and the very set its leader is
    /// shown (the prompt's inventory) and launched with (WI 0117).
    pub(crate) fn collected_overlays(&self) -> Result<&CollectedOverlays, CommandError> {
        if let Some(collected) = self.collected.get() {
            return Ok(collected);
        }
        let collected = self.session.collected_overlays_from(
            self.overlays.clone(),
            self.flags.overlay_source,
            None,
            None,
        )?;
        Ok(self.collected.get_or_init(|| collected))
    }

    /// How many steps may run at once.
    pub(crate) fn max_concurrent_steps(&self) -> Option<usize> {
        self.config.max_concurrent_steps()
    }

    /// The invocation's configured agent (`--agent`, then repo, then global):
    /// what a step or remediation that names no agent, in a workflow that
    /// names none, runs.
    pub(crate) fn default_agent(&self) -> Option<&str> {
        self.default_agent.as_deref()
    }

    /// Every agent `workflow` launches ([`Workflow::launched_agents`]): the
    /// one list admission, the prerequisite plan and the Dockerfile check
    /// read.
    pub(crate) fn launched<'w>(
        &'w self,
        workflow: &'w Workflow,
    ) -> Result<Vec<LaunchedAgent<'w>>, CommandError> {
        let paths = crate::data::RepoDockerfilePaths::new(
            crate::engine::image_prep::image_setup_root(self.session).path(),
        );
        Ok(workflow.launched_agents(self.default_agent(), &paths)?)
    }

    /// Each launched agent with the access and settings profile it will run
    /// with. A remediation runs as a synthetic step with no access or profile
    /// field of its own, as the step factory launches it.
    fn agents_of(
        &self,
        workflow: &Workflow,
        launched: &[LaunchedAgent<'_>],
    ) -> Result<Vec<WorkflowAgent>, CommandError> {
        let default_model = self.config.model().is_some() || workflow.model.is_some();
        let command_profile = self.profiles.command_profile();
        launched
            .iter()
            .map(|launched| {
                let (access, profile) = match launched.source {
                    AgentSource::Step(step) => (
                        self.access.step(step),
                        step.settings_profile.as_ref().or(command_profile),
                    ),
                    AgentSource::Remediation(_) => (self.access.agent(), command_profile),
                };
                Ok(WorkflowAgent {
                    label: launched.label.clone(),
                    agent: AgentName::new(launched.agent)?,
                    access,
                    model_requested: launched.model().is_some() || default_model,
                    settings_profile: profile.cloned(),
                    definition: None,
                })
            })
            .collect()
    }

    /// The definitions of `agents`, resolved against the invocation's
    /// session on the blocking pool: what [`check`](Self::check) and
    /// [`check_dynamic`](Self::check_dynamic) admit from.
    pub(crate) async fn definitions(
        &self,
        agents: impl IntoIterator<Item = AgentName>,
    ) -> Result<AgentDefinitions, CommandError> {
        let admitted = self.admitted_definitions();
        let agents: Vec<_> = agents.into_iter().collect();
        let mut definitions = AgentDefinitions::resolve(
            self.engines,
            self.session,
            agents
                .iter()
                .filter(|name| admitted.get(name).is_none())
                .cloned(),
        )
        .await?;
        for agent in agents {
            if let Some(definition) = admitted.get(&agent) {
                definitions.0.insert(agent, Ok(definition));
            }
        }
        Ok(definitions)
    }

    /// The definitions of every agent `launched` names
    /// ([`definitions`](Self::definitions)).
    pub(crate) async fn launched_definitions(
        &self,
        launched: &[LaunchedAgent<'_>],
    ) -> Result<AgentDefinitions, CommandError> {
        let names = launched
            .iter()
            .filter_map(|launched| AgentName::new(launched.agent).ok())
            .collect::<Vec<_>>();
        self.definitions(names).await
    }

    /// Admit a workflow file: runtime (phases and a lease's workflow policy
    /// included), settings profiles, a named project's selectors, scopes and
    /// plan, and every agent it launches (transport, modes, access, profile).
    /// `launched` is the workflow's [`launched`](Self::launched) list, which
    /// the caller has already built for its other checks, and `definitions`
    /// its agents' definitions ([`launched_definitions`]). Returns the
    /// admitted agents.
    ///
    /// [`launched_definitions`]: Self::launched_definitions
    pub(crate) fn check(
        &self,
        workflow: &Workflow,
        launched: &[LaunchedAgent<'_>],
        definitions: &mut AgentDefinitions,
        sink: &mut dyn UserMessageSink,
    ) -> Result<Vec<WorkflowAgent>, CommandError> {
        self.check_runtime(Some(workflow))?;
        for entry in workflow
            .setup
            .iter()
            .map(|e| e.overlays.as_deref())
            .chain(workflow.teardown.iter().map(|e| e.overlays.as_deref()))
        {
            let collected = self.session.collected_overlays_from(
                self.overlays.clone(),
                self.flags.overlay_source,
                workflow.overlays.as_deref(),
                entry,
            )?;
            crate::command::commands::launch_policy::report_docker_requests(
                &collected.docker,
                sink,
            );
        }
        if workflow.uses_settings_profiles(self.profiles.command_profile())
            && self.profiles == ProfileScope::Unowned
        {
            return Err(CommandError::ProfileOwnerRequired);
        }
        // Named projects (WI 0045): `repo` selectors and the context scopes
        // of every overlay list, with the command's `--overlay`s, so none can
        // reach a repository an entry omits.
        preflight_project_workflow(
            workflow,
            self.session,
            &self.overlays,
            self.flags.overlay_source,
        )?;
        let mut agents = self.agents_of(workflow, launched)?;
        workflow.validate_concurrent_profiles(
            self.default_agent(),
            self.profiles.command_profile(),
            self.config.max_concurrent_steps(),
        )?;
        self.check_agents(&mut agents, definitions, sink)?;
        for (agent, launched) in agents.iter().zip(launched) {
            let step_overlays = match launched.source {
                AgentSource::Step(step) => step.overlays.as_deref(),
                AgentSource::Remediation(_) => None,
            };
            // Match the step factory's full overlay collection, including
            // workflow and step additions before any preparation begins.
            let collected = self.session.collected_overlays_from(
                self.overlays.clone(),
                self.flags.overlay_source,
                workflow.overlays.as_deref(),
                step_overlays,
            )?;
            crate::command::commands::launch_policy::report_docker_requests(
                &collected.docker,
                sink,
            );
            self.check_skill_delivery(agent, &collected)?;
        }
        self.check_project(&agents)?;
        Ok(agents)
    }

    /// Admit a dynamic or squad run before its leader runs: the `leader`,
    /// every agent it may choose (`offered`), and the command's context
    /// scopes. The generated workflow is admitted later by [`check`]. A
    /// refusal of the leader itself (its definition, transport, modes,
    /// profile or project support) names where it was configured
    /// (`origin`); the run's own refusals and an offered agent's do not.
    ///
    /// [`check`]: Self::check
    pub(crate) fn check_dynamic(
        &self,
        leader: &WorkflowAgent,
        offered: &[WorkflowAgent],
        origin: &crate::command::commands::workflow_preflight::LeaderOrigin,
        definitions: &mut AgentDefinitions,
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        self.check_runtime(None)?;
        LaunchPolicy::for_session(self.session)
            .require_context_scopes(&self.collected_overlays()?.context_overlays)?;
        self.check_agents(&mut [leader.clone()], definitions, sink)
            .map_err(|error| origin.attribute(error))?;
        self.check_agents(&mut offered.to_vec(), definitions, sink)?;
        let collected = self.collected_overlays()?;
        crate::command::commands::launch_policy::report_docker_requests(&collected.docker, sink);
        self.check_skill_delivery(leader, collected)
            .map_err(|error| origin.attribute(error))?;
        for agent in offered {
            self.check_skill_delivery(agent, collected)?;
        }
        if self.session.project_membership().is_none() {
            return Ok(());
        }
        let Some(plan) = resolve_workflow_plan(
            self.engines,
            self.session,
            self.access.plan(),
            &[],
            &AdmittedDefinitions::default(),
        )?
        else {
            return Ok(());
        };
        let engine = crate::command::commands::workspace_access::agent_engine_for(
            self.access.plan(),
            &self.engines.agent_engine,
        );
        // Workflow agents run over stdio (workflow admission), each checked
        // by the definition it was just admitted with.
        let admitted = self.admitted_definitions();
        let preflight = |agent: &WorkflowAgent| match admitted.get(&agent.agent) {
            Some(definition) => crate::command::project::launch_plan::preflight_project_definition(
                &plan,
                &engine,
                self.session,
                &agent.agent,
                &definition,
                crate::data::config::agents::LaunchMode::Stdio,
            ),
            None => crate::command::project::launch_plan::preflight_project_agent(
                &plan,
                &engine,
                self.session,
                &agent.agent,
                crate::data::config::agents::LaunchMode::Stdio,
            ),
        };
        preflight(leader).map_err(|error| origin.attribute(error))?;
        offered.iter().try_for_each(preflight)
    }

    /// The policy of one admitted agent from its `definition`, resolved off
    /// the executor for the session it launches in (a leader's worktree
    /// session): what its launch applies. It cannot refuse what admission
    /// accepted.
    pub(crate) fn policy(
        &self,
        definition: &ResolvedAgent,
        agent: &WorkflowAgent,
    ) -> Result<AgentPolicyOutcome, CommandError> {
        workflow_agent_policy(
            definition,
            self.flags,
            self.engines,
            &agent.agent,
            agent.access,
            agent.model_requested,
        )
    }

    /// The runtime can host the run: a named project's workspace (on the
    /// daemon that owns its bindings), setup and teardown containers (never
    /// with a command-level read-only workspace), a linked worktree's Git
    /// directory, and a worker lease's workflow policy.
    fn check_runtime(&self, workflow: Option<&Workflow>) -> Result<(), CommandError> {
        if self.session.project_membership().is_some() && self.session.session_type().is_remote() {
            return Err(CommandError::ProjectRemoteMissing {
                reason: "named-project workflows run on the daemon that owns the project bindings"
                    .into(),
            });
        }
        let runtime = self.engines.runtime.as_ref();
        if let Some(workflow) = workflow {
            crate::command::commands::workspace_access::check_workflow_access(
                workflow,
                self.access.command(),
            )?;
            if workflow
                .steps
                .iter()
                .any(|step| self.access.step(step).is_read_only())
            {
                admit_workspace_access(
                    WorkspaceAccess::ReadOnly,
                    self.flags.allow_docker,
                    &self.engines.agent_engine,
                )?;
            }
        }
        crate::command::commands::workspace_access::require_runtime_hosts(
            self.session,
            self.flags.worktree,
            if workflow.is_some_and(|w| {
                w.setup.is_empty()
                    && w.teardown.is_empty()
                    && w.steps.iter().all(|s| self.access.step(s).is_read_only())
            }) {
                WorkspaceAccess::ReadOnly
            } else {
                self.access.command()
            },
            runtime,
        )?;
        let Some(workflow) = workflow else {
            return Ok(());
        };
        if (!workflow.setup.is_empty() || !workflow.teardown.is_empty())
            && runtime.capabilities().kit_declarative
        {
            return Err(CommandError::WorkflowPhasesUnsupported {
                runtime: runtime.display_name().into(),
            });
        }
        crate::command::commands::workspace_access::check_workflow_access(
            workflow,
            self.access.command(),
        )?;
        // A worker lease's workflow (static, generated or resumed) passes its
        // lease's overlay review; lease workflows have no setup or teardown.
        if self.engines.agent_engine.is_lease_workspace() {
            let review = self.engines.lease_workflow_review.as_ref().ok_or_else(|| {
                CommandError::LeaseWorkflowRefused {
                    reason: "lease workflow overlay review is unavailable".into(),
                }
            })?;
            review
                .review(workflow, self.session.env())
                .map_err(|reason| CommandError::LeaseWorkflowRefused { reason })?;
        }
        Ok(())
    }

    fn check_skill_delivery(
        &self,
        agent: &WorkflowAgent,
        collected: &CollectedOverlays,
    ) -> Result<(), CommandError> {
        if let Some(definition) = self.admitted_definitions().get(&agent.agent) {
            crate::command::project::skills::preflight_delivery(
                self.session,
                &agent.agent,
                &definition,
                collected.include_all_skills,
                &collected.named_skills,
            )?;
        }
        Ok(())
    }

    pub(crate) fn with_host_settings(
        mut self,
        decisions: &crate::command::launch::HostSettingsDecisions,
        cancel: &'a tokio_util::sync::CancellationToken,
        squad: bool,
    ) -> Self {
        self.host_settings = decisions.clone();
        self.cancel = Some(cancel);
        self.recovery = crate::command::launch::RecoveryContext::workflow(
            self.session,
            squad || self.flags.non_interactive,
        );
        self
    }

    /// Run once per distinct unprofiled agent, after trust and admission,
    /// outside the frontend lock and the generated-workflow repair budget.
    pub(crate) async fn check_host_settings(
        &self,
        agents: &[WorkflowAgent],
    ) -> Result<(), CommandError> {
        let admitted = self.admitted_definitions();
        let mut checked = HashSet::new();
        for agent in agents {
            if agent.settings_profile.is_some() || !checked.insert(&agent.agent) {
                continue;
            }
            let Some(resolved) = admitted.get(&agent.agent) else {
                continue;
            };
            let definition = resolved.definition();
            let policy = self.host_settings.policy_for(
                self.engines,
                self.session,
                &agent.agent,
                &definition,
            )?;
            let recovery = crate::command::launch::host_settings_recovery::HostSettingsRecovery {
                engines: self.engines,
                session: self.session,
                agent: &agent.agent,
                definition,
                decisions: &self.host_settings,
                context: self.recovery,
                cancel: self.cancel,
                after_retry: false,
            };
            if let Some(report) = recovery.preflight(policy).await? {
                // Interactive workflows ask at the build, never during admission.
                if !self.recovery.authority.may_ask {
                    return Err(recovery.unattended(*report).await);
                }
            }
        }
        Ok(())
    }

    /// A named project's plan, resolved for every agent the run launches
    /// before any worktree exists (the run resolves its real plan from the
    /// prepared checkouts). A Default session has none.
    fn check_project(&self, agents: &[WorkflowAgent]) -> Result<(), CommandError> {
        if self.session.project_membership().is_none() {
            return Ok(());
        }
        let Some(plan) = resolve_workflow_plan(
            self.engines,
            self.session,
            self.access.plan(),
            &[],
            &AdmittedDefinitions::default(),
        )?
        else {
            return Ok(());
        };
        let engine = crate::command::commands::workspace_access::agent_engine_for(
            self.access.plan(),
            &self.engines.agent_engine,
        );
        // Every agent the run can launch (steps, parallel branches and
        // `on_failure` remediations), each judged by the definition it was
        // just admitted with, before any setup command runs: a definition
        // that opted out of projects (`workspace.projects = false`) or
        // cannot receive the project context refuses here. Workflow agents
        // run over stdio.
        let admitted = self.admitted_definitions();
        for agent in workflow_launch_agents(agents) {
            let mode = crate::data::config::agents::LaunchMode::Stdio;
            match admitted.get(&agent) {
                Some(definition) => {
                    crate::command::project::launch_plan::preflight_project_definition(
                        &plan,
                        &engine,
                        self.session,
                        &agent,
                        &definition,
                        mode,
                    )?
                }
                None => crate::command::project::launch_plan::preflight_project_agent(
                    &plan,
                    &engine,
                    self.session,
                    &agent,
                    mode,
                )?,
            }
        }
        Ok(())
    }

    /// Each agent, from its one resolved definition (trust and paradigm):
    /// transport, the native plan route, strict modes, modes it cannot
    /// deliver, mount access and the settings profile's side-effect-free
    /// refusals. Workflow agents run over stdio: the workflow engine owns
    /// each step's execution, which ACP's driver would need to own. The
    /// transport comes from the one launch-mode resolver `chat` uses, with
    /// `agents.launchMode: acp`: an agent that supports ACP refuses the run;
    /// one that does not follows `agents.acpFallback`, warned once per agent.
    fn check_agents(
        &self,
        agents: &mut [WorkflowAgent],
        definitions: &mut AgentDefinitions,
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        let engine = &self.engines.agent_engine;
        for a in agents.iter_mut() {
            let mut admitted = None;
            let mut admit = || -> Result<LaunchModeDecision, CommandError> {
                let resolved = definitions.take(&a.agent)?;
                let launch = match LaunchPolicy::resolve_launch_mode(
                    &self.config,
                    &a.agent,
                    resolved.supports_acp,
                    false,
                ) {
                    Ok(LaunchModeDecision::Acp) => {
                        return Err(CommandError::WorkflowAcpUnsupported {
                            label: a.label.clone(),
                            agent: a.agent.as_str().into(),
                        })
                    }
                    Ok(launch) => launch,
                    Err(EngineError::AcpUnsupported { .. }) => {
                        return Err(CommandError::WorkflowAcpFallbackRefused {
                            label: a.label.clone(),
                            agent: a.agent.as_str().into(),
                        })
                    }
                    Err(e) => return Err(e.into()),
                };
                LaunchPolicy::resolve_agent_policy_for(
                    policy_request(
                        self.flags,
                        &a.agent,
                        admit_workspace_access(a.access, self.flags.allow_docker, engine)?,
                        a.model_requested,
                    ),
                    &resolved,
                    engine,
                )?;
                if let Some(name) = &a.settings_profile {
                    settings_profile::admit(
                        self.session,
                        &a.agent,
                        &settings_profile::ProfileRequest {
                            name: Some(name.clone()),
                            agent_session: None,
                        },
                        &Default::default(),
                        &resolved,
                        self.engines.runtime.as_ref(),
                    )?;
                }
                admitted = Some(resolved);
                Ok(launch)
            };
            let launch = admit().map_err(|e| name_refusal(e, &a.label))?;
            if launch == LaunchModeDecision::StdioWithFallbackWarning
                && self
                    .acp_fallback_warned
                    .lock()
                    .expect("ACP fallback warnings lock")
                    .insert(a.agent.clone())
            {
                sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!("workflow: {}", LaunchPolicy::acp_fallback_warning(&a.agent)),
                });
            }
            if let Some(definition) = admitted {
                self.admitted
                    .lock()
                    .expect("admitted definitions lock")
                    .insert(a.agent.clone(), definition.clone());
                a.definition = Some(definition);
            }
        }
        Ok(())
    }
}

/// The policy request of one workflow agent, fed the command's flags.
fn policy_request<'r>(
    flags: &ExecWorkflowCommandFlags,
    agent: &'r AgentName,
    workspace_access: WorkspaceAccess,
    model_requested: bool,
) -> AgentPolicyRequest<'r> {
    AgentPolicyRequest {
        agent,
        plan: flags.plan,
        yolo: ModeRequest {
            value: flags.yolo,
            explicit: flags.yolo_authorized,
        },
        auto: ModeRequest {
            value: flags.auto,
            explicit: flags.auto_explicit,
        },
        workspace_access,
        launch: LaunchModeDecision::Stdio,
        non_interactive: flags.non_interactive,
        model_requested,
        allow_docker: flags.allow_docker,
    }
}

/// The policy of one agent a workflow launches, fed the command's flags.
/// Admission decides it for every agent up front; the step factory resolves
/// it again for the run options and reports, where it can no longer refuse.
pub(crate) fn workflow_agent_policy(
    definition: &crate::engine::agent::registry::ResolvedAgent,
    flags: &ExecWorkflowCommandFlags,
    engines: &Engines,
    agent: &AgentName,
    access: WorkspaceAccess,
    model_requested: bool,
) -> Result<AgentPolicyOutcome, CommandError> {
    LaunchPolicy::resolve_agent_policy_for(
        policy_request(
            flags,
            agent,
            admit_workspace_access(access, flags.allow_docker, &engines.agent_engine)?,
            model_requested,
        ),
        definition,
        &engines.agent_engine,
    )
}

/// A refusal names the agent it refused; typed refusals keep their type.
pub(crate) fn name_refusal(error: CommandError, label: &str) -> CommandError {
    match error {
        CommandError::Engine(EngineError::AgentModeUnsupported {
            agent,
            mode,
            reason,
        }) => CommandError::Engine(EngineError::AgentModeUnsupported {
            agent,
            mode,
            reason: format!("{label}: {reason}"),
        }),
        CommandError::Engine(EngineError::NativePlanRouteUnsupported {
            agent,
            route,
            reason,
        }) => CommandError::Engine(EngineError::NativePlanRouteUnsupported {
            agent,
            route,
            reason: format!("{label}: {reason}"),
        }),
        CommandError::Engine(EngineError::AgentModeConflict {
            agent,
            selector,
            origin,
            reason,
        }) => CommandError::Engine(EngineError::AgentModeConflict {
            agent,
            selector,
            origin,
            reason: format!("{label}: {reason}"),
        }),
        CommandError::Engine(EngineError::NativeResumeUnsupported { agent, reason }) => {
            CommandError::Engine(EngineError::NativeResumeUnsupported {
                agent,
                reason: format!("{label}: {reason}"),
            })
        }
        // Every other refusal either names the agent itself
        // (`PlanModeUnsupported`, `WorkflowAcpFallbackRefused`) or is not
        // about one agent.
        other => other,
    }
}

#[cfg(test)]
#[path = "workflow_admission_contracts.rs"]
mod contracts;
