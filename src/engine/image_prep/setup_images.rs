//! A setup root's images: the project base image, then its agent images (the
//! selected agent first). `init`'s bootstrap, the post-audit passes of `init`,
//! `ready --refresh` and `project setup`, `project setup --build` and the
//! other agents of `ready --build` all run this one pass. A building runtime
//! builds each image through the preparer's coordinated build (blocking pool,
//! cross-process build leases, pinned parent recipe); an importing runtime
//! prepares each agent image through [`AgentImagePreparer::prepare`].
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::project::SetupRoot;
use crate::data::ready_image::{ReadyBaseImageResult, ReadyImageResult};
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::SetupStep;
use crate::data::step_status::StepStatus;
use crate::data::RepoDockerfilePaths;
use crate::engine::agent::registry::SkippedAgentDockerfile;
use crate::engine::agent::{AgentImageFrontend, AgentRegistry, ResolvedAgent};
use crate::engine::agent_runtime::ImageAcquisition;
use crate::engine::container::BuildRequest;
use crate::engine::error::EngineError;

use super::{AgentImagePreparer, AgentImageRequest, BuildPolicy};

/// Which images a pass prepares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupImageScope {
    /// The base image, then the selected agent's image (the audit bootstrap).
    Selected,
    /// The base image, then the selected agent and every other trusted agent
    /// Dockerfile of the setup root.
    All,
    /// Every trusted agent Dockerfile but the selected agent's. The base is
    /// not prepared again: the caller has just prepared it (`ready --build`).
    Others,
}

/// What one pass prepares, and how its caller shows it.
pub(crate) struct SetupImages<'a> {
    /// Resolves which agent Dockerfiles are trusted (security review M7).
    pub session: &'a Session,
    pub setup: &'a SetupRoot,
    /// The invocation's agent, prepared first among the agent images.
    pub selected: &'a str,
    pub scope: SetupImageScope,
    /// Forces builds; its `no_cache` applies to a building runtime too.
    pub policy: BuildPolicy,
    /// The caller's progress steps. Without them only build output streams.
    pub steps: Option<SetupImageSteps>,
}

/// The steps a caller reports the pass under.
pub(crate) struct SetupImageSteps {
    /// Reported running, then done or failed, around a base build.
    pub base: SetupStep,
    /// An agent's step: running and done around a build, and failed (or
    /// warned) for an agent whose image did not prepare.
    pub agent: fn(&str) -> SetupStep,
}

/// How one agent's image came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentImageOutcome {
    /// Built or prepared. A prepared image's status may be a warning.
    Prepared(StepStatus),
    Failed(String),
    /// The Dockerfile has no trusted definition: warned about and skipped.
    Untrusted(SkippedAgentDockerfile),
}

/// The base image's status and every agent's outcome, in pass order. Agents
/// are skipped when the base fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetupImageStatus {
    pub base: StepStatus,
    pub agents: Vec<(String, AgentImageOutcome)>,
    /// Importing runtimes: the agent preparation results worth reporting.
    pub results: Vec<ReadyImageResult>,
    /// Importing runtimes: the base images prepared for the agents.
    pub base_results: Vec<ReadyBaseImageResult>,
}

impl SetupImageStatus {
    /// A pass that failed before any image was prepared.
    pub fn failed(base: StepStatus) -> Self {
        Self {
            base,
            agents: Vec::new(),
            results: Vec::new(),
            base_results: Vec::new(),
        }
    }

    /// The agent failures, each named `agent: error`.
    fn agent_failures(&self) -> Vec<String> {
        self.agents
            .iter()
            .filter_map(|(agent, outcome)| match outcome {
                AgentImageOutcome::Failed(error) => Some(format!("{agent}: {error}")),
                _ => None,
            })
            .collect()
    }

    /// The agent images' joined status: every failure (joined with `; `),
    /// else done when one was prepared, else skipped.
    pub fn agents_status(&self) -> StepStatus {
        let failures = self.agent_failures();
        if !failures.is_empty() {
            StepStatus::Failed(failures.join("; "))
        } else if self
            .agents
            .iter()
            .any(|(_, outcome)| matches!(outcome, AgentImageOutcome::Prepared(_)))
        {
            StepStatus::Done
        } else {
            StepStatus::Skipped
        }
    }

    /// The base failure, else every agent failure joined.
    pub fn failure(&self) -> Option<String> {
        if let StepStatus::Failed(error) = &self.base {
            return Some(error.clone());
        }
        let failures = self.agent_failures();
        (!failures.is_empty()).then(|| failures.join("; "))
    }

    /// `agent`'s outcome, when the pass reached it.
    pub fn outcome(&self, agent: &str) -> Option<&AgentImageOutcome> {
        self.agents
            .iter()
            .find_map(|(name, outcome)| (name == agent).then_some(outcome))
    }
}

/// Prepare `images` with `preparer`'s runtime: build them on a building
/// runtime, prepare (build into the source store, then import) them on an
/// importing one. Each agent's definition is resolved again, since an audit
/// may have edited setup files.
pub(crate) async fn prepare_setup_images(
    preparer: &mut AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    if preparer.runtime.capabilities().image_acquisition == ImageAcquisition::Import {
        import_setup_images(preparer, images, frontend).await
    } else {
        build_setup_images(preparer, images, frontend).await
    }
}

/// The agents a pass prepares, in order: the selected agent first, whether
/// or not its Dockerfile exists yet (preparation provisions it). Untrusted
/// Dockerfiles are warned about and returned as outcomes.
fn pass_agents(
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> (Vec<String>, Vec<(String, AgentImageOutcome)>) {
    let mut agents = Vec::new();
    if images.scope != SetupImageScope::Others {
        agents.push(images.selected.to_string());
    }
    if images.scope == SetupImageScope::Selected {
        return (agents, Vec::new());
    }
    let (trusted, skipped) = AgentRegistry::buildable_agent_dockerfiles(
        images.session,
        images.setup.dockerfiles(None).discover_agent_dockerfiles(),
    );
    agents.extend(
        trusted
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| name != images.selected),
    );
    let mut untrusted = Vec::new();
    for skip in skipped {
        if skip.0 != images.selected {
            frontend.write_message(skip.warning());
            untrusted.push((skip.0.clone(), AgentImageOutcome::Untrusted(skip)));
        }
    }
    (agents, untrusted)
}

/// `agent`'s definition, resolved again for this pass.
fn resolve(images: &SetupImages<'_>, agent: &str) -> Result<ResolvedAgent, EngineError> {
    AgentRegistry::resolve_for_session(images.session, &AgentName::new(agent)?)
}

/// Report `status` under the caller's step for `agent`.
fn report_agent(
    images: &SetupImages<'_>,
    agent: &str,
    status: StepStatus,
    frontend: &mut dyn AgentImageFrontend,
) {
    if let Some(steps) = &images.steps {
        frontend.report_step_status(&(steps.agent)(agent), status);
    }
}

async fn build_setup_images(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    let base_tag = crate::data::image_tags::setup_project_image_tag(images.setup);
    let mut status = SetupImageStatus::failed(StepStatus::Skipped);
    if images.scope != SetupImageScope::Others {
        if let Some(steps) = &images.steps {
            frontend.report_step_status(&steps.base, StepStatus::Running);
        }
        let runtime = &preparer.runtime;
        let built = if runtime.is_available() {
            let request = BuildRequest::for_setup_root(
                &base_tag,
                preparer.project_dockerfile(),
                images.setup,
                images.policy.no_cache(),
            );
            match request {
                Ok(request) => preparer.build_runtime_coordinated(request, frontend).await,
                Err(error) => Err(error),
            }
            .map_err(|error| error.to_string())
        } else {
            let runtime = runtime.display_name();
            Err(format!(
                "{runtime} is not available. Ensure {runtime} is running and retry."
            ))
        };
        status.base = match built {
            Ok(()) => StepStatus::Done,
            Err(error) => StepStatus::Failed(error),
        };
        if let Some(steps) = &images.steps {
            frontend.report_step_status(&steps.base, status.base.clone());
        }
        if status.base != StepStatus::Done {
            return status;
        }
    }
    let (agents, untrusted) = pass_agents(images, frontend);
    status.agents = untrusted;
    let paths = images.setup.dockerfiles(None);
    for agent in agents {
        if preparer.cancel.check().is_err() {
            break;
        }
        report_agent(images, &agent, StepStatus::Running, frontend);
        let outcome = match build_agent(preparer, images, &paths, &base_tag, &agent, frontend).await
        {
            Ok(()) => AgentImageOutcome::Prepared(StepStatus::Done),
            Err(error) => AgentImageOutcome::Failed(error),
        };
        let reported = match &outcome {
            AgentImageOutcome::Failed(error) => StepStatus::Failed(error.clone()),
            _ => StepStatus::Done,
        };
        report_agent(images, &agent, reported, frontend);
        status.agents.push((agent, outcome));
    }
    status
}

/// Synchronize `agent`'s generated Dockerfile with its definition, resolved
/// again, then build it.
async fn build_agent(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    paths: &RepoDockerfilePaths,
    base_tag: &str,
    agent: &str,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<(), String> {
    let definition = resolve(images, agent).map_err(|error| error.to_string())?;
    let built = async {
        let sync =
            crate::engine::agent::provision_agent_dockerfile(&definition, paths, base_tag).await?;
        for warning in sync.warnings {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
        let tag = crate::data::image_tags::setup_agent_image_tag(images.setup, agent);
        let request = BuildRequest::for_setup_root(
            &tag,
            &paths.agent_dockerfile(agent),
            images.setup,
            images.policy.no_cache(),
        )?;
        preparer.build_runtime_coordinated(request, frontend).await
    }
    .await;
    built.map_err(|error| crate::engine::agent::custom_build_failure(&definition, error))
}

async fn import_setup_images(
    preparer: &mut AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    // A fresh pass prepares the base again (after an audit, say), but shares
    // it between the agents in the same source store.
    if images.scope != SetupImageScope::Others {
        preparer.reset_bases();
    }
    let (agents, untrusted) = pass_agents(images, frontend);
    let mut status = SetupImageStatus::failed(StepStatus::Skipped);
    status.agents = untrusted;
    for agent in agents {
        if preparer.cancel.check().is_err() {
            break;
        }
        let prepared = match resolve(images, &agent) {
            Err(error) => Err(error.to_string()),
            Ok(definition) => {
                preparer.set_definition(definition);
                let session = images.session;
                prepare_agent_image(
                    preparer,
                    session,
                    &agent,
                    images.policy,
                    &mut status.results,
                    frontend,
                )
                .await
            }
        };
        // The preparer owns progress; only a failure or warning is added.
        if let Err(error) = &prepared {
            report_agent(images, &agent, StepStatus::Failed(error.clone()), frontend);
        } else if let Ok(warning @ StepStatus::Warn(_)) = &prepared {
            report_agent(images, &agent, warning.clone(), frontend);
        }
        let outcome = match prepared {
            Ok(prepared) => AgentImageOutcome::Prepared(prepared),
            Err(error) => AgentImageOutcome::Failed(error),
        };
        status.agents.push((agent, outcome));
    }
    status.base_results = preparer.take_base_results();
    for result in &status.base_results {
        if !matches!(status.base, StepStatus::Failed(_)) {
            status.base = result.build.clone();
        }
    }
    status
}

/// Prepare `agent`'s image on an importing runtime with its cached
/// definition, keeping its result in `results` when it is worth reporting.
/// `Ok` carries the import status; a failure is a one-line message (the
/// missing-source guidance when no usable source is configured).
pub(crate) async fn prepare_agent_image(
    preparer: &mut AgentImagePreparer,
    session: &Session,
    agent: &str,
    policy: BuildPolicy,
    results: &mut Vec<ReadyImageResult>,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<StepStatus, String> {
    let tag = preparer.agent_tag(agent);
    // Decided from configuration alone, before the source is contacted:
    // only an image with no usable source gets the missing-source text.
    let missing = crate::data::config::image_source_setup::missing_image_source_guidance(
        session,
        &tag,
        agent,
        agent == session.configured_agent().as_str(),
    );
    let prepared = preparer
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent,
                policy,
            },
            frontend,
        )
        .await;
    let mut result = match (prepared, &missing) {
        (Ok(result), _) => result,
        (Err(EngineError::ImageSourceUnconfigured { .. }), Some(message)) => {
            return Err(message.clone())
        }
        (Err(e), _) => return Err(crate::engine::oci::docker_engine::failure_message(&e)),
    };
    if let Some(message) = &missing {
        // Keep the status variant (a kept installed image stays `Done`, a
        // pinned-default warning stays `Warn`); only a failure's text becomes
        // the one-line, config-naming explanation.
        for status in [&mut result.build, &mut result.import] {
            if let StepStatus::Failed(text) = status {
                *text = message.clone();
            }
        }
    }
    let error = [&result.build, &result.import]
        .into_iter()
        .find_map(|status| match status {
            StepStatus::Failed(text) => Some(text.clone()),
            _ => None,
        });
    let status = result.import.clone();
    if !matches!(status, StepStatus::Warn(_)) && result.source_kind.is_some()
        || result.has_failure()
    {
        results.push(result);
    }
    match error {
        Some(error) => Err(error),
        None => Ok(status),
    }
}
