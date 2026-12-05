//! Workflow admission: every refusal a workflow can meet, decided before any
//! worktree, image, credential or container exists (design.md "Agent launch
//! pipeline"). A workflow launches several agents, so it admits each of them
//! up front by the same policy resolver `chat` and `exec prompt` use.
//!
//! Static workflows are admitted once before preparation. A dynamic run
//! admits its leader and every agent the leader may choose before the leader
//! runs, then admits the generated workflow inside the leader's repair loop,
//! so the leader can correct anything it got wrong.

use crate::command::commands::exec_workflow::{
    workflow_effective_config, ExecWorkflowCommandFlags,
};
use crate::command::commands::launch_policy::{
    AgentPolicyOutcome, AgentPolicyRequest, LaunchModeDecision, LaunchPolicy, ModeRequest,
};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::config::agents::{AcpFallback, LaunchMode};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::{AgentName, Session, FALLBACK_AGENT};
use crate::data::settings_profile::SettingsProfileName;
use crate::data::workflow_definition::Workflow;
use crate::data::workspace::WorkspaceAccess;
use crate::engine::error::EngineError;

const WORKFLOW_ACP_UNSUPPORTED: &str =
    "ACP launch mode is not yet supported for workflow steps; run the agent over ACP \
     with `awman chat` or `awman exec prompt`, or set launchMode: stdio for workflows";

/// One agent a workflow may launch.
pub(crate) struct WorkflowAgent {
    /// What names it in a refusal (`workflow step 'x'`, `leader`).
    pub label: String,
    pub agent: AgentName,
    pub access: WorkspaceAccess,
    pub model_requested: bool,
}

impl WorkflowAgent {
    /// An agent named outside a workflow file: a dynamic run's leader, or an
    /// agent offered to it.
    pub(crate) fn named(
        label: impl Into<String>,
        agent: AgentName,
        access: WorkspaceAccess,
    ) -> Self {
        Self {
            label: label.into(),
            agent,
            access,
            model_requested: true,
        }
    }
}

/// What every workflow of one invocation is admitted against.
pub(crate) struct WorkflowAdmission<'a> {
    session: &'a Session,
    flags: &'a ExecWorkflowCommandFlags,
    engines: &'a Engines,
    settings_profile: Option<&'a SettingsProfileName>,
    access: WorkspaceAccess,
}

impl<'a> WorkflowAdmission<'a> {
    pub(crate) fn new(
        session: &'a Session,
        flags: &'a ExecWorkflowCommandFlags,
        engines: &'a Engines,
        settings_profile: Option<&'a SettingsProfileName>,
        access: WorkspaceAccess,
    ) -> Self {
        Self {
            session,
            flags,
            engines,
            settings_profile,
            access,
        }
    }

    /// The invocation's configured agent (`--agent`, then repo, then global).
    fn default_agent(&self) -> Result<Option<String>, CommandError> {
        Ok(workflow_effective_config(self.session, self.flags)?.agent())
    }

    /// Every step and `on_failure` agent of `workflow`, by the one precedence
    /// ([`Workflow::step_agent`]), under the command's access.
    pub(crate) fn agents_of(
        &self,
        workflow: &Workflow,
    ) -> Result<Vec<WorkflowAgent>, CommandError> {
        let config = workflow_effective_config(self.session, self.flags)?;
        let default = config.agent();
        let default_model = config.model().is_some() || workflow.model.is_some();
        let mut agents = Vec::new();
        for step in &workflow.steps {
            let name = workflow
                .step_agent(step, default.as_deref())
                .ok_or_else(|| {
                    CommandError::Other(format!(
                        "workflow step '{}' resolves to no agent",
                        step.name
                    ))
                })?;
            agents.push(WorkflowAgent {
                label: format!("workflow step '{}'", step.name),
                agent: AgentName::new(name)?,
                access: step.workspace_access(self.access),
                model_requested: step.model.is_some() || default_model,
            });
        }
        for remediation in workflow.remediations() {
            let name = workflow
                .remediation_agent(remediation, default.as_deref())
                .unwrap_or(FALLBACK_AGENT);
            agents.push(WorkflowAgent {
                label: "on_failure agent".into(),
                agent: AgentName::new(name)?,
                access: self.access,
                model_requested: remediation.model.is_some() || default_model,
            });
        }
        Ok(agents)
    }

    /// Admit a workflow file: runtime, mount access, transport, settings
    /// profiles and every agent it launches.
    pub(crate) fn check(
        &self,
        workflow: &Workflow,
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        self.check_runtime(Some(workflow))?;
        crate::command::commands::workspace_access::preflight_workflow_access(
            workflow,
            self.access,
            self.flags.allow_docker,
            self.engines.runtime.as_ref(),
        )?;
        let agents = self.agents_of(workflow)?;
        self.check_transport(&agents, sink)?;
        workflow
            .validate_concurrent_profiles(
                self.default_agent()?.as_deref(),
                self.settings_profile,
                workflow_effective_config(self.session, self.flags)?.max_concurrent_steps(),
            )
            .map_err(CommandError::from)?;
        self.check_agents(&agents)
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
        self.check_transport(agents, sink)?;
        self.check_agents(agents)
    }

    /// The runtime can host the run: a named project's workspace, setup and
    /// teardown containers, and a linked worktree's Git directory.
    fn check_runtime(&self, workflow: Option<&Workflow>) -> Result<(), CommandError> {
        let runtime = self.engines.runtime.as_ref();
        let caps = runtime.capabilities();
        let name = runtime.display_name();
        if self.session.project_membership().is_some() && !caps.project_workspace() {
            return Err(CommandError::ProjectRuntimeUnsupported {
                runtime: name.into(),
            });
        }
        if workflow.is_some_and(|w| !w.setup.is_empty() || !w.teardown.is_empty())
            && caps.kit_declarative
        {
            return Err(CommandError::Other(format!(
                "the {name} runtime cannot run workflow setup or teardown containers"
            )));
        }
        if self.flags.worktree
            && self.session.project_membership().is_none()
            && !caps.arbitrary_host_mounts
        {
            return Err(CommandError::Other(format!(
                "the {name} runtime cannot mount a linked worktree's Git directory"
            )));
        }
        Ok(())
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
        let config = workflow_effective_config(self.session, self.flags)?;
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
                    "{}: agent '{}' does not support ACP",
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

    /// Native plan route, strict modes, modes an agent cannot deliver and
    /// mount access, for each agent.
    fn check_agents(&self, agents: &[WorkflowAgent]) -> Result<(), CommandError> {
        for a in agents {
            workflow_agent_policy(
                self.session,
                self.flags,
                self.engines,
                &a.agent,
                a.access,
                a.model_requested,
            )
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

/// A refusal names the agent it refused; typed refusals keep their type.
fn name_refusal(error: CommandError, label: &str) -> CommandError {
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
        other => other,
    }
}

#[cfg(test)]
#[path = "workflow_admission_contracts.rs"]
mod contracts;
