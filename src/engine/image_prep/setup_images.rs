//! A setup root's images: the project base image, then its agent images (the
//! selected agent first). `ready`'s own images, `init`'s bootstrap, the
//! post-audit passes of `init`, `ready --refresh` and `project setup`, and
//! `project setup --build` all run this one pass. A building runtime builds
//! each image through the preparer's coordinated build (blocking pool,
//! cross-process build leases, pinned parent recipe), keeping an installed
//! image unless the policy forces a build; an importing runtime prepares each
//! agent image through [`AgentImagePreparer::prepare`].
use std::sync::Arc;

use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::SetupRoot;
use crate::data::ready_image::{ReadyBaseImageResult, ReadyImageResult};
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::SetupStep;
use crate::data::step_status::StepStatus;
use crate::data::RepoDockerfilePaths;
use crate::engine::agent::registry::SkippedAgentDockerfile;
use crate::engine::agent::{
    AgentImageFrontend, AgentRegistry, DockerfilePreview, DockerfileSync, ResolvedAgent,
};
use crate::engine::agent_runtime::ImageAcquisition;
use crate::engine::container::BuildRequest;
use crate::engine::error::EngineError;

use super::{AgentImagePreparer, AgentImageRequest, BuildPolicy};

/// Which agent images a pass prepares after the base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupImageScope {
    /// The selected agent's image only.
    Selected,
    /// The selected agent, then every other trusted agent Dockerfile of the
    /// setup root.
    All,
}

/// What one pass prepares, and how its caller shows it.
pub(crate) struct SetupImages<'a> {
    /// Resolves which agent Dockerfiles are trusted (security review M7).
    pub session: &'a Session,
    pub setup: &'a SetupRoot,
    /// The invocation's agent, prepared first among the agent images.
    pub selected: &'a str,
    pub scope: SetupImageScope,
    /// Whether installed images are built again; its `no_cache` applies to a
    /// building runtime too.
    pub policy: BuildPolicy,
    pub steps: SetupImageSteps,
}

/// The steps a caller reports the pass under.
pub(crate) struct SetupImageSteps {
    /// Reported running, then done or failed, around a base build, and
    /// failed when the runtime is unavailable.
    pub base: SetupStep,
    /// The selected agent's step: running and done around a build, and
    /// failed (or warned) when its image did not prepare.
    pub selected: SetupStep,
    /// Every other agent's step, reported the same way.
    pub other: fn(&str) -> SetupStep,
}

impl SetupImages<'_> {
    fn step(&self, agent: &str) -> SetupStep {
        if agent == self.selected {
            self.steps.selected.clone()
        } else {
            (self.steps.other)(agent)
        }
    }
}

/// How one agent's image came out.
#[derive(Debug, Clone)]
pub(crate) enum AgentImageOutcome {
    /// Built, kept or prepared. A prepared image's status may be a warning.
    Prepared(StepStatus),
    Failed(Arc<EngineError>),
    /// The Dockerfile has no trusted definition: warned about and skipped.
    Untrusted(SkippedAgentDockerfile),
}

/// The base image's result and every agent's outcome, in pass order. Agents
/// are skipped when the base fails or the runtime is unavailable.
#[derive(Debug, Clone)]
pub(crate) struct SetupImageStatus {
    /// Done, kept or skipped; the error when the base (or the runtime)
    /// failed.
    pub base: Result<StepStatus, Arc<EngineError>>,
    pub agents: Vec<(String, AgentImageOutcome)>,
    /// Importing runtimes: the agent preparation results worth reporting.
    pub results: Vec<ReadyImageResult>,
    /// Importing runtimes: the base images prepared for the agents.
    pub base_results: Vec<ReadyBaseImageResult>,
}

impl SetupImageStatus {
    /// A pass that has prepared nothing yet.
    pub fn new() -> Self {
        Self {
            base: Ok(StepStatus::Skipped),
            agents: Vec::new(),
            results: Vec::new(),
            base_results: Vec::new(),
        }
    }

    /// A pass that failed before any image was prepared.
    pub fn failed(error: EngineError) -> Self {
        Self {
            base: Err(Arc::new(error)),
            ..Self::new()
        }
    }

    /// The base image's step status.
    pub fn base_status(&self) -> StepStatus {
        match &self.base {
            Ok(status) => status.clone(),
            Err(error) => StepStatus::Failed(error.to_string()),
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
        if let Err(error) = &self.base {
            return Some(error.to_string());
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

    /// The selected `agent`'s image: its status, or why it was not prepared
    /// (its own failure, else the base's). `None` when the pass stopped
    /// before it (a cancellation).
    pub fn selected(&self, agent: &str) -> Option<Result<StepStatus, Arc<EngineError>>> {
        match (self.outcome(agent), &self.base) {
            (Some(AgentImageOutcome::Prepared(status)), _) => Some(Ok(status.clone())),
            (Some(AgentImageOutcome::Failed(error)), _) | (None, Err(error)) => {
                Some(Err(error.clone()))
            }
            _ => None,
        }
    }
}

/// Prepare `images` with `preparer`'s runtime: build them on a building
/// runtime, prepare (build into the source store, then import) them on an
/// importing one. An unavailable runtime fails the base with its reason.
/// Each agent's definition is resolved again, since an audit may have edited
/// setup files.
pub(crate) async fn prepare_setup_images(
    preparer: &mut AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    let runtime = preparer.runtime.clone();
    let available = preparer
        .blocking(move || runtime.availability())
        .await
        .and_then(|available| available);
    if let Err(error) = available {
        frontend.report_step_status(&images.steps.base, StepStatus::Failed(error.to_string()));
        return SetupImageStatus::failed(error);
    }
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
    let mut agents = vec![images.selected.to_string()];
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

/// Synchronize `definition`'s generated Dockerfile in `paths`, showing its
/// warnings.
pub(crate) async fn sync_agent_dockerfile(
    definition: &ResolvedAgent,
    paths: &RepoDockerfilePaths,
    base_tag: &str,
    frontend: &mut (impl UserMessageSink + ?Sized),
) -> Result<DockerfilePreview, EngineError> {
    let sync =
        crate::engine::agent::provision_agent_dockerfile(definition, paths, base_tag).await?;
    for warning in &sync.warnings {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: warning.clone(),
        });
    }
    Ok(sync)
}

async fn build_setup_images(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    let base_tag = crate::data::image_tags::setup_project_image_tag(images.setup);
    let mut status = SetupImageStatus::new();
    let base = build_image(
        preparer,
        images,
        &images.steps.base,
        &base_tag,
        preparer.project_dockerfile(),
        images.policy.forces_build(),
        frontend,
    )
    .await
    .map_err(|error| {
        Arc::new(EngineError::BaseImageBuildFailed {
            tag: base_tag.clone(),
            source: Box::new(error),
        })
    });
    report_built(&images.steps.base, &base, frontend);
    if let Err(error) = base {
        status.base = Err(error);
        return status;
    }
    status.base = Ok(StepStatus::Done);
    let (agents, untrusted) = pass_agents(images, frontend);
    status.agents = untrusted;
    let paths = images.setup.dockerfiles(None);
    for agent in agents {
        if preparer.cancel.check().is_err() {
            break;
        }
        let step = images.step(&agent);
        let built = build_agent(preparer, images, &paths, &base_tag, &agent, &step, frontend).await;
        report_built(&step, &built, frontend);
        let outcome = match built {
            Ok(_) => AgentImageOutcome::Prepared(StepStatus::Done),
            Err(error) => AgentImageOutcome::Failed(error),
        };
        status.agents.push((agent, outcome));
    }
    status
}

/// Build `tag` from `dockerfile`, unless it is installed and the build is
/// not `forced`. Reports `step` running before a build; returns whether it
/// built.
async fn build_image(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    step: &SetupStep,
    tag: &str,
    dockerfile: &std::path::Path,
    forced: bool,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<bool, EngineError> {
    if !forced && preparer.installed(tag).await {
        return Ok(false);
    }
    frontend.report_step_status(step, StepStatus::Running);
    let request =
        BuildRequest::for_setup_root(tag, dockerfile, images.setup, images.policy.no_cache())?;
    preparer
        .build_runtime_coordinated(request, frontend)
        .await?;
    Ok(true)
}

/// Report a finished image under `step`: done when it was built, its
/// failure when it failed. A kept installed image is not reported.
fn report_built(
    step: &SetupStep,
    built: &Result<bool, Arc<EngineError>>,
    frontend: &mut dyn AgentImageFrontend,
) {
    match built {
        Ok(true) => frontend.report_step_status(step, StepStatus::Done),
        Ok(false) => {}
        Err(error) => frontend.report_step_status(step, StepStatus::Failed(error.to_string())),
    }
}

/// Synchronize `agent`'s generated Dockerfile with its definition, resolved
/// again, then build it. A rewritten custom recipe is built even when an
/// image is installed.
async fn build_agent(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    paths: &RepoDockerfilePaths,
    base_tag: &str,
    agent: &str,
    step: &SetupStep,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<bool, Arc<EngineError>> {
    let definition = resolve(images, agent).map_err(Arc::new)?;
    let built = async {
        let sync = sync_agent_dockerfile(&definition, paths, base_tag, frontend).await?;
        let forced = images.policy.forces_build()
            || definition.is_custom() && sync == DockerfileSync::Written;
        let tag = crate::data::image_tags::setup_agent_image_tag(images.setup, agent);
        let dockerfile = paths.agent_dockerfile(agent);
        build_image(preparer, images, step, &tag, &dockerfile, forced, frontend).await
    }
    .await;
    built.map_err(|error| Arc::new(crate::engine::agent::custom_build_error(&definition, error)))
}

async fn import_setup_images(
    preparer: &mut AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    // A fresh pass prepares the base again (after an audit, say), but shares
    // it between the agents in the same source store.
    preparer.reset_bases();
    let (agents, untrusted) = pass_agents(images, frontend);
    let mut status = SetupImageStatus::new();
    status.agents = untrusted;
    for agent in agents {
        if preparer.cancel.check().is_err() {
            break;
        }
        let prepared = match resolve(images, &agent) {
            Err(error) => Err(Arc::new(error)),
            Ok(definition) => {
                preparer.set_definition(definition);
                prepare_agent_image(
                    preparer,
                    images.session,
                    &agent,
                    images.policy,
                    &mut status.results,
                    frontend,
                )
                .await
            }
        };
        // The preparer owns progress; only a failure or warning is added.
        match &prepared {
            Err(error) => frontend
                .report_step_status(&images.step(&agent), StepStatus::Failed(error.to_string())),
            Ok(warning @ StepStatus::Warn(_)) => {
                frontend.report_step_status(&images.step(&agent), warning.clone())
            }
            Ok(_) => {}
        }
        let outcome = match prepared {
            Ok(prepared) => AgentImageOutcome::Prepared(prepared),
            Err(error) => AgentImageOutcome::Failed(error),
        };
        status.agents.push((agent, outcome));
    }
    status.base_results = preparer.take_base_results();
    for result in &status.base_results {
        if status.base.is_ok() {
            status.base = match &result.build {
                StepStatus::Failed(error) => Err(Arc::new(EngineError::Other(error.clone()))),
                other => Ok(other.clone()),
            };
        }
    }
    status
}

/// Prepare `agent`'s image on an importing runtime with its cached
/// definition, keeping its result in `results` when it is worth reporting.
/// `Ok` carries the import status. A failure keeps the preparer's error (a
/// local Docker source condition out of its I/O carrier); a failed stage or
/// a missing source is its one-line message.
async fn prepare_agent_image(
    preparer: &mut AgentImagePreparer,
    session: &Session,
    agent: &str,
    policy: BuildPolicy,
    results: &mut Vec<ReadyImageResult>,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<StepStatus, Arc<EngineError>> {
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
            return Err(Arc::new(EngineError::Other(message.clone())))
        }
        (Err(e), _) => {
            return Err(Arc::new(
                crate::engine::oci::docker_engine::surface_local_unavailability(e),
            ))
        }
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
        Some(error) => Err(Arc::new(EngineError::Other(error))),
        None => Ok(status),
    }
}
