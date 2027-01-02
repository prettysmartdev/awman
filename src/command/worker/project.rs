//! Target-owned project admission for queues, remote requests and squad runs.
//! No client path/authority is accepted, and no UI selection is consulted.
use crate::data::project::ProjectErrorCode;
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
        fs::skill_dirs::SkillDirs,
        project::*,
        session::{AgentName, Session},
        worker::{lease_images::LeaseImageBinding, JobSpec, ProjectJobSpec},
        workspace::WorkspaceAccess,
    },
};
use std::collections::BTreeMap;

fn refused(reason: impl Into<String>) -> CommandError {
    CommandError::Project(crate::command::error::ProjectOpErrorData {
        code: ProjectErrorCode::ProjectRemoteMismatch,
        message: reason.into(),
    })
}

fn queued_skills_unsupported() -> CommandError {
    CommandError::Project(crate::command::error::ProjectOpErrorData {
        code: ProjectErrorCode::ProjectAdmissionUnsupported,
        message: "queued project skills require frozen delivery".into(),
    })
}

/// Queued jobs have no frozen skill delivery, so a selected skills directory
/// refuses admission and, if it appears later, the launch. A directory whose
/// presence cannot be checked counts as present.
pub(crate) fn refuse_unfrozen_skills(
    session: &Session,
    pin: &ProjectPin,
    definition: &crate::engine::agent::definition::AgentDefinition,
) -> Result<(), CommandError> {
    if SkillDirs::from_setup_selection(
        session.env(),
        crate::command::project::skills::selection(session, &pin.setup_root, definition),
    )?
    .repo_dir()
    .is_some_and(|path| path.try_exists().unwrap_or(true))
    {
        return Err(queued_skills_unsupported());
    }
    Ok(())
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
    /// The agent the job was admitted to run: the first requested agent,
    /// whose plan the admission resolved. The snapshot's image map is keyed
    /// by name and so carries no order.
    pub primary_agent: AgentName,
    pub contexts: RepoContextIdentities,
    pub session: Session,
    _leases: Vec<ProjectUseLease>,
    /// Native skill directories of the admitted agent definitions, relative to
    /// the container home. Queued skills are not frozen, so whatever is
    /// delivered there must be empty.
    skill_destinations: Vec<String>,
    pub(crate) output_dir: Option<std::path::PathBuf>,
    pub(crate) admission: Option<crate::data::project::admission::AdmissionBinding>,
}
impl AdmittedProjectJob {
    /// Validate the complete resolved mount union. Unknown delivery mechanisms
    /// fail closed; an engine-generated temporary mount must carry its owner guard.
    pub fn validate_mount_union(
        &self,
        options: &crate::engine::container::options::ResolvedContainerOptions,
    ) -> Result<(), CommandError> {
        if self.admission.is_none() {
            return Ok(());
        }
        use crate::data::config::overlays::OverlayPermission;
        let view = options
            .project_workspace
            .as_ref()
            .ok_or(CommandError::ProjectPlanMissing)?;
        // Every resolved field is classified here, with no `..`: a new field
        // fails to compile until someone decides whether it can deliver a host
        // path or credential into an admitted job.
        let crate::engine::container::options::ResolvedContainerOptions {
            // Validated below: the sealed plan, image and every host mount.
            project_workspace: _,
            aw_verification: _,
            // Refused below unless empty until admitted workers support them.
            workspace_exclusions,
            // A project launch takes its Git views from the sealed plan;
            // `validate_project_workspace` refuses any other (WI 0148).
            protected_git: _,
            private_git,
            no_git_view: _,
            git_alias_boundaries: _,
            settings_skill_mounts: _,
            image: _,
            overlays: _,
            // Notices carry no delivered host paths.
            skill_warnings: _,
            agent_settings: _,
            system_prompt_file: _,
            system_prompt_env_file: _,
            prompt_files: _,
            allow_docker: _,
            // Credentials: refused below unless empty.
            agent_credentials: _,
            refreshable_credentials: _,
            // Read for output protection only; they add no mount.
            login_files: _,
            env_passthrough: _,
            env_overrides: _,
            resolved_env_grants: _,
            lease_factory,
            // Guest-only paths or settings: no host source.
            tmpfs: _,
            tmpfs_bare_paths: _,
            // A name for the host, not a mount.
            host_access: _,
            // awman's own network, which the launch path sets.
            network: _,
            working_dir: _,
            agent_add_dirs: _,
            read_only_workspace: _,
            native_resume: _,
            env_literal: _,
            // Engine-owned guards and bookkeeping, never a mount source.
            mount_guard: _,
            output_redaction: _,
            host_env: _,
            agent_identity: _,
            program_status: _,
            labels: _,
            name: _,
            // VM sizing and network policy; its state directory is compared,
            // never mounted.
            builtin_launch: _,
            // Agent invocation shape.
            entrypoint: _,
            seeded_prompt: _,
            headless_prompt_in_argv: _,
            interactive_seed_flag: _,
            headless_prompt_flag: _,
            interactive: _,
            agent_output_format: _,
            acp: _,
            yolo: _,
            auto: _,
            plan: _,
            cpu: _,
            memory: _,
            disallowed_tools: _,
            allowed_tools: _,
            model: _,
            dockerfile_user: _,
            agent_mode_flags: _,
            agent_flags: _,
            managed_agent_flags: _,
            disallowed_tools_flag: _,
            allowed_tools_flag: _,
            remove_on_exit: _,
            system_prompt_value: _,
            system_prompt_inline: _,
            startup_grace: _,
            full_transcript: _,
        } = options;
        if !workspace_exclusions.is_empty() {
            return Err(refused(
                "workspace exclusions are not yet supported for admitted project jobs",
            ));
        }
        // A credential-refresh lease delivers live credentials.
        if lease_factory.is_some() || !private_git.is_empty() {
            return Err(refused("unsealed credential delivery is unsupported"));
        }
        if !self.snapshot.agents().any(|agent| {
            self.snapshot.image_for(agent).is_some_and(|image| {
                options
                    .image
                    .as_ref()
                    .is_some_and(|selected| selected.0 == image.identity)
            })
        }) {
            return Err(refused("resolved image differs from sealed admission"));
        }
        options.validate_project_workspace(view)?;
        if !options.agent_credentials.is_empty()
            || !options.refreshable_credentials.is_empty()
            || !options.env_passthrough.is_empty()
            || !options.env_overrides.is_empty()
            || options
                .resolved_env_grants
                .as_ref()
                .is_some_and(|g| !g.is_empty())
        {
            return Err(refused("unsealed credential delivery is unsupported"));
        }
        if view.plan().to_persisted() != self.snapshot.plan().to_persisted() || options.allow_docker
        {
            return Err(refused("project mount union differs from admission"));
        }
        let mut mounts = options.overlays.clone();
        if let Some(settings) = &options.agent_settings {
            mounts.extend(settings.overlays.clone());
        }
        for (host, guest) in options
            .system_prompt_file
            .iter()
            .map(|(h, g, _)| (h, g))
            .chain(
                options
                    .system_prompt_env_file
                    .iter()
                    .map(|(_, h, g)| (h, g)),
            )
        {
            mounts.push(crate::engine::container::options::OverlaySpec {
                host_path: host.clone(),
                container_path: guest.clone(),
                permission: OverlayPermission::ReadOnly,
            });
        }
        for mount in &mounts {
            let sealed = self.snapshot.mounts().iter().any(|m| {
                m.source == mount.host_path
                    && m.destination == mount.container_path
                    && (!m.read_only || mount.permission == OverlayPermission::ReadOnly)
            });
            // Exactly the guarded path: a guard for a directory does not
            // vouch for anything else beneath or beside it.
            let owned = options
                .prompt_files
                .iter()
                .any(|g| mount.host_path == g.host_path());
            let output = self.output_dir.as_ref() == Some(&mount.host_path)
                && mount.container_path == std::path::Path::new("/awman/output");
            // Execution-owned does not mean sealed: a skills carrier staged
            // from a directory that gained content after admission would
            // deliver unfrozen bytes under its owner guard.
            if !sealed
                && self
                    .skill_destinations
                    .iter()
                    .any(|native| mount.container_path.ends_with(native))
                && !std::fs::read_dir(&mount.host_path)
                    .is_ok_and(|mut entries| entries.next().is_none())
            {
                return Err(queued_skills_unsupported());
            }
            if !sealed && !owned && !output {
                return Err(refused(format!(
                    "unsealed project mount delivery is unsupported at {} (source {})",
                    mount.container_path.display(),
                    mount.host_path.display()
                )));
            }
        }
        Ok(())
    }
    pub fn recheck_launch(
        &self,
        engines: &Engines,
        agent: &AgentName,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), CommandError> {
        self.snapshot.reverify_sources()?;
        let store = ProjectStore::from_env(self.session.env())?;
        let reference = self
            .snapshot
            .pin()
            .launch_ref(self.snapshot.run_id().to_string());
        let (pin, _) = ProjectSessionBinder::new(&store, &engines.git_engine)
            .with_env(self.session.env())
            .resolve_launch_ref(&reference, &BindingAuthorizer::LocalOwner)?;
        // Compare the authorized filesystem identity independently of the grant's representation.
        if pin.config_revision != self.snapshot.pin().config_revision
            || pin.metadata_digest != self.snapshot.pin().metadata_digest
            || pin.binding_set_digest() != self.snapshot.pin().binding_set_digest()
        {
            return Err(refused("project changed before launch"));
        }
        reverify_launch_plan(
            self.snapshot.plan(),
            engines.runtime.as_ref(),
            &engines.git_engine,
        )?;
        let definition = engines
            .agent_engine
            .resolve_definition(&self.session, agent)?;
        refuse_unfrozen_skills(&self.session, self.snapshot.pin(), &definition)?;
        if self
            .snapshot
            .definition_for(agent.as_str())
            .is_none_or(|d| d.bytes != format!("{:?}", definition.definition()).as_bytes())
        {
            return Err(refused("agent definition changed before launch"));
        }
        let image = self
            .snapshot
            .image_for(agent.as_str())
            .ok_or_else(|| refused("agent outside admitted pool"))?;
        if image.runtime != engines.runtime.runtime_name()
            || engines
                .runtime
                .inspect_image(&image.identity)?
                .is_none_or(|m| m.id != image.identity)
        {
            return Err(refused("immutable image changed before launch"));
        }
        if let Some(binding) = &self.admission {
            crate::command::project::admission::check_launch(
                &self.session,
                engines,
                binding,
                cancelled,
            )?;
        }
        Ok(())
    }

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
    /// The immutable image admitted for `agent`; the job launches exactly it.
    pub fn image_tag(&self, agent: &AgentName) -> Result<String, CommandError> {
        self.snapshot
            .image_for(agent.as_str())
            .map(|image| image.identity.clone())
            .ok_or_else(|| refused("agent was not admitted for this project job"))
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
    let Some(primary_agent) = agents.first().cloned() else {
        return Err(refused(
            "project admission requires the complete agent pool",
        ));
    };
    let store = ProjectStore::from_env(seed.env())?;
    let (pin, record) = ProjectSessionBinder::new(&store, &engines.git_engine)
        .with_env(seed.env())
        .resolve_launch_ref(reference, authorizer)?;
    let mut session = seed.clone();
    session.pin_project(pin.clone(), &record)?;
    restore_target_global(&mut session, seed)?;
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
        // Every origin is frozen below and revalidated at dequeue/launch.
        // The admitted definition then travels unchanged into BuildRequest.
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
    let mut snapshot = ProjectRunSnapshot::new(
        uuid::Uuid::new_v4(),
        pin,
        frozen,
        plan.clone(),
        contexts.to_map(),
        images,
        definitions,
        None,
    )?;
    snapshot.capture_delivery_sources(seed.env())?;
    let overlays = session.collected_overlays(Vec::new(), None, None)?;
    let mut mounts = crate::engine::container::options::project_mounts(&plan);
    let (context_mounts, _) = LaunchPolicy::for_session(&session)
        .with_git(&engines.git_engine)
        .with_workspace_access(access)
        .with_context_identities(contexts.clone())
        .resolve_context_overlays(
            &overlays.context_overlays,
            &agents[0],
            None,
            None,
            &mut crate::data::message::RecordingMessageSink::default(),
        )?;
    mounts.extend(context_mounts.into_iter().map(|m| {
        crate::engine::container::options::OverlaySpec {
            host_path: m.host_path,
            container_path: m.container_path,
            permission: m.permission,
        }
    }));
    snapshot.seal_mounts(
        mounts
            .into_iter()
            .map(|m| crate::data::project::run::FrozenProjectMount {
                source: m.host_path,
                destination: m.container_path,
                read_only: m.permission
                    == crate::data::config::overlays::OverlayPermission::ReadOnly,
            })
            .collect(),
    )?;
    let leases = crate::command::project::agent_launch::leases(
        &session,
        Some(&plan),
        engines.runtime.as_ref(),
    )?;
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
    let skill_destinations = skill_destinations(engines, &session, agents)?;
    Ok(AdmittedProjectJob {
        primary_agent,
        snapshot,
        contexts,
        session,
        _leases: leases,
        skill_destinations,
        admission: None,
        output_dir: None,
    })
}

fn skill_destinations(
    engines: &Engines,
    session: &Session,
    agents: &[AgentName],
) -> Result<Vec<String>, CommandError> {
    let mut destinations = Vec::new();
    for agent in agents {
        let definition = engines.agent_engine.resolve_definition(session, agent)?;
        destinations.extend(definition.definition().skills_mount.clone());
    }
    Ok(destinations)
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
    let primary_agent = agents
        .first()
        .cloned()
        .ok_or_else(|| refused("a project job names no agent"))?;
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
    restore_target_global(&mut session, seed)?;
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
            || engines
                .runtime
                .inspect_image(&image.identity)?
                .is_none_or(|m| m.id != image.identity)
        {
            return Err(refused(
                "admitted project image is unavailable on the target runtime",
            ));
        }
    }
    bind_images(&mut session, &snapshot, agents)?;
    let contexts = RepoContextIdentities::from_map(snapshot.context_identities())?;
    if contexts.to_map() != job.context_identities {
        return Err(refused("context identities differ from sealed snapshot"));
    }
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
    let leases = crate::command::project::agent_launch::leases(
        &session,
        Some(snapshot.plan()),
        engines.runtime.as_ref(),
    )?;
    let skill_destinations = skill_destinations(engines, &session, agents)?;
    Ok(AdmittedProjectJob {
        primary_agent,
        snapshot,
        contexts,
        session,
        _leases: leases,
        skill_destinations,
        admission: None,
        output_dir: None,
    })
}
// pin_project reloads file layers. Preserve the target's authoritative live
// global layer across that reload, including restrictive daemon overrides.
fn restore_target_global(session: &mut Session, seed: &Session) -> Result<(), CommandError> {
    let mut layers = session.effective_config().layers().clone();
    layers.global = seed.effective_config().layers().global.clone();
    session.replace_config(crate::data::config::EffectiveConfig::resolve(
        layers,
        session.effective_config().flags().clone(),
        session.env().clone(),
    )?)?;
    Ok(())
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
