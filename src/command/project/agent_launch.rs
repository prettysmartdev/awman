//! Named-project pieces every agent launch shares: the mount access a project
//! session grants, its leases, ACP paths and owned images. A Default session
//! keeps its own policy (each helper is a no-op or identity there).
use crate::{
    command::error::CommandError,
    data::{
        project::{
            ProjectLaunchView, ProjectLeaseStore, ProjectUseLease, ResolvedProjectWorkspace,
        },
        session::{AgentName, Session},
        workspace::{WorkspaceAccess, WORKSPACE_GUEST_PATH},
    },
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
            .map_err(crate::engine::error::EngineError::from)?;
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

/// Project-owned preparation uses the selected setup family throughout. The
/// legacy agent availability helper still assumes Dockerfiles live in a repo.
pub(crate) async fn ensure_owned_images(
    engine: &crate::engine::agent::AgentEngine,
    session: &Session,
    agent: &AgentName,
    sink: &mut dyn crate::data::message::UserMessageSink,
) -> Result<bool, CommandError> {
    use crate::data::{project::SetupSource, step_status::StepStatus};
    use crate::engine::{agent::image_freshness, agent_runtime::ImageAcquisition, image_prep::*};
    if session
        .project()
        .is_none_or(|p| p.setup_source != SetupSource::Project)
        || session.lease_images().is_some()
    {
        return Ok(false);
    }
    let root = image_setup_root(session);
    let definition = engine.resolve_definition(session, agent)?;
    let paths = crate::data::RepoDockerfilePaths::new(root.path());
    let synced = crate::engine::agent::provision_agent_dockerfile(
        &definition,
        &paths,
        &session.project_image_tag(),
    )
    .await?;
    for text in synced.warnings {
        sink.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Warning,
            text,
        });
    }
    let runtime = engine.runtime().clone();
    let mut output = MessageSink(sink);
    match runtime.capabilities().image_acquisition {
        ImageAcquisition::Build => {
            let inputs = image_freshness::SessionImageInputs::for_session(session)?;
            image_freshness::prepare_session_images(
                runtime.clone(),
                &inputs,
                &[agent.as_str().into()],
                image_freshness::MissingImages::Build,
                &mut output,
            )
            .await?;
        }
        ImageAcquisition::Import => {
            let config = session.effective_config();
            let mut preparer = AgentImagePreparer::new(
                config.builtin_settings()?,
                runtime.clone(),
                crate::data::fs::data_paths::data_home(session.env())?.into(),
                ImageBuildContext::for_session(session, session.configured_agent().as_str()),
            )
            .with_setup_root(root)
            .with_definition_env(session.env().clone())
            .with_definition(definition);
            let tag = session.agent_image_tag(agent.as_str());
            let policy =
                preparer.missing_image_policy(&tag, agent.as_str(), BuildPolicy::CheckOnly)?;
            let prepared = preparer
                .prepare(
                    &AgentImageRequest {
                        tag: &tag,
                        agent: agent.as_str(),
                        policy,
                    },
                    &mut output,
                )
                .await?;
            for status in [prepared.build, prepared.import] {
                if let StepStatus::Failed(reason) | StepStatus::Warn(reason) = status {
                    return Err(image_unavailable(session, reason));
                }
            }
        }
        _ => {
            return Err(CommandError::ProjectRuntimeUnsupported {
                runtime: runtime.display_name().into(),
            })
        }
    }
    if !runtime.image_exists(&session.agent_image_tag(agent.as_str()))? {
        return Err(image_unavailable(session, "it was not prepared".into()));
    }
    Ok(true)
}

fn image_unavailable(session: &Session, reason: String) -> CommandError {
    CommandError::ProjectAgentImageUnavailable {
        name: session
            .project()
            .map(|pin| pin.name.to_string())
            .unwrap_or_default(),
        reason,
    }
}
