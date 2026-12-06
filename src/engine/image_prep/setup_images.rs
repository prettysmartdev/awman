//! Direct builds of a setup root's images on a building runtime: the project
//! base image, then every trusted agent Dockerfile in the setup root. The
//! post-audit rebuilds of `init` and `ready` and `project setup --build` all
//! run this one pass; an importing runtime prepares the same set through
//! [`super::AgentImagePreparer`] instead.
use std::path::Path;

use crate::data::image_tags::{setup_agent_image_tag, setup_project_image_tag};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::project::SetupRoot;
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::SetupStep;
use crate::data::step_status::StepStatus;
use crate::engine::agent::{AgentImageFrontend, AgentRegistry};
use crate::engine::agent_runtime::AgentRuntimeEngine;
use crate::engine::container::BuildRequest;
use crate::engine::error::EngineError;

/// What one pass builds, and how its caller shows it.
pub(crate) struct SetupImageBuild<'a> {
    pub runtime: &'a dyn AgentRuntimeEngine,
    /// Resolves which agent Dockerfiles are trusted (security review M7).
    pub session: &'a Session,
    pub setup: &'a SetupRoot,
    /// The project Dockerfile the base image is built from.
    pub dockerfile: &'a Path,
    /// The invocation's agent, built first among the agent images.
    pub selected: &'a str,
    pub no_cache: bool,
    /// The caller's progress steps. Without them only build output streams.
    pub steps: Option<SetupImageSteps>,
}

/// The steps a caller reports the pass under.
pub(crate) struct SetupImageSteps {
    /// Reported running, then done or failed, around the base build.
    pub base: SetupStep,
    /// Reported failed for an agent whose image did not build.
    pub agent: fn(&str) -> SetupStep,
}

/// The base image's status and the agent images' status, which keeps every
/// agent failure (joined with `; `). Agents are skipped when the base fails
/// or the setup root has no trusted agent Dockerfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetupImageStatus {
    pub base: StepStatus,
    pub agents: StepStatus,
}

impl SetupImageStatus {
    /// The first failure, base image first.
    pub fn failure(&self) -> Option<&str> {
        match (&self.base, &self.agents) {
            (StepStatus::Failed(error), _) | (_, StepStatus::Failed(error)) => Some(error),
            _ => None,
        }
    }

    /// `agents` from the failures collected over a pass.
    pub fn agents_from(failures: Vec<String>) -> StepStatus {
        if failures.is_empty() {
            StepStatus::Done
        } else {
            StepStatus::Failed(failures.join("; "))
        }
    }
}

/// Build the base image, then every trusted agent Dockerfile of the setup
/// root (the selected agent first). Each agent's definition is resolved
/// again, since an audit may have edited setup files, and a generated
/// Dockerfile is synchronized with it before the build.
pub(crate) async fn build_setup_images(
    build: SetupImageBuild<'_>,
    frontend: &mut dyn AgentImageFrontend,
) -> SetupImageStatus {
    let base_tag = setup_project_image_tag(build.setup);
    if let Some(steps) = &build.steps {
        frontend.report_step_status(&steps.base, StepStatus::Running);
    }
    let base = match build_one(&build, &base_tag, build.dockerfile, frontend) {
        Ok(()) => StepStatus::Done,
        Err(error) => StepStatus::Failed(error.to_string()),
    };
    if let Some(steps) = &build.steps {
        frontend.report_step_status(&steps.base, base.clone());
    }
    if base != StepStatus::Done {
        return SetupImageStatus {
            base,
            agents: StepStatus::Skipped,
        };
    }
    let paths = build.setup.dockerfiles(None);
    let (mut agents, skipped) = AgentRegistry::buildable_agent_dockerfiles(
        build.session,
        paths.discover_agent_dockerfiles(),
    );
    for skip in skipped {
        frontend.write_message(skip.warning());
    }
    if agents.is_empty() {
        return SetupImageStatus {
            base,
            agents: StepStatus::Skipped,
        };
    }
    agents.sort_by_key(|(name, _)| name != build.selected);
    let mut failures = Vec::new();
    for (agent, dockerfile) in agents {
        let result = async {
            let definition =
                AgentRegistry::resolve_for_session(build.session, &AgentName::new(&agent)?)?;
            let sync =
                crate::engine::agent::provision_agent_dockerfile(&definition, &paths, &base_tag)
                    .await?;
            for warning in sync.warnings {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: warning,
                });
            }
            let tag = setup_agent_image_tag(build.setup, &agent);
            build_one(&build, &tag, &dockerfile, frontend).map_err(|error| {
                EngineError::Other(crate::engine::agent::custom_build_failure(
                    &definition,
                    error,
                ))
            })
        }
        .await;
        if let Err(error) = result {
            let failure = format!("{agent}: {error}");
            if let Some(steps) = &build.steps {
                frontend.report_step_status(
                    &(steps.agent)(&agent),
                    StepStatus::Failed(failure.clone()),
                );
            }
            failures.push(failure);
        }
    }
    SetupImageStatus {
        base,
        agents: SetupImageStatus::agents_from(failures),
    }
}

/// One build, streaming its output as transient steps.
fn build_one(
    build: &SetupImageBuild<'_>,
    tag: &str,
    dockerfile: &Path,
    frontend: &mut dyn AgentImageFrontend,
) -> Result<(), EngineError> {
    let request = BuildRequest::for_setup_root(tag, dockerfile, build.setup, build.no_cache)?;
    let mut sink =
        |line: &str| frontend.report_step_status(&SetupStep::output(line), StepStatus::Running);
    build.runtime.build_image(&request, &mut sink)
}
