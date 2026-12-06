//! Named-project pieces every agent launch shares: the mount access a project
//! session grants, its leases, ACP paths and its image errors. A Default
//! session keeps its own policy (each helper is a no-op or identity there).
use crate::{
    command::error::CommandError,
    data::{
        project::{
            ProjectLaunchView, ProjectLeaseStore, ProjectUseLease, ResolvedProjectWorkspace,
            SetupSource,
        },
        session::{AgentName, Session},
        workspace::{WorkspaceAccess, WORKSPACE_GUEST_PATH},
    },
    engine::error::EngineError,
};
use std::{path::PathBuf, sync::Arc};

pub(crate) fn access_for(
    session: &Session,
    planning: bool,
    access: WorkspaceAccess,
) -> WorkspaceAccess {
    if planning && session.project_membership().is_some() {
        WorkspaceAccess::ReadOnly
    } else {
        access
    }
}

/// The project use lease (and, for a writable launch with a setup mount, the
/// writable setup lease) a session's launch holds while its containers run.
pub(crate) fn leases(
    session: &Session,
    plan: Option<&ResolvedProjectWorkspace>,
    runtime: &dyn crate::engine::agent_runtime::AgentRuntimeEngine,
) -> Result<Vec<ProjectUseLease>, CommandError> {
    leases_for(
        crate::data::project::ProjectUseOwner::Session(session.id()),
        session,
        plan,
        runtime,
    )
}

/// [`leases`] held by `owner`.
pub(crate) fn leases_for(
    owner: crate::data::project::ProjectUseOwner,
    session: &Session,
    plan: Option<&ResolvedProjectWorkspace>,
    runtime: &dyn crate::engine::agent_runtime::AgentRuntimeEngine,
) -> Result<Vec<ProjectUseLease>, CommandError> {
    let Some(plan) = plan else {
        return Ok(Vec::new());
    };
    let store = ProjectLeaseStore::from_env(session.env())?;
    // The endpoint these containers will run on. Crash recovery trusts an
    // absence proof only from the same endpoint; without one the marker
    // never clears automatically (fail closed).
    let endpoint = launch_endpoint(runtime);
    let mut leases = vec![store.acquire_launch_use(plan.project_id(), owner, endpoint.clone())?];
    if plan.setup_mount().is_some() && !plan.access().is_read_only() {
        leases.push(store.acquire_writable_setup_on(plan.project_id(), endpoint)?);
    }
    Ok(leases)
}

/// The runtime endpoint identity a launching lease records, if the runtime
/// can name one.
pub(crate) fn launch_endpoint(
    runtime: &dyn crate::engine::agent_runtime::AgentRuntimeEngine,
) -> Option<String> {
    match runtime.project_runtime_endpoint() {
        Ok(endpoint) => Some(endpoint),
        Err(error) => {
            tracing::debug!(%error, "project runtime endpoint unavailable; crash recovery for this launch will need the runtime to be identified");
            None
        }
    }
}

/// An ACP session's working directory and additional directories.
pub(crate) struct AcpPaths {
    pub cwd: PathBuf,
    pub dirs: Vec<String>,
}

/// Use the same view as the engine, including the containing repo for a subdir cwd.
pub(crate) fn acp_paths(
    plan: Option<&Arc<ResolvedProjectWorkspace>>,
    agent: &AgentName,
) -> Result<AcpPaths, CommandError> {
    match plan {
        None => Ok(AcpPaths {
            cwd: WORKSPACE_GUEST_PATH.into(),
            dirs: Vec::new(),
        }),
        Some(plan) => {
            let view = ProjectLaunchView::new(
                plan.clone(),
                agent.as_str(),
                plan.primary_cwd(),
                plan.access(),
            )
            .map_err(EngineError::from)?;
            Ok(AcpPaths {
                cwd: view.cwd().into(),
                dirs: view
                    .additional_dirs()
                    .into_iter()
                    .map(|(path, _)| path.to_string_lossy().into_owned())
                    .collect(),
            })
        }
    }
}

/// The command error for `error` from making `session`'s agent image ready
/// ([`crate::engine::agent::AgentEngine::ensure_agent_image`]). On a
/// project-owned setup every image failure (staging, building, importing,
/// verifying, or a missing recipe) names the project and points at its
/// fix, keeping the engine error as its source; cancellation and errors
/// that are not about the image keep their own typed form.
pub(crate) fn image_error(session: &Session, error: EngineError) -> CommandError {
    let owned = session
        .project()
        .is_some_and(|pin| pin.setup_source == SetupSource::Project);
    match session.project() {
        Some(pin) if owned && is_image_failure(&error) => {
            CommandError::ProjectAgentImageUnavailable {
                name: pin.name.to_string(),
                source: Box::new(error),
            }
        }
        _ => error.into(),
    }
}

/// Whether `error` is a failure to provide an agent image (as opposed to a
/// cancellation, a definition or trust refusal, or a runtime outage).
fn is_image_failure(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::AgentRequiresProjectImage { .. }
            | EngineError::ContainerImageNotFound { .. }
            | EngineError::ImageSourceFailure { .. }
            | EngineError::AgentDockerfileDownloadFailed { .. }
            | EngineError::AgentImageBuildFailed { .. }
            | EngineError::ImageBuildExitNonzero { .. }
            | EngineError::CustomAgentImageFailed { .. }
            | EngineError::BaseImageBuildFailed { .. }
            | EngineError::ImageBuildFailed { .. }
            | EngineError::ImageUnverifiable { .. }
            | EngineError::ImageStageFailed { .. }
            | EngineError::ImageSourceMissing { .. }
            | EngineError::ProjectDockerfileMissing { .. }
            | EngineError::AgentDockerfileMissing { .. }
            | EngineError::UnsupportedImageSource { .. }
            | EngineError::ImageSourceBlocked { .. }
            | EngineError::ImageSourceUnconfigured { .. }
            | EngineError::ImageDigestMismatch { .. }
            | EngineError::ImagePlatformMismatch { .. }
            | EngineError::ImageArchiveRejected { .. }
            | EngineError::BuiltinImageNotImported { .. }
            | EngineError::BuiltinImageNeedsPreparation { .. }
            | EngineError::ImageNotCached { .. }
            | EngineError::SourceImageNotFound { .. }
            | EngineError::AppleImageStoreFailed { .. }
            | EngineError::AppleImageContentMissing { .. }
            | EngineError::ImageBuildTimedOut
            | EngineError::BuilderUnavailable { .. }
            | EngineError::ImageBuilder(_)
    )
}
