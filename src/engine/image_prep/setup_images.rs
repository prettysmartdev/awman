//! A setup root's images: the project base image, then its agent images (the
//! selected agent first). `ready`'s own images, `init`'s bootstrap, the
//! post-audit passes of `init`, `ready --refresh` and `project setup`, and
//! `project setup --build` all run this one pass. A building runtime reads
//! each recipe once, hashes those bytes and builds a staged copy of them
//! through [`AgentImagePreparer::build_if_needed`] (blocking pool,
//! cross-process build leases, the base pinned for its agents), keeping an
//! installed image unless the policy forces a build or a session setup finds
//! it stale; an importing runtime prepares each agent image through
//! [`AgentImagePreparer::prepare`].
use std::sync::Arc;

use crate::data::execution_event::StaleImageKind;
use crate::data::image_build_lock::BuildStoreKey;
use crate::data::image_inputs::RepoKey;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::SetupRoot;
use crate::data::ready_image::{ReadyBaseImageResult, ReadyImageResult};
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::SetupStep;
use crate::data::step_status::StepStatus;
use crate::engine::agent::image_freshness::{
    announce_rebuild, inspect, installed_image, stale_warning, InstalledImage, SessionImageInputs,
    StagedBuild,
};
use crate::engine::agent::registry::SkippedAgentDockerfile;
use crate::engine::agent::{
    AgentImageFrontend, AgentRegistry, DockerfilePreview, DockerfileSync, ResolvedAgent,
};
use crate::engine::agent_runtime::ImageAcquisition;
use crate::engine::error::{EngineError, ImageStage};

use super::{AgentImagePreparer, AgentImageRequest, BuildPolicy};

/// Which agent images a pass prepares after the base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetupImageScope {
    /// The selected agent's image only.
    Selected,
    /// The selected agent, then exactly these others.
    Named(Vec<AgentName>),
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
            Err(error) => StepStatus::Failed(status_text(error)),
        }
    }

    /// The agent failures, each named `agent: error`.
    fn agent_failures(&self) -> Vec<String> {
        self.agents
            .iter()
            .filter_map(|(agent, outcome)| match outcome {
                AgentImageOutcome::Failed(error) => {
                    Some(format!("{agent}: {}", status_text(error)))
                }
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
            return Some(status_text(error));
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

/// The text a pass's progress row and summary show for `error`. A stage
/// failure shows its own one-line reason, since the row already names the
/// image and its stage; every other error shows in full.
pub(crate) fn status_text(error: &EngineError) -> String {
    match error {
        EngineError::ImageStageFailed { reason, .. } => reason.clone(),
        other => other.to_string(),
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
    match &images.scope {
        SetupImageScope::Selected => return (agents, Vec::new()),
        SetupImageScope::Named(others) => {
            let others = others.iter().map(|agent| agent.as_str().to_string());
            agents.extend(others.filter(|agent| agent != images.selected));
            return (agents, Vec::new());
        }
        SetupImageScope::All => {}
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

/// Synchronize `definition`'s generated Dockerfile in the root `recipes`
/// reads (through that reader), showing its
/// warnings.
pub(crate) async fn sync_agent_dockerfile(
    definition: &ResolvedAgent,
    recipes: &crate::engine::agent::image_freshness::RecipeReader,
    base_tag: &str,
    frontend: &mut (impl UserMessageSink + ?Sized),
) -> Result<DockerfilePreview, EngineError> {
    let sync =
        crate::engine::agent::provision_agent_dockerfile(definition, recipes, base_tag).await?;
    for warning in &sync.warnings {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: warning.clone(),
        });
    }
    Ok(sync)
}

/// What a building pass did with one image.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PassImage {
    Built,
    /// The installed image was kept.
    Kept,
    /// A session setup's rebuild of a stale installed image failed; the
    /// image was kept and `image_stale` reported with this reason.
    KeptStale(String),
}

async fn build_setup_images(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    let base_tag = crate::data::image_tags::setup_project_image_tag(images.setup);
    let inputs = preparer.session_inputs();
    let mut status = SetupImageStatus::new();
    let base = async {
        let (store, repo) = {
            let (inputs, runtime) = (inputs.clone(), preparer.runtime.clone());
            preparer
                .blocking(move || inputs.build_identity(runtime.as_ref()))
                .await?
        };
        if keeps_installed(preparer, images, &base_tag, images.policy.forces_build()).await? {
            return Ok((PassImage::Kept, store, repo));
        }
        let staged = {
            let (inputs, tag, no_cache) =
                (inputs.clone(), base_tag.clone(), images.policy.no_cache());
            preparer
                .blocking(move || inputs.stage_project(&tag, no_cache))
                .await??
        }
        .ok_or_else(|| EngineError::ProjectDockerfileMissing {
            path: inputs.project_dockerfile.clone(),
            tag: base_tag.clone(),
        })?;
        let built = build_staged(
            preparer,
            images,
            &images.steps.base,
            None,
            staged,
            (&store, &repo),
            images.policy.forces_build(),
            frontend,
        )
        .await?;
        Ok::<_, EngineError>((built, store, repo))
    }
    .await
    .map_err(|error| {
        Arc::new(EngineError::BaseImageBuildFailed {
            tag: base_tag.clone(),
            source: Box::new(error),
        })
    });
    let (built, store, repo) = match base {
        Ok(base) => base,
        Err(error) => {
            report_built(&images.steps.base, &Err(error.clone()), frontend);
            status.base = Err(error);
            return status;
        }
    };
    report_built(&images.steps.base, &Ok(built), frontend);
    status.base = Ok(StepStatus::Done);
    let (agents, untrusted) = pass_agents(images, frontend);
    status.agents = untrusted;
    for agent in agents {
        if preparer.cancel.check().is_err() {
            break;
        }
        let step = images.step(&agent);
        let built = build_agent(
            preparer,
            images,
            &inputs,
            (&store, &repo),
            &base_tag,
            &agent,
            &step,
            frontend,
        )
        .await;
        report_built(&step, &built, frontend);
        let outcome = match built {
            Ok(_) => AgentImageOutcome::Prepared(StepStatus::Done),
            Err(error) => AgentImageOutcome::Failed(error),
        };
        status.agents.push((agent, outcome));
    }
    status
}

/// Whether the installed `tag` is kept without reading its recipe: it is
/// installed, the build is not `forced`, and the policy does not check
/// freshness (only a session setup rebuilds a stale image).
async fn keeps_installed(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    tag: &str,
    forced: bool,
) -> Result<bool, EngineError> {
    if forced || images.policy == BuildPolicy::SessionSetup {
        return Ok(false);
    }
    preparer.installed(tag).await
}

/// Build `staged` (the image of `agent`, or the base when `None`) unless
/// the installed image is kept. An installed image is kept unless the build
/// is `forced`, except that a session setup rebuilds a stale or unlabeled
/// one (and a failed rebuild keeps it, reporting `image_stale`). Reports
/// `step` running before a build. The build runs from the staged copy of
/// the recipe bytes its inputs label hashes, under the image's build lease.
#[allow(clippy::too_many_arguments)]
async fn build_staged(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    step: &SetupStep,
    agent: Option<&str>,
    staged: StagedBuild,
    (store, repo): (&BuildStoreKey, &RepoKey),
    forced: bool,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<PassImage, EngineError> {
    let tag = staged.request.reference.clone();
    let kept_stale = if forced {
        None
    } else {
        let image = installed_image(preparer, &preparer.runtime, &tag, &staged.inputs).await?;
        match (&image, image.outdated()) {
            (InstalledImage::Missing, _) => None,
            (_, Some(installed)) if images.policy == BuildPolicy::SessionSetup => {
                announce_rebuild(&tag, &image, frontend);
                Some(installed)
            }
            _ => return Ok(PassImage::Kept),
        }
    };
    frontend.report_step_status(step, StepStatus::Running);
    match preparer
        .build_if_needed(staged.spec(store, repo, forced), frontend)
        .await
    {
        Ok(_) => Ok(PassImage::Built),
        Err(error @ EngineError::ImageAcquisitionCancelled) => Err(error),
        Err(error) => match kept_stale {
            Some(installed) => {
                let kind = match agent {
                    Some(_) => StaleImageKind::Agent,
                    None => StaleImageKind::Project,
                };
                let warning = stale_warning(
                    kind,
                    agent.map(str::to_string),
                    &tag,
                    &staged.inputs,
                    installed,
                    &error,
                );
                frontend.report_image_stale(&warning);
                Ok(PassImage::KeptStale(warning.reason))
            }
            None => Err(error),
        },
    }
}

/// Report a finished image under `step`: done when it was built, a warning
/// when a failed rebuild kept it, its failure when it failed. A kept
/// installed image is not reported.
fn report_built(
    step: &SetupStep,
    built: &Result<PassImage, Arc<EngineError>>,
    frontend: &mut dyn AgentImageFrontend,
) {
    match built {
        Ok(PassImage::Built) => frontend.report_step_status(step, StepStatus::Done),
        Ok(PassImage::KeptStale(reason)) => {
            frontend.report_step_status(step, StepStatus::Warn(reason.clone()))
        }
        Ok(PassImage::Kept) => {}
        Err(error) => frontend.report_step_status(step, StepStatus::Failed(status_text(error))),
    }
}

/// Synchronize `agent`'s generated Dockerfile with its definition, resolved
/// again, then build it: its recipe read once, hashed on the base image
/// installed now (held fixed by the base's build lease) and built from a
/// staged copy pinned to the base tag. A rewritten custom recipe is built
/// even when an image is installed.
#[allow(clippy::too_many_arguments)]
async fn build_agent(
    preparer: &AgentImagePreparer,
    images: &SetupImages<'_>,
    inputs: &SessionImageInputs,
    (store, repo): (&BuildStoreKey, &RepoKey),
    base_tag: &str,
    agent: &str,
    step: &SetupStep,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<PassImage, Arc<EngineError>> {
    let definition = resolve(images, agent).map_err(Arc::new)?;
    let built = async {
        let sync =
            sync_agent_dockerfile(&definition, &inputs.recipes(), base_tag, frontend).await?;
        let forced = images.policy.forces_build()
            || definition.is_custom() && sync == DockerfileSync::Written;
        let tag = crate::data::image_tags::setup_agent_image_tag(images.setup, agent);
        if keeps_installed(preparer, images, &tag, forced).await? {
            return Ok(PassImage::Kept);
        }
        let recipe = {
            let (inputs, agent) = (inputs.clone(), agent.to_string());
            preparer
                .blocking(move || inputs.read_agent_recipe(&agent))
                .await??
        }
        .ok_or_else(|| EngineError::AgentDockerfileMissing {
            agent: agent.to_string(),
            path: inputs.agent_dockerfile(agent),
        })?;
        // Keep the base tag fixed while its id is hashed and the agent
        // image is built on it.
        let _base_lease = preparer
            .build_lock(
                store.clone(),
                AgentImagePreparer::normalize_build_reference(base_tag),
                frontend,
            )
            .await?;
        let base_id = match inspect(preparer, &preparer.runtime, base_tag).await? {
            Ok(Some(image)) => image.id,
            Ok(None) => {
                return Err(EngineError::AgentRequiresProjectImage {
                    tag: base_tag.to_string(),
                })
            }
            Err(source) => {
                return Err(EngineError::ImageUnverifiable {
                    tag: base_tag.to_string(),
                    source: Box::new(source),
                })
            }
        };
        let staged = {
            let (inputs, agent, tag, base, no_cache) = (
                inputs.clone(),
                agent.to_string(),
                tag.clone(),
                base_tag.to_string(),
                images.policy.no_cache(),
            );
            preparer
                .blocking(move || {
                    let expected = inputs.agent_inputs(&agent, &recipe, &base_id);
                    inputs.stage_agent(&agent, &tag, &recipe, &base, expected, no_cache)
                })
                .await??
        };
        build_staged(
            preparer,
            images,
            step,
            Some(agent),
            staged,
            (store, repo),
            forced,
            frontend,
        )
        .await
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
                .report_step_status(&images.step(&agent), StepStatus::Failed(status_text(error))),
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
                StepStatus::Failed(reason) => Err(Arc::new(EngineError::ImageStageFailed {
                    agent: None,
                    tag: result.tag.clone(),
                    stage: ImageStage::Build,
                    reason: reason.clone(),
                })),
                other => Ok(other.clone()),
            };
        }
    }
    status
}

/// Prepare `agent`'s image on an importing runtime with its cached
/// definition, keeping its result in `results` when it is worth reporting.
/// `Ok` carries the import status. A failure keeps the preparer's error (a
/// local Docker source condition out of its I/O carrier); a failed stage is
/// its typed [`EngineError::ImageStageFailed`], and an image with no usable
/// source the typed [`EngineError::ImageSourceMissing`] naming the
/// configuration that gives it one.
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
            return Err(Arc::new(EngineError::ImageSourceMissing {
                agent: agent.to_string(),
                tag,
                guidance: message.clone(),
            }))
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
    // A failed stage is this agent's typed failure; a warning (a pinned
    // single-image default for another agent) stays the import status.
    let error = match (&result.build, &result.import) {
        (StepStatus::Failed(_), _) | (_, StepStatus::Failed(_)) => {
            match (&missing, super::stage_error(&result)) {
                (Some(guidance), _) => Some(EngineError::ImageSourceMissing {
                    agent: agent.to_string(),
                    tag: tag.clone(),
                    guidance: guidance.clone(),
                }),
                (None, error) => error,
            }
        }
        _ => None,
    };
    let status = result.import.clone();
    if !matches!(status, StepStatus::Warn(_)) && result.source_kind.is_some()
        || result.has_failure()
    {
        results.push(result);
    }
    match error {
        Some(error) => Err(Arc::new(error)),
        None => Ok(status),
    }
}
