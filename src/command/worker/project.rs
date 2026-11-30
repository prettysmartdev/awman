//! Target-owned project admission for queues, remote requests and squad runs.
//! No client path/authority is accepted, and no UI selection is consulted.
use crate::{
    command::{
        commands::LaunchPolicy,
        dispatch::Engines,
        error::CommandError,
        project::{
            launch_plan::*,
            session::{BindingAuthorizer, ProjectSessionBinder},
        },
    },
    data::{
        config::LaunchMode,
        context::RepoContextIdentities,
        project::*,
        session::{AgentName, Session},
        worker::{lease_images::LeaseImageBinding, JobSpec, ProjectJobSpec},
        workspace::WorkspaceAccess,
    },
    engine::agent::{definition::AgentOrigin, AgentRunOptions},
};
use std::{collections::BTreeMap, sync::Arc};

fn refused(reason: impl Into<String>) -> CommandError {
    CommandError::Project(crate::command::error::ProjectOpErrorData {
        code: "project_remote_mismatch",
        message: reason.into(),
    })
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmissionRecord {
    version: u32,
    project: ProjectLaunchRef,
    contexts: BTreeMap<String, String>,
    agents: Vec<String>,
}
fn admission_path(session: &Session, run: uuid::Uuid) -> Result<std::path::PathBuf, CommandError> {
    Ok(crate::data::fs::data_paths::data_home(session.env())?
        .join("project-job-admissions")
        .join(format!("{run}.json")))
}

/// Held from target admission through queue wait and execution. A persisted
/// crash marker keeps deletion blocked until the owning queue reconciles it.
pub struct AdmittedProjectJob {
    pub snapshot: ProjectRunSnapshot,
    pub contexts: RepoContextIdentities,
    pub session: Session,
    _leases: Vec<ProjectUseLease>,
}
impl AdmittedProjectJob {
    pub fn job_spec(&self, spec: JobSpec) -> ProjectJobSpec {
        ProjectJobSpec {
            spec,
            project: Some(
                self.snapshot
                    .pin()
                    .launch_ref(self.snapshot.run_id().to_string()),
            ),
            project_run: Some(self.snapshot.run_id()),
            context_identities: self.contexts.to_map(),
        }
    }
    pub fn run_options(&self, agent: &AgentName) -> Result<AgentRunOptions, CommandError> {
        let image = self
            .snapshot
            .image_for(agent.as_str())
            .ok_or_else(|| refused("agent was not admitted for this project job"))?;
        Ok(AgentRunOptions {
            workspace_plan: Some(Arc::new(self.snapshot.plan().clone())),
            image_tag_override: Some(image.identity.clone()),
            ..Default::default()
        })
    }
}

/// Create a target snapshot before enqueue. `reference` is an intent containing
/// only IDs; the caller must have authorized the target's own binding roots.
/// Images must have been prepared on this target before admission.
pub fn admit(
    seed: &Session,
    reference: &ProjectLaunchRef,
    authorizer: &BindingAuthorizer<'_>,
    engines: &Engines,
    agents: &[AgentName],
    access: WorkspaceAccess,
    mode: LaunchMode,
) -> Result<AdmittedProjectJob, CommandError> {
    if reference.admission_token.is_some() {
        return Err(refused(
            "an existing invocation token must be resumed, never re-admitted",
        ));
    }
    if agents.is_empty() {
        return Err(refused(
            "project admission requires the complete agent pool",
        ));
    }
    let store = ProjectStore::from_env(seed.env())?;
    let (pin, record) = ProjectSessionBinder::new(&store, &engines.git_engine)
        .with_env(seed.env())
        .resolve_launch_ref(reference, authorizer)?;
    let mut session = seed.clone();
    session.pin_project(pin.clone(), &record)?;
    let plan = resolve_launch_plan(
        &session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        LaunchPlanRequest {
            access,
            agent: agents.first(),
            other_guest_paths: Vec::new(),
            checkouts: &[],
        },
    )?
    .ok_or(CommandError::ProjectPlanMissing)?;
    let engine =
        crate::command::commands::workspace_access::agent_engine_for(access, &engines.agent_engine);
    let mut definitions = BTreeMap::new();
    let mut images = BTreeMap::new();
    for agent in agents {
        preflight_project_agent(&plan, &engine, &session, agent, mode)?;
        let definition = engine.resolve_definition(&session, agent)?;
        // The engine has no frozen-definition input yet. First-party definitions
        // are compiled into this binary; custom definitions refuse until that
        // input exists, rather than rereading editable TOML on queued start.
        if !matches!(definition.origin, AgentOrigin::FirstParty) {
            return Err(refused(
                "queued custom project agents require frozen-definition delivery",
            ));
        }
        definitions.insert(
            agent.as_str().into(),
            ProjectDefinitionSnapshot::new(format!("{:?}", definition.definition()).into_bytes()),
        );
        let metadata = engines
            .runtime
            .inspect_image(&session.agent_image_tag(agent.as_str()))?
            .ok_or_else(|| {
                refused("prepare every selected project agent image on the target before enqueue")
            })?;
        let image = ImmutableProjectImage {
            runtime: engines.runtime.runtime_name().into(),
            identity: metadata.id,
        };
        if !image.is_immutable() {
            return Err(refused(
                "target runtime did not supply an immutable image identity",
            ));
        }
        images.insert(agent.as_str().into(), image);
    }
    let contexts = LaunchPolicy::for_session(&session)
        .with_git(&engines.git_engine)
        .with_workspace_access(access)
        .resolve_context_identities()?;
    // Never persist literal credential values. A missing provider-reference
    // integration refuses admission rather than weakening private state.
    let frozen = FrozenEffectiveConfig::capture(&session.effective_config(), &|_, _| None)?;
    let snapshot = ProjectRunSnapshot::new(
        uuid::Uuid::new_v4(),
        pin,
        frozen,
        plan.clone(),
        contexts.to_map(),
        images,
        definitions,
        None,
    )?;
    let leases = crate::command::commands::chat::project_launch::leases(&session, Some(&plan))?;
    session.freeze_project_config()?;
    ProjectRunStore::from_env(seed.env())?.commit(&snapshot)?;
    let admission_file = admission_path(&session, snapshot.run_id())?;
    crate::data::fs::private_files::create_private_dir(
        admission_file.parent().expect("admission parent"),
    )?;
    crate::data::fs::private_files::write_private_json_atomic(
        &admission_file,
        &AdmissionRecord {
            version: 1,
            project: snapshot.pin().launch_ref(snapshot.run_id().to_string()),
            contexts: contexts.to_map(),
            agents: agents.iter().map(|a| a.as_str().to_string()).collect(),
        },
        || Ok(()),
    )?;
    bind_images(&mut session, &snapshot, agents)?;
    Ok(AdmittedProjectJob {
        snapshot,
        contexts,
        session,
        _leases: leases,
    })
}

/// Reopen only the target's sealed snapshot. Reauthorization can revoke a run;
/// edits never repin its configuration, contexts, roots or image tags.
pub fn resume(
    seed: &Session,
    job: &ProjectJobSpec,
    authorizer: &BindingAuthorizer<'_>,
    engines: &Engines,
    agents: &[AgentName],
) -> Result<AdmittedProjectJob, CommandError> {
    job.validate()?;
    let reference = job
        .project
        .as_ref()
        .ok_or(CommandError::ProjectPlanMissing)?;
    let run = job
        .project_run
        .ok_or_else(|| refused("project job has no target invocation token"))?;
    let snapshot = ProjectRunStore::from_env(seed.env())?.load(run)?;
    if snapshot.pin().launch_ref(run.to_string()) != *reference {
        return Err(refused(
            "invocation token does not match the requested project",
        ));
    }
    let store = ProjectStore::from_env(seed.env())?;
    let (current, record) = ProjectSessionBinder::new(&store, &engines.git_engine)
        .with_env(seed.env())
        .resolve_launch_ref(reference, authorizer)?;
    if current != *snapshot.pin() {
        return Err(refused(
            "target project revision or bindings changed since admission",
        ));
    }
    snapshot.reverify_sources()?;
    reverify_launch_plan(
        snapshot.plan(),
        engines.runtime.as_ref(),
        &engines.git_engine,
    )?;
    let config = snapshot.config().restore(seed.env().clone(), &|_| {
        Err(crate::data::error::DataError::Other(
            "project credential provider reference unavailable".into(),
        ))
    })?;
    let mut session = seed.clone();
    session.pin_project(snapshot.pin().clone(), &record)?;
    let current_config = FrozenEffectiveConfig::capture(&session.effective_config(), &|_, _| None)?;
    if serde_json::to_value(&current_config).map_err(|e| refused(e.to_string()))?
        != serde_json::to_value(snapshot.config()).map_err(|e| refused(e.to_string()))?
    {
        return Err(refused(
            "current configuration or security ceiling differs from target admission",
        ));
    }
    session.replace_config(config)?;
    session.freeze_project_config()?;
    for agent in agents {
        let definition = engines.agent_engine.resolve_definition(&session, agent)?;
        if snapshot
            .definition_for(agent.as_str())
            .is_none_or(|d| d.bytes != format!("{:?}", definition.definition()).as_bytes())
        {
            return Err(refused(
                "agent definition differs from the admitted project run",
            ));
        }
    }
    for agent in agents {
        let image = snapshot
            .image_for(agent.as_str())
            .ok_or_else(|| refused("agent is outside admitted pool"))?;
        if image.runtime != engines.runtime.runtime_name()
            || !engines.runtime.image_exists(&image.identity)?
        {
            return Err(refused(
                "admitted project image is unavailable on the target runtime",
            ));
        }
    }
    bind_images(&mut session, &snapshot, agents)?;
    let contexts =
        RepoContextIdentities::from_map(&job.context_identities).map_err(CommandError::from)?;
    let record: AdmissionRecord =
        crate::data::fs::private_files::read_private_json(&admission_path(&session, run)?)?
            .ok_or_else(|| refused("target project admission record is missing"))?;
    if record.version != 1
        || record.project != *reference
        || record.contexts != contexts.to_map()
        || agents
            .iter()
            .any(|agent| !record.agents.iter().any(|name| name == agent.as_str()))
    {
        return Err(refused("project job fields differ from target admission"));
    }
    let leases =
        crate::command::commands::chat::project_launch::leases(&session, Some(snapshot.plan()))?;
    Ok(AdmittedProjectJob {
        snapshot,
        contexts,
        session,
        _leases: leases,
    })
}
fn bind_images(
    session: &mut Session,
    snapshot: &ProjectRunSnapshot,
    agents: &[AgentName],
) -> Result<(), CommandError> {
    let mut binding = LeaseImageBinding::default();
    for agent in agents {
        let image = snapshot
            .image_for(agent.as_str())
            .ok_or_else(|| refused("agent is outside admitted pool"))?;
        binding
            .agents
            .insert(agent.as_str().into(), image.identity.clone());
    }
    session.set_lease_images(binding);
    Ok(())
}

/// The pool comes from private target admission, never the current scheduler UI.
pub fn resume_all(
    seed: &Session,
    job: &ProjectJobSpec,
    authorizer: &BindingAuthorizer<'_>,
    engines: &Engines,
) -> Result<AdmittedProjectJob, CommandError> {
    let run = job.project_run.ok_or(CommandError::ProjectPlanMissing)?;
    let record: AdmissionRecord =
        crate::data::fs::private_files::read_private_json(&admission_path(seed, run)?)?
            .ok_or_else(|| refused("target project admission record missing"))?;
    let agents = record
        .agents
        .into_iter()
        .map(AgentName::new)
        .collect::<Result<Vec<_>, _>>()?;
    resume(seed, job, authorizer, engines, &agents)
}
