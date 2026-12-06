//! Workflow admission: every refusal a workflow can meet, decided before any
//! worktree, image, credential or container exists (design.md "Agent launch
//! pipeline"). A workflow launches several agents, so it admits each of them
//! up front by the same policy resolver `chat` and `exec prompt` use.
//!
//! Static workflows are admitted once before preparation. A dynamic run
//! admits its leader and every agent the leader may choose before the leader
//! runs, then admits the generated workflow inside the leader's repair loop,
//! so the leader can correct anything it got wrong.

use crate::command::commands::exec_workflow::project::{
    parse_cli_overlays, preflight_before_worktrees, preflight_project_workflow,
    project_plan_access, workflow_launch_agents,
};
use crate::command::commands::exec_workflow::{
    workflow_effective_config, ExecWorkflowCommandFlags,
};
use crate::command::commands::launch_policy::{
    settings_profile, AgentPolicyOutcome, AgentPolicyRequest, LaunchModeDecision, LaunchPolicy,
    ModeRequest,
};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::config::agents::{AcpFallback, LaunchMode};
use crate::data::config::EffectiveConfig;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session};
use crate::data::settings_profile::SettingsProfileName;
use crate::data::workflow_definition::{Workflow, WorkflowStep};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::error::EngineError;

const WORKFLOW_ACP_UNSUPPORTED: &str =
    "ACP launch mode is not yet supported for workflow steps; run the agent over ACP \
     with `awman chat` or `awman exec prompt`, or run workflows over stdio with \
     `awman config set agents.launchMode stdio`";

/// One agent a workflow may launch.
pub(crate) struct WorkflowAgent {
    /// What names it in a refusal (`workflow step 'x'`, `leader`).
    pub label: String,
    pub agent: AgentName,
    pub access: WorkspaceAccess,
    pub model_requested: bool,
    /// The settings profile it runs in.
    pub settings_profile: Option<SettingsProfileName>,
}

impl WorkflowAgent {
    /// An agent named outside a workflow file: a dynamic run's leader (no
    /// settings profile), or an agent offered to it (the command's).
    pub(crate) fn named(
        label: impl Into<String>,
        agent: AgentName,
        access: WorkspaceAccess,
        settings_profile: Option<SettingsProfileName>,
    ) -> Self {
        Self {
            label: label.into(),
            agent,
            access,
            model_requested: true,
            settings_profile,
        }
    }
}

/// What every workflow of one invocation is admitted against.
pub(crate) struct WorkflowAdmission<'a> {
    session: &'a Session,
    flags: &'a ExecWorkflowCommandFlags,
    engines: &'a Engines,
    settings_profile: Option<&'a SettingsProfileName>,
    /// Whether the caller may use owner-local settings profiles.
    profile_owner: bool,
    access: WorkspaceAccess,
    config: EffectiveConfig,
}

impl<'a> WorkflowAdmission<'a> {
    /// `access` is the command's effective access, already narrowed by a
    /// read-only lease engine.
    pub(crate) fn new(
        session: &'a Session,
        flags: &'a ExecWorkflowCommandFlags,
        engines: &'a Engines,
        settings_profile: Option<&'a SettingsProfileName>,
        profile_owner: bool,
        access: WorkspaceAccess,
    ) -> Result<Self, CommandError> {
        Ok(Self {
            session,
            flags,
            engines,
            settings_profile,
            profile_owner,
            access,
            config: workflow_effective_config(session, flags)?,
        })
    }

    /// The flags every workflow of the invocation runs with.
    pub(crate) fn flags(&self) -> &ExecWorkflowCommandFlags {
        self.flags
    }

    /// The command's access, before a step's own field narrows it.
    pub(crate) fn access(&self) -> WorkspaceAccess {
        self.access
    }

    /// How many steps may run at once.
    pub(crate) fn max_concurrent_steps(&self) -> Option<usize> {
        self.config.max_concurrent_steps()
    }

    /// The invocation's configured agent (`--agent`, then repo, then global):
    /// what a step or remediation that names no agent, in a workflow that
    /// names none, runs.
    pub(crate) fn default_agent(&self) -> Option<String> {
        self.config.agent()
    }

    /// A named project's `--plan` makes every project mount read-only.
    fn named_plan(&self) -> bool {
        self.session.project_membership().is_some() && self.flags.plan
    }

    /// Every step and `on_failure` agent of `workflow`
    /// ([`Workflow::launched_agents`]), each with the access and settings
    /// profile it will run with.
    pub(crate) fn agents_of(
        &self,
        workflow: &Workflow,
    ) -> Result<Vec<WorkflowAgent>, CommandError> {
        let default = self.default_agent();
        let default_model = self.config.model().is_some() || workflow.model.is_some();
        let paths = crate::data::RepoDockerfilePaths::new(
            crate::command::commands::workflow_preflight::workflow_setup_root(self.session),
        );
        let launched = workflow.launched_agents(default.as_deref(), &paths)?;
        // In `launched_agents` order: the steps, then the remediations. A
        // remediation runs as a synthetic step with no access or profile
        // field of its own, as the step factory launches it.
        let steps = workflow.steps.iter().map(|s| (Some(s), s.model.is_some()));
        let remediations = workflow
            .remediations()
            .map(|(_, r)| (None, r.model.is_some()));
        launched
            .into_iter()
            .zip(steps.chain(remediations))
            .map(|((label, name), (step, model))| {
                Ok(WorkflowAgent {
                    label,
                    agent: AgentName::new(name)?,
                    access: match step {
                        Some(step) => step_access(step, self.access, self.named_plan()),
                        None => project_plan_access(self.access, self.named_plan()),
                    },
                    model_requested: model || default_model,
                    settings_profile: step
                        .and_then(|s| s.settings_profile.as_ref())
                        .or(self.settings_profile)
                        .cloned(),
                })
            })
            .collect()
    }

    /// Admit a workflow file: runtime, settings profiles, a named project's
    /// selectors, scopes and plan, mount access, transport and every agent
    /// it launches. Returns the admitted agents.
    pub(crate) fn check(
        &self,
        workflow: &Workflow,
        sink: &mut dyn UserMessageSink,
    ) -> Result<Vec<WorkflowAgent>, CommandError> {
        self.check_runtime(Some(workflow))?;
        self.check_profile_owner(Some(workflow))?;
        // Named projects (WI 0045): `repo` selectors and the context scopes
        // of every overlay list, with the command's `--overlay`s, so none can
        // reach a repository an entry omits.
        preflight_project_workflow(
            workflow,
            self.session,
            &parse_cli_overlays(self.session, &self.flags.overlay)?,
        )?;
        crate::command::commands::workspace_access::preflight_workflow_access(
            workflow,
            self.access,
            self.flags.allow_docker,
            self.engines.runtime.as_ref(),
        )?;
        let agents = self.agents_of(workflow)?;
        self.check_transport(&agents, sink)?;
        workflow.validate_concurrent_profiles(
            self.default_agent().as_deref(),
            self.settings_profile,
            self.config.max_concurrent_steps(),
        )?;
        self.check_agents(&agents)?;
        self.check_project(&agents)?;
        Ok(agents)
    }

    /// Admit a dynamic run before its leader runs: the leader and every agent
    /// it may choose. The generated workflow is admitted later by [`check`].
    ///
    /// [`check`]: Self::check
    pub(crate) fn check_dynamic(
        &self,
        agents: &[WorkflowAgent],
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        self.check_runtime(None)?;
        self.check_profile_owner(None)?;
        self.check_transport(agents, sink)?;
        self.check_agents(agents)?;
        self.check_project(agents)
    }

    /// The runtime can host the run: a named project's workspace (on the
    /// daemon that owns its bindings), setup and teardown containers, and a
    /// linked worktree's Git directory.
    fn check_runtime(&self, workflow: Option<&Workflow>) -> Result<(), CommandError> {
        let runtime = self.engines.runtime.as_ref();
        let caps = runtime.capabilities();
        let name = runtime.display_name();
        let named_project = self.session.project_membership().is_some();
        if named_project && self.session.session_type().is_remote() {
            return Err(CommandError::ProjectRemoteMissing {
                reason: "named-project workflows run on the daemon that owns the project bindings"
                    .into(),
            });
        }
        if named_project && !caps.project_workspace() {
            return Err(CommandError::ProjectRuntimeUnsupported {
                runtime: name.into(),
            });
        }
        if workflow.is_some_and(|w| !w.setup.is_empty() || !w.teardown.is_empty())
            && caps.kit_declarative
        {
            return Err(CommandError::WorkflowPhasesUnsupported {
                runtime: name.into(),
            });
        }
        if self.flags.worktree && !named_project && !caps.arbitrary_host_mounts {
            return Err(CommandError::Other(format!(
                "the {name} runtime cannot mount a linked worktree's Git directory"
            )));
        }
        Ok(())
    }

    /// Owner-local settings profiles (the command's, or a step's) need a
    /// caller that owns them.
    fn check_profile_owner(&self, workflow: Option<&Workflow>) -> Result<(), CommandError> {
        let uses_profiles = self.settings_profile.is_some()
            || workflow.is_some_and(|w| w.steps.iter().any(|s| s.settings_profile.is_some()));
        if uses_profiles && !self.profile_owner {
            return Err(CommandError::ProfileOwnerRequired);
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
        preflight_before_worktrees(
            self.engines,
            self.session,
            project_plan_access(self.access, self.flags.plan),
            &workflow_launch_agents(agents),
            &self.flags.overlay,
        )
    }

    /// Workflow agents run over stdio: the workflow engine owns each step's
    /// execution, which ACP's driver would need to own. With
    /// `agents.launchMode: acp`, an agent that supports ACP refuses the run;
    /// one that does not follows `agents.acpFallback` as `chat` does.
    fn check_transport(
        &self,
        agents: &[WorkflowAgent],
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        let config = &self.config;
        if config.launch_mode() != LaunchMode::Acp {
            return Ok(());
        }
        for a in agents {
            let definition =
                crate::engine::agent::AgentRegistry::resolve_for_session(self.session, &a.agent)?;
            if definition.supports_acp {
                return Err(EngineError::NotImplemented(WORKFLOW_ACP_UNSUPPORTED).into());
            }
            if config.acp_fallback() == AcpFallback::Error {
                return Err(CommandError::Other(format!(
                    "{}: agent '{}' does not support ACP; run workflows over stdio with \
                     `awman config set agents.launchMode stdio`, or let agents without ACP \
                     fall back to stdio with `awman config set agents.acpFallback stdio`",
                    a.label,
                    a.agent.as_str()
                )));
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "{}: agent '{}' does not support ACP; falling back to stdio — see \
                     agents.acpFallback",
                    a.label,
                    a.agent.as_str()
                ),
            });
        }
        Ok(())
    }

    /// Native plan route, strict modes, modes an agent cannot deliver, mount
    /// access and the settings profile's side-effect-free refusals, for each
    /// agent.
    fn check_agents(&self, agents: &[WorkflowAgent]) -> Result<(), CommandError> {
        let runtime = self.engines.runtime.as_ref();
        for a in agents {
            workflow_agent_policy(
                self.session,
                self.flags,
                self.engines,
                &a.agent,
                a.access,
                a.model_requested,
            )
            .and_then(|_| {
                let Some(name) = &a.settings_profile else {
                    return Ok(());
                };
                let definition = self
                    .engines
                    .agent_engine
                    .resolve_definition(self.session, &a.agent)?;
                settings_profile::admit(
                    self.session,
                    &a.agent,
                    &settings_profile::ProfileRequest {
                        name: Some(name.clone()),
                        agent_session: None,
                    },
                    &Default::default(),
                    &definition,
                    runtime,
                )
            })
            .map_err(|e| name_refusal(e, &a.label))?;
        }
        Ok(())
    }
}

/// The policy of one agent a workflow launches, fed the command's flags.
/// Admission runs it for every agent up front; the step factory runs it again
/// for the run options and reports, where it can no longer refuse.
pub(crate) fn workflow_agent_policy(
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    engines: &Engines,
    agent: &AgentName,
    access: WorkspaceAccess,
    model_requested: bool,
) -> Result<AgentPolicyOutcome, CommandError> {
    LaunchPolicy::for_session(session).resolve_agent_policy(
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
            requested_access: access,
            launch: LaunchModeDecision::Stdio,
            allow_docker: flags.allow_docker,
            non_interactive: flags.non_interactive,
            model_requested,
        },
        &engines.agent_engine,
    )
}

/// The access one workflow step's agent runs with: the step's own field and
/// the command's access combine (read-only wins), and a named project's
/// `--plan` makes every project mount read-only (§22.6). Admission and the
/// step factory both use this, so a refusal admission would raise is never
/// first met mid-run.
pub(crate) fn step_access(
    step: &WorkflowStep,
    command: WorkspaceAccess,
    named_plan: bool,
) -> WorkspaceAccess {
    project_plan_access(step.workspace_access(command), named_plan)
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
        // (`PlanModeUnsupported`) or is not about one agent.
        other => other,
    }
}

#[cfg(test)]
#[path = "workflow_admission_contracts.rs"]
mod contracts;
