//! The complete, immutable scope of one workflow startup preflight.
//!
//! Static runs select their resolved step agents; dynamic runs select the
//! leader and every agent offered to it. Both feed the same engine probes,
//! report and preparation phase. Generated workflows may narrow this scope,
//! never expand it after the user has reviewed it.

use crate::command::commands::exec_workflow::{
    workflow_effective_config, ExecWorkflowCommandFlags,
};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::headless::HeadlessDefaults;
use crate::data::message::UserMessageSink;
use crate::data::session::Session;
use crate::data::workflow_definition::Workflow;
use crate::data::workflow_prerequisites::{
    PrerequisiteNeed, PrerequisiteStatus, WorkflowPrerequisite, WorkflowPrerequisiteReport,
    WorkflowPrerequisites,
};
use crate::engine::agent_runtime::ImageAcquisition;

pub(crate) struct WorkflowPreflightPlan {
    pub needs: WorkflowPrerequisites,
    default_agent: String,
    pub(crate) definitions: crate::command::commands::workflow_admission::AdmittedDefinitions,
    /// Images already prepared and verified during this invocation.
    pub(crate) prepared_image_agents: Vec<String>,
    /// A dynamic run's leader and where it was configured: a failure to
    /// prepare its image names that origin.
    leader: Option<(
        String,
        crate::command::commands::workflow_preflight::LeaderOrigin,
    )>,
}

impl WorkflowPreflightPlan {
    /// The scope of a workflow file: `launched` is its
    /// [`Workflow::launched_agents`] list (the one admission reads), and
    /// `default_agent` the invocation's configured agent.
    pub fn for_workflow(
        workflow: &Workflow,
        launched: &[crate::data::workflow_definition::LaunchedAgent<'_>],
        session: &Session,
        default_agent: Option<&str>,
    ) -> Self {
        let mut agents: Vec<String> = launched.iter().map(|a| a.agent.to_owned()).collect();
        if (!workflow.setup.is_empty() || !workflow.teardown.is_empty())
            && session.effective_config().base_image().is_none()
            && session.effective_config().runtime_selection()
                == Ok(crate::data::config::RuntimeSelection::BuiltinExperimental)
        {
            agents.push(session.configured_agent().as_str().to_owned());
        }
        Self::new(
            WorkflowPrerequisites::from_workflow(
                &crate::command::commands::exec_workflow::project::primary_prerequisite_workflow(
                    workflow, session,
                ),
            ),
            agents,
            default_agent.map_or_else(
                || session.configured_agent().as_str().to_owned(),
                str::to_owned,
            ),
            session,
        )
    }

    /// The scope of a fresh dynamic run: `agents` (the offered agents) and
    /// its `leader`.
    pub fn dynamic(
        mut agents: Vec<String>,
        leader: Option<&crate::command::commands::workflow_preflight::LeaderChoice>,
        session: &Session,
        flags: &ExecWorkflowCommandFlags,
    ) -> Result<Self, CommandError> {
        let default_agent = workflow_effective_config(session, flags)?
            .agent()
            .unwrap_or_else(|| session.configured_agent().as_str().to_owned());
        if session.effective_config().base_image().is_none()
            && session.effective_config().runtime_selection()
                == Ok(crate::data::config::RuntimeSelection::BuiltinExperimental)
        {
            agents.push(session.configured_agent().as_str().to_owned());
        }
        agents.extend(leader.map(|leader| leader.agent.as_str().to_owned()));
        let mut plan = Self::new(
            WorkflowPrerequisites::assume_all(),
            agents,
            default_agent,
            session,
        );
        plan.leader =
            leader.map(|leader| (leader.agent.as_str().to_owned(), leader.origin.clone()));
        Ok(plan)
    }

    fn new(
        mut needs: WorkflowPrerequisites,
        mut agents: Vec<String>,
        default_agent: String,
        session: &Session,
    ) -> Self {
        agents.sort();
        agents.dedup();
        for agent in agents {
            needs.merge_needs(PrerequisiteNeed {
                prerequisite: WorkflowPrerequisite::AgentImage {
                    tag: session.agent_image_tag(&agent),
                    agent,
                },
                needed_by: vec![],
            });
        }
        Self {
            needs,
            default_agent,
            leader: None,
            definitions: Default::default(),
            prepared_image_agents: Vec::new(),
        }
    }

    /// Every agent whose image this plan reviews.
    pub fn image_agents(&self) -> Result<Vec<crate::data::session::AgentName>, CommandError> {
        self.needs
            .needs
            .iter()
            .filter_map(|need| match &need.prerequisite {
                WorkflowPrerequisite::AgentImage { agent, .. } => {
                    Some(crate::data::session::AgentName::new(agent).map_err(CommandError::from))
                }
                _ => None,
            })
            .collect()
    }

    /// Prepare missing and stale images advertised by the collected report.
    /// Interactive Continue authorizes these advertised actions. Unattended
    /// runs use the same agent-setup mode defaults as other launch commands.
    /// `images_prepared`: the caller already made every image ready (a squad
    /// run), so each is only reported. Every image lookup runs on the
    /// blocking pool. A fired `cancel` (the run's) stops the builds and ends
    /// preparation with [`CommandError::Aborted`], never an unresolved
    /// prerequisite.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_images(
        &self,
        report: &mut WorkflowPrerequisiteReport,
        engines: &Engines,
        session: &Session,
        headless: Option<HeadlessDefaults>,
        images_prepared: bool,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut dyn UserMessageSink,
    ) -> Result<(), CommandError> {
        let acquisition = engines.runtime.capabilities().image_acquisition;
        if images_prepared {
            for check in &mut report.checks {
                Self::record_image_readiness(check, engines, session).await;
            }
            return Ok(());
        }
        // WI 0163: installed images whose inputs label no longer matches the
        // working tree are rebuilt before the run (warn-and-continue on a
        // failed rebuild); the missing ones are prepared below.
        let agents: Vec<String> = report
            .checks
            .iter()
            .filter_map(|check| match &check.prerequisite {
                WorkflowPrerequisite::AgentImage { agent, .. }
                    if !self.prepared_image_agents.contains(agent) =>
                {
                    Some(agent.clone())
                }
                _ => None,
            })
            .collect();
        if !agents.is_empty() {
            crate::command::commands::workflow_preflight::refresh_stale_workflow_images(
                engines,
                session,
                &agents,
                cancel,
                sink,
                None,
                &self.definitions,
            )
            .await?;
        }
        let agent_engine = &engines.agent_engine;
        for index in 0..report.checks.len() {
            let WorkflowPrerequisite::AgentImage { agent, tag } =
                report.checks[index].prerequisite.clone()
            else {
                continue;
            };
            if cancel.is_cancelled() {
                return Err(CommandError::Aborted);
            }
            if self.prepared_image_agents.contains(&agent) {
                Self::record_image_readiness(&mut report.checks[index], engines, session).await;
                continue;
            }
            // A stale installed image is not a missing image. In particular,
            // headless missing-image policy must not block refresh or retry a
            // failed refresh that deliberately retained the old image.
            let present = agent_engine.image_installed(&tag).await?;
            // Importing runtimes also validate a cached image's source
            // provenance against this invocation's effective configuration.
            if !present || acquisition == ImageAcquisition::Import {
                let runtime = engines.runtime.clone();
                tokio::task::spawn_blocking(move || runtime.availability())
                    .await
                    .map_err(|e| {
                        crate::engine::error::EngineError::Other(format!(
                            "runtime availability worker failed: {e}"
                        ))
                    })??;
            }
            if let Some(defaults) = headless
                .as_ref()
                .filter(|_| !present && acquisition == ImageAcquisition::Build)
            {
                let default_available = agent_engine
                    .image_installed(&session.agent_image_tag(&self.default_agent))
                    .await
                    .unwrap_or(false);
                if !defaults.agent_setup(default_available) {
                    return Err(CommandError::WorkflowPrerequisitesUnresolved {
                        report: Box::new(report.clone()),
                    });
                }
            }
            // The one Layer 1 entry decides the rest, as for a launch: an
            // installed image is kept, a missing one built; a repository's
            // project base must already be installed, a project-owned setup
            // folder's is built when missing; the image's CLI is checked.
            if let Err(error) =
                crate::command::commands::workflow_preflight::ensure_agent_image_with_build_output(
                    engines,
                    &agent,
                    session,
                    cancel,
                    sink,
                    None,
                    &self.definitions,
                )
                .await
            {
                // A cancelled run is not an unresolved prerequisite.
                if matches!(error, CommandError::Aborted) {
                    return Err(error);
                }
                let check = &mut report.checks[index];
                check.status = PrerequisiteStatus::Missing;
                check.explanation = error.to_string();
                // Name the full config keys and files that give the image a
                // source. Only when configuration has none: a configured
                // source that failed keeps its own error. Never prompts.
                if acquisition == ImageAcquisition::Import {
                    let is_default = agent == session.configured_agent().as_str();
                    if let Some(guidance) =
                        crate::data::config::image_source_setup::missing_image_source_guidance(
                            session, &tag, &agent, is_default,
                        )
                    {
                        check.explanation = guidance;
                    }
                }
                let error = CommandError::WorkflowPrerequisitesUnresolved {
                    report: Box::new(report.clone()),
                };
                return Err(match &self.leader {
                    Some((leader, origin)) if *leader == agent => origin.attribute(error),
                    _ => error,
                });
            }
            Self::record_image_readiness(&mut report.checks[index], engines, session).await;
        }
        Ok(())
    }

    /// Report the result of preparation for an image check (any other check
    /// is left as is), decided on the blocking pool.
    async fn record_image_readiness(
        check: &mut crate::data::workflow_prerequisites::PrerequisiteCheck,
        engines: &Engines,
        session: &Session,
    ) {
        let WorkflowPrerequisite::AgentImage { agent, tag } = &check.prerequisite else {
            return;
        };
        let (runtime, session, agent_name, image) = (
            engines.runtime.clone(),
            session.clone(),
            agent.clone(),
            tag.clone(),
        );
        let preparation = tokio::task::spawn_blocking(move || {
            crate::engine::image_prep::workflow_image_preparation(
                runtime,
                &session,
                &agent_name,
                &image,
            )
        })
        .await
        .unwrap_or_else(|e| {
            Err(crate::engine::error::EngineError::Other(format!(
                "image readiness worker failed: {e}"
            )))
        });
        // Report the result of preparation, including warn-and-continue when
        // a refresh failed. Do not turn a retained stale image into success.
        match preparation {
            Ok(None) => {
                check.status = PrerequisiteStatus::Satisfied;
                check.explanation = "image prepared for this workflow".into();
                check.remediations.clear();
            }
            Ok(Some(reason)) => {
                check.status = PrerequisiteStatus::Missing;
                check.explanation = format!("{reason}; continuing with the installed image");
                check.remediations =
                    vec![crate::data::workflow_prerequisites::Remediation::PrepareImage];
            }
            Err(error) => {
                check.status = PrerequisiteStatus::Unknown;
                check.explanation = format!("could not verify image {tag} after preparation: {error}; continuing with the installed image");
                check.remediations =
                    vec![crate::data::workflow_prerequisites::Remediation::PrepareImage];
            }
        }
    }
}

impl super::PreparedPrerequisites {
    /// Accept only the subset of agents and grants reviewed at startup.
    /// This is projection/validation, never another preflight or prompt.
    pub(crate) fn narrow_to(
        &mut self,
        workflow: &Workflow,
        launched: &[crate::data::workflow_definition::LaunchedAgent<'_>],
        session: &Session,
        frontend: &mut dyn super::WorkflowPrerequisiteFrontend,
    ) -> Result<(), CommandError> {
        let concrete = WorkflowPreflightPlan::for_workflow(workflow, launched, session, None);
        let mut images = Vec::new();
        for need in &concrete.needs.needs {
            if let WorkflowPrerequisite::AgentImage { agent, .. } = &need.prerequisite {
                // Successful preparation guarantees availability, including
                // the explicitly reported stale-image fallback. Its report
                // must remain honest without rejecting a dynamic repair run.
                let check = self.report.find(&need.prerequisite)
                    .ok_or_else(|| CommandError::Other(format!(
                        "generated workflow selected agent '{agent}' outside the prepared workflow prerequisites"
                    )))?;
                images.push(check.clone());
            }
        }
        let (needs, mut report) = self.flow.narrow_after_generation(
            workflow,
            &self.report,
            &mut self.grants,
            &self.redaction,
            frontend,
        )?;
        report.checks.extend(images);
        self.remotes = self.flow.remotes_for(&needs);
        self.needs = needs;
        self.report = report;
        Ok(())
    }
}
